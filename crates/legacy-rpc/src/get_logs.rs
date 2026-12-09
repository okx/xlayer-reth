//! Handles logic for deciding how to route for `eth_getLogs`.
//!
//! We will use (from_block, to_block) params to decide such
//! routing logic.
//!
//! 1. Pure Legacy
//!    Condition: to_block < cutoff_block
//!    Timeline:  [====== Legacy ======][cutoff][====== Local ======]
//!    Filter:    [from --- to]
//!
//! 2. Pure local
//!    Condition: from_block >= cutoff_block
//!    Timeline:  [====== Legacy ======][cutoff][====== Local ======]
//!    Filter:                                   [from --- to]
//!
//! 3. Hybrid
//!    Condition: from_block < cutoff_block && to_block >= cutoff_block
//!    Timeline:  [====== Legacy ======][cutoff][====== Local ======]
//!    Filter:    [from -------------- across -------------- to]
//!    Results will be sorted (eg. block num, txn index, log index).
//!
//! Special Cases
//! from_block: earliest
//!     These get converted to 0
//! to_block: latest/pending/finalized/safe
//!     These get converted to u64::MAX
use crate::LegacyRpcRouterService;
use jsonrpsee::{
    types::{error::INVALID_PARAMS_CODE, ErrorObject},
    MethodResponse,
};
use jsonrpsee_types::{Id, Request};
use serde_json::value::RawValue;
use tracing::debug;

use crate::is_valid_32_bytes_string;

/// Parse a block number string to u64
/// Returns None for "latest", "pending", "safe", "finalized"
/// Returns Some(0) for "earliest"
/// Returns Some(block_num) for hex block numbers
#[inline]
pub(crate) fn parse_block_number_string(s: &str) -> Option<u64> {
    match s {
        // Don't route these to legacy (use current chain state)
        "latest" | "pending" | "safe" | "finalized" => Some(u64::MAX),

        // Route to legacy
        "earliest" => Some(0),

        // Parse hex block number
        hex if hex.starts_with("0x") => u64::from_str_radix(&hex[2..], 16).ok(),

        _ => None,
    }
}

/// Represents params we want to parse for `eth_getLogs`.
#[derive(Debug, Eq, PartialEq)]
enum GetLogsParams {
    Range(u64, u64),
    BlockHash(String),
}

/// Parse eth_getLogs params to extract a range or a block hash.
/// If blockHash, a `GetLogsParams::BlockHash` is returned.
/// If range, a `GetLogsParams::Range(from_block, to_block)` is returned.
#[inline]
fn parse_eth_get_logs_params(params: &str) -> Option<GetLogsParams> {
    let parsed: serde_json::Value = serde_json::from_str(params).ok()?;
    let arr = parsed.as_array()?;

    // eth_getLogs takes a single filter object parameter
    if arr.is_empty() {
        return None;
    }

    let filter = arr.first()?;
    let filter_obj = filter.as_object()?;

    if let Some(block_hash) = filter_obj.get("blockHash").and_then(|v| v.as_str()) {
        if is_valid_32_bytes_string(block_hash) {
            return Some(GetLogsParams::BlockHash(block_hash.into()));
        } else {
            return None;
        }
    }

    // Parse fromBlock
    let from_block = filter_obj
        .get("fromBlock")
        .and_then(|v| v.as_str())
        .and_then(parse_block_number_string)
        .unwrap_or(u64::MAX);

    // Parse toBlock
    let to_block = filter_obj
        .get("toBlock")
        .and_then(|v| v.as_str())
        .and_then(parse_block_number_string)
        .unwrap_or(u64::MAX);

    // Fallback to normal routing
    if from_block > to_block {
        return None;
    }

    Some(GetLogsParams::Range(from_block, to_block))
}

/// Modify eth_getLogs request to use custom fromBlock and toBlock
/// Returns a new Request with modified parameters
pub(crate) fn modify_eth_get_logs_params<'a>(
    original_req: &Request<'a>,
    from_block: Option<u64>,
    to_block: Option<u64>,
) -> Option<Request<'a>> {
    let _p = original_req.params();
    let params_str = _p.as_str()?;
    let mut parsed: serde_json::Value = serde_json::from_str(params_str).ok()?;

    let arr = parsed.as_array_mut()?;
    if arr.is_empty() {
        return None;
    }

    let filter = arr.get_mut(0)?;
    let filter_obj = filter.as_object_mut()?;

    // Modify fromBlock if provided
    if let Some(from) = from_block {
        filter_obj
            .insert("fromBlock".to_string(), serde_json::Value::String(format!("0x{from:x}")));
    }

    // Modify toBlock if provided
    if let Some(to) = to_block {
        filter_obj.insert("toBlock".to_string(), serde_json::Value::String(format!("0x{to:x}")));
    }

    // Serialize back to string
    let new_params_str = serde_json::to_string(&parsed).ok()?;

    // Create new RawValue
    let params_raw = RawValue::from_string(new_params_str).ok()?;

    // Create new Request with modified params
    Some(Request::owned(
        original_req.method_name().to_string(),
        Some(params_raw),
        original_req.id(),
    ))
}

/// Merge two eth_getLogs responses
fn merge_eth_get_logs_responses(
    legacy_response: MethodResponse,
    local_response: MethodResponse,
    request_id: Id,
) -> MethodResponse {
    merge_range_responses(legacy_response, local_response, request_id, |log| {
        log.get("blockNumber")
            .and_then(|v| v.as_str())
            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or(0)
    })
}

/// Merge the legacy and local responses of a request split at the cutoff.
///
/// The `result` arrays are concatenated (legacy first) and stably sorted by the
/// block number that `block_number_of` extracts from each item. A side without
/// a `result` array (e.g. a standard JSON-RPC error) contributes no items.
pub(crate) fn merge_range_responses(
    legacy_response: MethodResponse,
    local_response: MethodResponse,
    request_id: Id,
    block_number_of: fn(&serde_json::Value) -> u64,
) -> MethodResponse {
    // Parse both responses
    let legacy_json = legacy_response.as_json().get();
    let local_json = local_response.as_json().get();

    let legacy_parsed: serde_json::Value = match serde_json::from_str(legacy_json) {
        Ok(v) => v,
        Err(_) => return legacy_response, // Fallback to legacy on error
    };

    let local_parsed: serde_json::Value = match serde_json::from_str(local_json) {
        Ok(v) => v,
        Err(_) => return local_response, // Fallback to local on error
    };

    // Extract results arrays
    let legacy_result =
        legacy_parsed.get("result").and_then(|r| r.as_array()).cloned().unwrap_or_default();

    let local_result =
        local_parsed.get("result").and_then(|r| r.as_array()).cloned().unwrap_or_default();

    // Merge the arrays
    let mut merged = legacy_result;
    merged.extend(local_result);

    // Separated by cutoff point, won't need to compare equal block numbers.
    // `sort_by_key` is stable, so items of the same block keep their order.
    merged.sort_by_key(block_number_of);

    // Create merged response
    let merged_result = serde_json::Value::Array(merged);
    let payload = jsonrpsee_types::ResponsePayload::success(&merged_result).into();

    MethodResponse::response(request_id, payload, usize::MAX)
}

/// Handle eth_getLogs routing logic.
///
/// Determines whether to route to legacy, local, or use hybrid approach
/// based on the block range in the request.
pub(crate) async fn handle_eth_get_logs<S>(
    req: Request<'_>,
    client: reqwest::Client,
    config: std::sync::Arc<crate::LegacyRpcRouterConfig>,
    inner: S,
) -> MethodResponse
where
    S: jsonrpsee::server::middleware::rpc::RpcServiceT<MethodResponse = MethodResponse>
        + Send
        + Sync
        + Clone
        + 'static,
{
    let service = LegacyRpcRouterService { inner: inner.clone(), config, client };
    let params_ref = req.params();
    let Some(params) = params_ref.as_str() else {
        return MethodResponse::error(
            req.id(),
            ErrorObject::owned(INVALID_PARAMS_CODE, "Missing required params", None::<()>),
        );
    };

    let cutoff_block = service.config.cutoff_block;

    match parse_eth_get_logs_params(params) {
        Some(GetLogsParams::Range(from_block, to_block)) => {
            if to_block < cutoff_block {
                debug!(
                    target:"xlayer_legacy_rpc",
                    "eth_getLogs pure legacy routing (from_block = {}, to_block = {})",
                    from_block, to_block
                );
                // Pure legacy
                return service.forward_to_legacy(req).await;
            } else if from_block >= cutoff_block {
                debug!(
                    target:"xlayer_legacy_rpc",
                    "eth_getLogs pure local routing (from_block = {}, to_block = {})",
                    from_block, to_block
                );
                // Pure local
                return inner.call(req).await;
            } else {
                // Hybrid: split into two requests

                // 1. Legacy request: fromBlock to cutoff-1
                let legacy_req =
                    modify_eth_get_logs_params(&req, Some(from_block), Some(cutoff_block - 1));

                // 2. Local request: cutoff to toBlock
                let local_req =
                    modify_eth_get_logs_params(&req, Some(cutoff_block), Some(to_block));

                if let (Some(legacy_req), Some(local_req)) = (legacy_req, local_req) {
                    debug!(
                        target:"xlayer_legacy_rpc",
                        "eth_getLogs hybrid routing (from_block = {}, {}) and ({}, to_block = {})",
                        from_block,
                        cutoff_block - 1,
                        cutoff_block,
                        to_block
                    );

                    // Call both and merge results
                    let (legacy_response, local_response) = tokio::join!(
                        async { service.forward_to_legacy(legacy_req).await },
                        async { inner.call(local_req).await }
                    );

                    // Merge the results
                    return merge_eth_get_logs_responses(legacy_response, local_response, req.id());
                }

                debug!(target:"xlayer_legacy_rpc", "No legacy routing for method = eth_getLogs");

                // Fallback to normal if modification failed
                return inner.call(req).await;
            }
        }
        Some(GetLogsParams::BlockHash(block_hash)) => {
            debug!(target:"xlayer_legacy_rpc", "method = eth_getLogs, checking if block exists locally...");
            match service.call_eth_get_block_by_hash(&block_hash, false).await {
                Ok(Some(_)) => {
                    // Block exists locally; return local result even if logs are empty
                    debug!(target:"xlayer_legacy_rpc", "method = eth_getLogs, block exists locally, using local result");
                    inner.call(req).await
                }
                Ok(None) => {
                    // Block not found locally; forward to legacy
                    debug!(target:"xlayer_legacy_rpc", "method = eth_getLogs, block not found locally, forward to legacy");
                    service.forward_to_legacy(req).await
                }
                Err(e) => {
                    // Unexpected error — hash was already validated upstream so this
                    // should be unreachable, but log it to make any surprise visible.
                    debug!(target:"xlayer_legacy_rpc", "method = eth_getLogs, unexpected error checking block by hash ({e}), forward to legacy");
                    service.forward_to_legacy(req).await
                }
            }
        }
        _ => {
            // If parsing fails, use normal routing
            inner.call(req).await
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::get_logs::GetLogsParams;
    use crate::LegacyRpcRouterConfig;
    use jsonrpsee::core::middleware::RpcServiceT;
    use jsonrpsee::MethodResponse;
    use jsonrpsee_types::{Id, Request};
    use serde_json::value::RawValue;
    use std::future::Future;
    use std::sync::Arc;

    // ── Shared helpers for BlockHash routing tests ─────────────────────────────

    const TEST_BLOCK_HASH: &str =
        "0x8c83240f457f709b4574dd57afb656242418ea481325ea3c284c4ba144c1e032";

    /// Mock that returns different responses for `eth_getBlockByHash` vs everything else.
    #[derive(Clone)]
    struct MockRpcService {
        block_response: String,
        other_response: String,
    }

    impl RpcServiceT for MockRpcService {
        type MethodResponse = MethodResponse;
        type NotificationResponse = MethodResponse;
        type BatchResponse = Vec<MethodResponse>;

        fn call<'a>(
            &self,
            req: Request<'a>,
        ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
            let json_str = if req.method_name() == "eth_getBlockByHash" {
                self.block_response.clone()
            } else {
                self.other_response.clone()
            };
            Box::pin(async move {
                let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
                let result = json.get("result").cloned().unwrap_or(serde_json::Value::Null);
                let payload = jsonrpsee_types::ResponsePayload::success(&result).into();
                MethodResponse::response(Id::Number(1), payload, usize::MAX)
            })
        }

        fn batch<'a>(
            &self,
            _req: jsonrpsee::core::middleware::Batch<'a>,
        ) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
            Box::pin(async { vec![] })
        }

        fn notification<'a>(
            &self,
            _n: jsonrpsee::core::middleware::Notification<'a>,
        ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
            Box::pin(async {
                MethodResponse::error(
                    Id::Number(1),
                    jsonrpsee::types::ErrorObjectOwned::owned(
                        -32600,
                        "Not implemented",
                        None::<()>,
                    ),
                )
            })
        }
    }

    fn make_get_logs_by_hash_request(block_hash: &str) -> Request<'static> {
        let params = format!(r#"[{{"blockHash":"{block_hash}"}}]"#);
        let params_raw = RawValue::from_string(params).unwrap();
        Request::owned("eth_getLogs".to_string(), Some(params_raw), Id::Number(1))
    }

    fn make_test_config() -> Arc<LegacyRpcRouterConfig> {
        Arc::new(LegacyRpcRouterConfig {
            enabled: true,
            // Unreachable endpoint: any forward attempt produces a clear error response.
            legacy_endpoint: "http://127.0.0.1:1".to_string(),
            cutoff_block: 1_000_000,
            timeout: std::time::Duration::from_secs(1),
        })
    }

    // ── BlockHash routing tests ────────────────────────────────────────────────

    /// Regression test for the original bug:
    ///
    /// Block exists locally but has zero events. The old code checked
    /// `is_result_empty` and forwarded to legacy, which returned "block not
    /// found". The fix checks block existence first; an empty log array from a
    /// known-local block is returned directly.
    #[tokio::test]
    async fn test_block_hash_block_exists_with_empty_logs_returns_local_empty() {
        let mock = MockRpcService {
            block_response: r#"{"jsonrpc":"2.0","id":1,"result":{"number":"0xf4240","hash":"0x8c83240f457f709b4574dd57afb656242418ea481325ea3c284c4ba144c1e032"}}"#.into(),
            other_response: r#"{"jsonrpc":"2.0","id":1,"result":[]}"#.into(),
        };

        let response = super::handle_eth_get_logs(
            make_get_logs_by_hash_request(TEST_BLOCK_HASH),
            reqwest::Client::new(),
            make_test_config(),
            mock,
        )
        .await;

        assert!(response.is_success(), "expected success, got: {}", response.as_json().get());
        let json: serde_json::Value = serde_json::from_str(response.as_json().get()).unwrap();
        let result = json.get("result").expect("response must have result field");
        assert!(result.is_array(), "result must be an array");
        assert_eq!(
            result.as_array().unwrap().len(),
            0,
            "should return local empty array, not forward to legacy"
        );
    }

    /// Block exists locally and has events — local logs are returned directly.
    #[tokio::test]
    async fn test_block_hash_block_exists_with_logs_returns_local_logs() {
        let mock = MockRpcService {
            block_response: r#"{"jsonrpc":"2.0","id":1,"result":{"number":"0xf4240","hash":"0x8c83240f457f709b4574dd57afb656242418ea481325ea3c284c4ba144c1e032"}}"#.into(),
            other_response: r#"{"jsonrpc":"2.0","id":1,"result":[{"address":"0x1234567890123456789012345678901234567890","blockNumber":"0xf4240","logIndex":"0x0"}]}"#.into(),
        };

        let response = super::handle_eth_get_logs(
            make_get_logs_by_hash_request(TEST_BLOCK_HASH),
            reqwest::Client::new(),
            make_test_config(),
            mock,
        )
        .await;

        assert!(response.is_success());
        let json: serde_json::Value = serde_json::from_str(response.as_json().get()).unwrap();
        let result = json.get("result").unwrap().as_array().unwrap();
        assert_eq!(result.len(), 1, "should return the one log from local node");
    }

    /// Block is not found locally — request is forwarded to legacy.
    ///
    /// The legacy endpoint is unreachable in tests, so a forwarded request
    /// produces an error response. An error here confirms the forward path was
    /// taken (the local path would have returned a success).
    #[tokio::test]
    async fn test_block_hash_block_not_found_locally_forwards_to_legacy() {
        let mock = MockRpcService {
            block_response: r#"{"jsonrpc":"2.0","id":1,"result":null}"#.into(),
            // If routing incorrectly hits local for getLogs, it would return success.
            other_response: r#"{"jsonrpc":"2.0","id":1,"result":[]}"#.into(),
        };

        let response = super::handle_eth_get_logs(
            make_get_logs_by_hash_request(TEST_BLOCK_HASH),
            reqwest::Client::new(),
            make_test_config(),
            mock,
        )
        .await;

        assert!(
            response.is_error(),
            "expected forward-to-legacy error when block not found locally, got: {}",
            response.as_json().get()
        );
    }

    #[test]
    fn test_parse_eth_get_logs_params_both_blocks() {
        let cases = [
            // Range
            (
                r#"[{"fromBlock":"0x1","toBlock":"latest"}]"#,
                Some(GetLogsParams::Range(1, u64::MAX)),
            ),
            (r#"[{"fromBlock":"0x1","toBlock":"earliest"}]"#, None),
            (r#"[{"fromBlock":"latest","toBlock":"0x64"}]"#, None),
            (r#"[{"fromBlock":"earliest","toBlock":"0x64"}]"#, Some(GetLogsParams::Range(0, 100))),
            (r#"[{"fromBlock":"0x1","toBlock":"0x64"}]"#, Some(GetLogsParams::Range(1, 100))),
            (r#"[{"fromBlock":"0x1"}]"#, Some(GetLogsParams::Range(1, u64::MAX))),
            (r#"[{"toBlock":"0x64"}]"#, None),
            (r#"[{}]"#, Some(GetLogsParams::Range(u64::MAX, u64::MAX))),
            // Blockhash
            (
                r#"[{"blockHash":"0x8c83240f457f709b4574dd57afb656242418ea481325ea3c284c4ba144c1e032"}]"#,
                Some(GetLogsParams::BlockHash(
                    "0x8c83240f457f709b4574dd57afb656242418ea481325ea3c284c4ba144c1e032".into(),
                )),
            ),
            (
                // invalid block hash
                r#"[{"blockHash":"0x8c83240f457f709b4574dd57afb656242418ea481325ea3c284c4ba144c1e03"}]"#,
                None,
            ),
        ];

        for (params, expected) in cases {
            let result = super::parse_eth_get_logs_params(params);
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn test_modify_eth_get_logs_params_both_blocks() {
        // Original request
        let params = r#"[{"fromBlock":"0x1","toBlock":"0x64"}]"#;
        let params_raw = RawValue::from_string(params.to_string()).unwrap();
        let request = Request::owned("eth_getLogs".to_string(), Some(params_raw), Id::Number(1));

        // Modify to use custom blocks
        let modified = super::modify_eth_get_logs_params(&request, Some(100), Some(200));

        assert!(modified.is_some());
        let modified_req = modified.unwrap();

        // Parse the modified params
        let _p = modified_req.params();
        let modified_params = _p.as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(modified_params).unwrap();
        let filter = parsed.as_array().unwrap().first().unwrap();

        assert_eq!(filter.get("fromBlock").and_then(|v| v.as_str()), Some("0x64"));
        assert_eq!(filter.get("toBlock").and_then(|v| v.as_str()), Some("0xc8"));
    }

    #[test]
    fn test_merge_eth_get_logs_responses_both_have_logs() {
        // Create legacy response with 2 logs
        let legacy_json = r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "result": [
                  {
                      "address": "0x1234567890123456789012345678901234567890",
                      "topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"],
                      "data": "0x0000000000000000000000000000000000000000000000000000000000000001",
                      "blockNumber": "0x63",
                      "transactionHash": "0xaaa",
                      "logIndex": "0x0"
                  },
                  {
                      "address": "0x1234567890123456789012345678901234567890",
                      "topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"],
                      "data": "0x0000000000000000000000000000000000000000000000000000000000000002",
                      "blockNumber": "0x64",
                      "transactionHash": "0xbbb",
                      "logIndex": "0x0"
                  }
              ]
          }"#;

        // Create local response with 2 logs
        let local_json = r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "result": [
                  {
                      "address": "0x1234567890123456789012345678901234567890",
                      "topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"],
                      "data": "0x0000000000000000000000000000000000000000000000000000000000000003",
                      "blockNumber": "0x65",
                      "transactionHash": "0xccc",
                      "logIndex": "0x0"
                  },
                  {
                      "address": "0x1234567890123456789012345678901234567890",
                      "topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"],
                      "data": "0x0000000000000000000000000000000000000000000000000000000000000004",
                      "blockNumber": "0x66",
                      "transactionHash": "0xddd",
                      "logIndex": "0x0"
                  }
              ]
          }"#;

        // Create MethodResponses
        let legacy_value: serde_json::Value = serde_json::from_str(legacy_json).unwrap();
        let local_value: serde_json::Value = serde_json::from_str(local_json).unwrap();

        let legacy_payload =
            jsonrpsee_types::ResponsePayload::success(legacy_value.get("result").unwrap()).into();
        let local_payload =
            jsonrpsee_types::ResponsePayload::success(local_value.get("result").unwrap()).into();

        let legacy_response = MethodResponse::response(Id::Number(1), legacy_payload, usize::MAX);
        let local_response = MethodResponse::response(Id::Number(1), local_payload, usize::MAX);

        // Merge
        let merged =
            super::merge_eth_get_logs_responses(legacy_response, local_response, Id::Number(1));

        // Parse merged response
        let merged_json = merged.as_json().get();
        let merged_parsed: serde_json::Value = serde_json::from_str(merged_json).unwrap();
        let result = merged_parsed.get("result").unwrap().as_array().unwrap();

        // Should have 4 logs total (2 from legacy + 2 from local)
        assert_eq!(result.len(), 4);

        // Check that logs are in order (sorted)
        assert_eq!(result[0].get("blockNumber").unwrap().as_str(), Some("0x63"));
        assert_eq!(result[1].get("blockNumber").unwrap().as_str(), Some("0x64"));
        assert_eq!(result[2].get("blockNumber").unwrap().as_str(), Some("0x65"));
        assert_eq!(result[3].get("blockNumber").unwrap().as_str(), Some("0x66"));
    }
}
