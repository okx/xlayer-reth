//! Handles logic for deciding how to route for `trace_filter`.
//!
//! Routing follows the same range rules as `eth_getLogs`, using the
//! (fromBlock, toBlock) of the first filter object:
//!
//! 1. Pure Legacy
//!    Condition: to_block < cutoff_block
//!    The original request is forwarded to legacy unchanged.
//!
//! 2. Pure local
//!    Condition: from_block >= cutoff_block
//!    The original request is served locally unchanged.
//!
//! 3. Hybrid
//!    Condition: from_block < cutoff_block && to_block >= cutoff_block
//!    Split into legacy [from_block, cutoff - 1] and local [cutoff, to_block],
//!    queried concurrently. Results are concatenated and sorted by `blockNumber`.
//!    All non-range filter fields (addresses, `after`, `count`, ...) are passed
//!    unchanged to both sides; no global pagination or dedup is applied.
//!
//! Special Cases
//! from_block: earliest
//!     These get converted to 0
//! to_block: latest/pending/finalized/safe, missing or unrecognized
//!     These get converted to u64::MAX for the routing decision
use crate::get_logs::{
    merge_range_responses, modify_eth_get_logs_params, parse_block_number_string,
};
use crate::LegacyRpcRouterService;
use jsonrpsee::{
    server::middleware::rpc::RpcServiceT,
    types::{error::INVALID_PARAMS_CODE, ErrorObject},
    MethodResponse,
};
use jsonrpsee_types::Request;
use serde_json::value::RawValue;
use tracing::debug;

/// Parse `trace_filter` params to extract the block range of the first filter
/// object, using the same block-number rules as `eth_getLogs`.
///
/// Returns `None` (route locally) when the params are not a non-empty array
/// whose first element is an object, or when from_block > to_block.
#[inline]
fn parse_trace_filter_range(params: &str) -> Option<(u64, u64)> {
    let parsed: serde_json::Value = serde_json::from_str(params).ok()?;
    let filter_obj = parsed.as_array()?.first()?.as_object()?;

    let block_of = |key: &str| {
        filter_obj
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(parse_block_number_string)
            .unwrap_or(u64::MAX)
    };
    let from_block = block_of("fromBlock");
    let to_block = block_of("toBlock");

    // Fallback to normal routing
    if from_block > to_block {
        return None;
    }

    Some((from_block, to_block))
}

/// Build the local half of a hybrid `trace_filter`: `fromBlock` is set to the
/// cutoff and every other field is kept, including the caller's `toBlock`.
///
/// A `toBlock` block tag (latest/pending/safe/finalized) is removed so the local
/// node bounds the range at its own head: the local `trace_filter` only accepts
/// numeric bounds, and rewriting the tag to u64::MAX would exceed its range limit.
fn local_trace_filter_request<'a>(
    original_req: &Request<'a>,
    cutoff_block: u64,
) -> Option<Request<'a>> {
    let params_ref = original_req.params();
    let mut parsed: serde_json::Value = serde_json::from_str(params_ref.as_str()?).ok()?;
    let filter_obj = parsed.as_array_mut()?.first_mut()?.as_object_mut()?;

    filter_obj
        .insert("fromBlock".to_string(), serde_json::Value::String(format!("0x{cutoff_block:x}")));
    if matches!(
        filter_obj.get("toBlock").and_then(|v| v.as_str()),
        Some("latest" | "pending" | "safe" | "finalized")
    ) {
        filter_obj.remove("toBlock");
    }

    let params_raw = RawValue::from_string(serde_json::to_string(&parsed).ok()?).ok()?;
    Some(Request::owned(
        original_req.method_name().to_string(),
        Some(params_raw),
        original_req.id(),
    ))
}

/// Block number of a trace item. Parity-style traces carry `blockNumber` as a
/// JSON number; a `0x`-prefixed hex string is also accepted.
fn trace_block_number(trace: &serde_json::Value) -> u64 {
    match trace.get("blockNumber") {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => match s.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).unwrap_or(0),
            None => s.parse().unwrap_or(0),
        },
        _ => 0,
    }
}

/// Handle trace_filter routing logic.
///
/// Determines whether to route to legacy, local, or use hybrid approach
/// based on the block range in the request.
pub(crate) async fn handle_trace_filter<S>(
    req: Request<'_>,
    client: reqwest::Client,
    config: std::sync::Arc<crate::LegacyRpcRouterConfig>,
    inner: S,
) -> MethodResponse
where
    S: RpcServiceT<MethodResponse = MethodResponse> + Send + Sync + Clone + 'static,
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

    let Some((from_block, to_block)) = parse_trace_filter_range(params) else {
        debug!(target:"xlayer_legacy_rpc", "No legacy routing for method = trace_filter (unrecognized range)");
        return inner.call(req).await;
    };

    if to_block < cutoff_block {
        debug!(
            target:"xlayer_legacy_rpc",
            "trace_filter pure legacy routing (from_block = {}, to_block = {})",
            from_block, to_block
        );
        return service.forward_to_legacy(req).await;
    }

    if from_block >= cutoff_block {
        debug!(
            target:"xlayer_legacy_rpc",
            "trace_filter pure local routing (from_block = {}, to_block = {})",
            from_block, to_block
        );
        return inner.call(req).await;
    }

    // Hybrid: legacy [from_block, cutoff - 1] and local [cutoff, to_block]
    let legacy_req = modify_eth_get_logs_params(&req, Some(from_block), Some(cutoff_block - 1));
    let local_req = local_trace_filter_request(&req, cutoff_block);

    let (Some(legacy_req), Some(local_req)) = (legacy_req, local_req) else {
        debug!(target:"xlayer_legacy_rpc", "No legacy routing for method = trace_filter (split failed)");
        return inner.call(req).await;
    };

    debug!(
        target:"xlayer_legacy_rpc",
        "trace_filter hybrid routing (from_block = {}, {}) and ({}, to_block = {})",
        from_block,
        cutoff_block - 1,
        cutoff_block,
        to_block
    );

    let (legacy_response, local_response) =
        tokio::join!(async { service.forward_to_legacy(legacy_req).await }, async {
            inner.call(local_req).await
        });

    merge_range_responses(legacy_response, local_response, req.id(), trace_block_number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LegacyRpcRouterConfig;
    use jsonrpsee::core::middleware::{Batch, Notification};
    use jsonrpsee::types::ErrorObjectOwned;
    use jsonrpsee_types::Id;
    use serde_json::{json, Value};
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Cutoff used across routing tests (matches the PRD examples).
    const C: u64 = 300;
    /// Dead loopback endpoint: forwarding fails fast with INTERNAL_ERROR (-32603).
    const DEAD_LEGACY: &str = "http://127.0.0.1:1";

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Local (inner) mock: records every call and answers with the canned
    /// result for the method (or an error), echoing the caller's request id.
    #[derive(Clone, Default)]
    struct LocalMock {
        results: Arc<Vec<(String, Result<Value, i32>)>>,
        calls: Calls,
    }

    impl LocalMock {
        fn new(results: Vec<(&str, Result<Value, i32>)>) -> Self {
            let results = results.into_iter().map(|(m, r)| (m.to_string(), r)).collect();
            Self { results: Arc::new(results), calls: Calls::default() }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RpcServiceT for LocalMock {
        type MethodResponse = MethodResponse;
        type NotificationResponse = MethodResponse;
        type BatchResponse = MethodResponse;

        fn call<'a>(
            &self,
            req: Request<'a>,
        ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
            let params = req
                .params()
                .as_str()
                .and_then(|p| serde_json::from_str(p).ok())
                .unwrap_or(Value::Null);
            self.calls.lock().unwrap().push((req.method_name().to_string(), params));
            let result = self
                .results
                .iter()
                .find(|(m, _)| m == req.method_name())
                .map(|(_, r)| r.clone())
                .unwrap_or_else(|| Ok(json!("LOCAL_OK")));
            let id = req.id().into_owned();
            Box::pin(async move {
                match result {
                    Ok(v) => MethodResponse::response(
                        id,
                        jsonrpsee_types::ResponsePayload::success(&v).into(),
                        usize::MAX,
                    ),
                    Err(code) => MethodResponse::error(
                        id,
                        ErrorObjectOwned::owned(code, "local error", None::<()>),
                    ),
                }
            })
        }

        fn batch<'a>(
            &self,
            _req: Batch<'a>,
        ) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
            Box::pin(async {
                MethodResponse::error(
                    Id::Number(1),
                    ErrorObjectOwned::owned(-32600, "batch not supported in mock", None::<()>),
                )
            })
        }

        fn notification<'a>(
            &self,
            _n: Notification<'a>,
        ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
            Box::pin(async {
                MethodResponse::error(
                    Id::Number(1),
                    ErrorObjectOwned::owned(-32600, "Not implemented", None::<()>),
                )
            })
        }
    }

    /// Minimal HTTP legacy endpoint on loopback. Records each JSON-RPC body and
    /// replies with `respond(body)`; `None` means never reply (timeout case).
    async fn spawn_legacy(
        respond: fn(&Value) -> Option<String>,
    ) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let recorded = bodies.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let body = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(idx) = text.find("\r\n\r\n") {
                            let len = text[..idx]
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())?
                                })
                                .unwrap_or(0);
                            if buf.len() >= idx + 4 + len {
                                break serde_json::from_slice::<Value>(
                                    &buf[idx + 4..idx + 4 + len],
                                )
                                .unwrap_or(Value::Null);
                            }
                        }
                    };
                    recorded.lock().unwrap().push(body.clone());
                    let Some(reply) = respond(&body) else {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        return;
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        (url, bodies)
    }

    fn legacy_traces(_: &Value) -> Option<String> {
        Some(
            json!({"jsonrpc":"2.0","id":1,"result":[
                {"blockNumber": 150, "src": "legacy"},
                {"blockNumber": 200, "src": "legacy"}
            ]})
            .to_string(),
        )
    }

    fn legacy_empty(_: &Value) -> Option<String> {
        Some(r#"{"jsonrpc":"2.0","id":1,"result":[]}"#.to_string())
    }

    fn legacy_rpc_error(_: &Value) -> Option<String> {
        Some(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"legacy boom"}}"#
                .to_string(),
        )
    }

    fn legacy_hang(_: &Value) -> Option<String> {
        None
    }

    fn service(
        local: LocalMock,
        legacy_endpoint: &str,
        enabled: bool,
        cutoff_block: u64,
    ) -> LegacyRpcRouterService<LocalMock> {
        let config = LegacyRpcRouterConfig {
            enabled,
            legacy_endpoint: legacy_endpoint.to_string(),
            cutoff_block,
            timeout: Duration::from_millis(500),
        };
        LegacyRpcRouterService {
            inner: local,
            config: Arc::new(config),
            client: reqwest::Client::builder().timeout(Duration::from_millis(500)).build().unwrap(),
        }
    }

    fn trace_req(params: Value, id: u64) -> Request<'static> {
        let raw = RawValue::from_string(params.to_string()).unwrap();
        Request::owned("trace_filter".to_string(), Some(raw), Id::Number(id))
    }

    fn body(resp: &MethodResponse) -> Value {
        serde_json::from_str(resp.as_json().get()).unwrap()
    }

    fn local_traces() -> Result<Value, i32> {
        Ok(json!([{"blockNumber": 350, "src": "local"}, {"blockNumber": 301, "src": "local"}]))
    }

    /// A filter with every non-range field set, to check passthrough.
    fn full_filter(from: &str, to: &str) -> Value {
        json!([{
            "fromBlock": from,
            "toBlock": to,
            "fromAddress": ["0x1111111111111111111111111111111111111111"],
            "toAddress": ["0x2222222222222222222222222222222222222222"],
            "mode": "intersection",
            "after": 1,
            "count": 2
        }])
    }

    /// Strip the range fields so the remaining filter fields can be compared.
    fn non_range_fields(params: &Value) -> Value {
        let mut filter = params[0].clone();
        let obj = filter.as_object_mut().unwrap();
        obj.remove("fromBlock");
        obj.remove("toBlock");
        filter
    }

    // ---- pure helpers -------------------------------------------------------

    #[test]
    fn test_parse_trace_filter_range() {
        let cases = [
            (r#"[{"fromBlock":"0x64","toBlock":"0x12b"}]"#, Some((100, 299))),
            (r#"[{"fromBlock":"earliest","toBlock":"latest"}]"#, Some((0, u64::MAX))),
            (r#"[{"fromBlock":"0x1","toBlock":"pending"}]"#, Some((1, u64::MAX))),
            (r#"[{"fromBlock":"0x1"}]"#, Some((1, u64::MAX))),
            (r#"[{}]"#, Some((u64::MAX, u64::MAX))),
            // Non-string / unrecognized values default to u64::MAX
            (r#"[{"fromBlock":1,"toBlock":"0x64"}]"#, None),
            (r#"[{"fromBlock":"0x1","toBlock":"foo"}]"#, Some((1, u64::MAX))),
            // from > to, or not a filter object -> local
            (r#"[{"fromBlock":"0x64","toBlock":"0x1"}]"#, None),
            (r#"[{"toBlock":"0x64"}]"#, None),
            (r#"[]"#, None),
            (r#"["0x1"]"#, None),
            (r#"{"fromBlock":"0x1"}"#, None),
        ];
        for (params, expected) in cases {
            assert_eq!(parse_trace_filter_range(params), expected, "params = {params}");
        }
    }

    #[test]
    fn test_local_trace_filter_request_keeps_to_block_and_other_fields() {
        let original = full_filter("0x64", "0x1f4");
        let local = local_trace_filter_request(&trace_req(original.clone(), 7), C).unwrap();
        let params: Value = serde_json::from_str(local.params().as_str().unwrap()).unwrap();
        assert_eq!(params[0]["fromBlock"], "0x12c");
        assert_eq!(params[0]["toBlock"], "0x1f4");
        assert_eq!(non_range_fields(&params), non_range_fields(&original));
        assert_eq!(local.id(), Id::Number(7));

        // Block tag -> removed so local bounds the range at its head.
        let local = local_trace_filter_request(&trace_req(full_filter("earliest", "latest"), 1), C)
            .unwrap();
        let params: Value = serde_json::from_str(local.params().as_str().unwrap()).unwrap();
        assert_eq!(params[0]["fromBlock"], "0x12c");
        assert!(params[0].get("toBlock").is_none());

        // Missing toBlock stays missing.
        let local =
            local_trace_filter_request(&trace_req(json!([{"fromBlock":"0x1"}]), 1), C).unwrap();
        let params: Value = serde_json::from_str(local.params().as_str().unwrap()).unwrap();
        assert!(params[0].get("toBlock").is_none());
    }

    #[test]
    fn test_trace_block_number() {
        assert_eq!(trace_block_number(&json!({"blockNumber": 350})), 350);
        assert_eq!(trace_block_number(&json!({"blockNumber": "0x15e"})), 350);
        assert_eq!(trace_block_number(&json!({"blockNumber": "350"})), 350);
        assert_eq!(trace_block_number(&json!({})), 0);
    }

    // ---- routing ------------------------------------------------------------

    /// [100, 299] with C = 300 -> legacy receives the original params; no local trace.
    #[tokio::test]
    async fn pure_legacy_forwards_original_params() {
        let (url, legacy_calls) = spawn_legacy(legacy_traces).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), &url, true, C);

        let params = full_filter("0x64", "0x12b");
        let resp = svc.call(trace_req(params.clone(), 42)).await;

        let json = body(&resp);
        assert_eq!(json["id"], 42);
        assert_eq!(json["result"][0]["src"], "legacy");
        let legacy_calls = legacy_calls.lock().unwrap().clone();
        assert_eq!(legacy_calls.len(), 1);
        assert_eq!(legacy_calls[0]["method"], "trace_filter");
        assert_eq!(legacy_calls[0]["params"], params);
        assert!(local.calls().is_empty(), "pure legacy must not trace locally");
    }

    /// [300, 500] with C = 300 -> local only; boundary block C is local.
    #[tokio::test]
    async fn pure_local_does_not_touch_legacy() {
        let (url, legacy_calls) = spawn_legacy(legacy_traces).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), &url, true, C);

        let params = full_filter("0x12c", "0x1f4");
        let resp = svc.call(trace_req(params.clone(), 5)).await;

        assert_eq!(body(&resp)["id"], 5);
        assert_eq!(body(&resp)["result"][0]["src"], "local");
        assert!(legacy_calls.lock().unwrap().is_empty());
        assert_eq!(local.calls(), vec![("trace_filter".to_string(), params)]);
    }

    /// C-1 / C / C+1 boundaries route by data ownership.
    #[tokio::test]
    async fn boundary_heights_route_by_ownership() {
        let local = LocalMock::new(vec![("trace_filter", Ok(json!([])))]);
        let svc = service(local.clone(), DEAD_LEGACY, true, C);

        // [C-1, C-1] -> legacy (dead endpoint -> -32603)
        let resp = svc.call(trace_req(json!([{"fromBlock":"0x12b","toBlock":"0x12b"}]), 1)).await;
        assert_eq!(body(&resp)["error"]["code"], -32603);
        assert!(local.calls().is_empty());

        // [C, C] and [C+1, C+1] -> local
        for hex in ["0x12c", "0x12d"] {
            let resp = svc.call(trace_req(json!([{"fromBlock":hex,"toBlock":hex}]), 1)).await;
            assert!(resp.is_success(), "{hex} must route local");
        }
        assert_eq!(local.calls().len(), 2);
    }

    /// [100, 500] with C = 300 -> legacy [100, 299] + local [300, 500], merged ascending.
    #[tokio::test]
    async fn hybrid_splits_passes_fields_and_merges_sorted() {
        let (url, legacy_calls) = spawn_legacy(legacy_traces).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), &url, true, C);

        let params = full_filter("0x64", "0x1f4");
        let resp = svc.call(trace_req(params.clone(), 9)).await;

        let json = body(&resp);
        assert_eq!(json["id"], 9);
        let blocks: Vec<u64> = json["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["blockNumber"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks, vec![150, 200, 301, 350]);

        let legacy_calls = legacy_calls.lock().unwrap().clone();
        assert_eq!(legacy_calls.len(), 1);
        let legacy_params = &legacy_calls[0]["params"];
        assert_eq!(legacy_params[0]["fromBlock"], "0x64");
        assert_eq!(legacy_params[0]["toBlock"], "0x12b");
        assert_eq!(non_range_fields(legacy_params), non_range_fields(&params));

        let local_calls = local.calls();
        assert_eq!(local_calls.len(), 1);
        let local_params = &local_calls[0].1;
        assert_eq!(local_params[0]["fromBlock"], "0x12c");
        assert_eq!(local_params[0]["toBlock"], "0x1f4");
        assert_eq!(non_range_fields(local_params), non_range_fields(&params));
    }

    /// earliest..latest with C > 0 is hybrid.
    #[tokio::test]
    async fn hybrid_earliest_to_latest() {
        let (url, legacy_calls) = spawn_legacy(legacy_empty).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), &url, true, C);

        let resp =
            svc.call(trace_req(json!([{"fromBlock":"earliest","toBlock":"latest"}]), 1)).await;

        assert_eq!(body(&resp)["result"].as_array().unwrap().len(), 2);
        let legacy_calls = legacy_calls.lock().unwrap().clone();
        assert_eq!(legacy_calls[0]["params"][0]["fromBlock"], "0x0");
        assert_eq!(legacy_calls[0]["params"][0]["toBlock"], "0x12b");
        assert_eq!(local.calls()[0].1[0]["fromBlock"], "0x12c");
    }

    /// One side RPC error in hybrid -> treated as empty, other side returned.
    #[tokio::test]
    async fn hybrid_one_side_error_returns_other_side() {
        let (url, _) = spawn_legacy(legacy_rpc_error).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local, &url, true, C);
        let resp = svc.call(trace_req(full_filter("0x64", "0x1f4"), 3)).await;
        let json = body(&resp);
        assert_eq!(json["id"], 3);
        assert_eq!(json["result"].as_array().unwrap().len(), 2);

        let (url, _) = spawn_legacy(legacy_traces).await;
        let local = LocalMock::new(vec![("trace_filter", Err(-32000))]);
        let svc = service(local, &url, true, C);
        let resp = svc.call(trace_req(full_filter("0x64", "0x1f4"), 3)).await;
        let blocks: Vec<u64> = body(&resp)["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["blockNumber"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks, vec![150, 200]);
    }

    /// Both sides empty -> [].
    #[tokio::test]
    async fn hybrid_both_empty_returns_empty_array() {
        let (url, _) = spawn_legacy(legacy_empty).await;
        let local = LocalMock::new(vec![("trace_filter", Ok(json!([])))]);
        let svc = service(local, &url, true, C);
        let resp = svc.call(trace_req(full_filter("0x64", "0x1f4"), 1)).await;
        assert_eq!(body(&resp)["result"], json!([]));
    }

    /// Selected backend returning [] is final; no re-query on the other side.
    #[tokio::test]
    async fn empty_result_does_not_switch_backend() {
        let (url, _) = spawn_legacy(legacy_empty).await;
        let local = LocalMock::new(vec![("trace_filter", Ok(json!([])))]);
        let svc = service(local.clone(), &url, true, C);
        let resp = svc.call(trace_req(json!([{"fromBlock":"0x64","toBlock":"0x12b"}]), 1)).await;
        assert_eq!(body(&resp)["result"], json!([]));
        assert!(local.calls().is_empty());

        let (url, legacy_calls) = spawn_legacy(legacy_traces).await;
        let svc = service(local.clone(), &url, true, C);
        let resp = svc.call(trace_req(json!([{"fromBlock":"0x12c","toBlock":"0x1f4"}]), 1)).await;
        assert_eq!(body(&resp)["result"], json!([]));
        assert!(legacy_calls.lock().unwrap().is_empty());
    }

    /// Pure legacy: standard RPC error keeps code/message; timeout and
    /// connection failure map to -32603; no local fallback; original id kept.
    #[tokio::test]
    async fn pure_legacy_errors_keep_id_and_do_not_fall_back() {
        let params = json!([{"fromBlock":"0x64","toBlock":"0x12b"}]);
        let local = LocalMock::new(vec![]);

        let (url, _) = spawn_legacy(legacy_rpc_error).await;
        let resp = service(local.clone(), &url, true, C).call(trace_req(params.clone(), 11)).await;
        let json = body(&resp);
        assert_eq!(json["id"], 11);
        assert_eq!(json["error"]["code"], -32000);
        assert_eq!(json["error"]["message"], "legacy boom");

        let (url, _) = spawn_legacy(legacy_hang).await;
        let resp = service(local.clone(), &url, true, C).call(trace_req(params.clone(), 12)).await;
        assert_eq!(body(&resp)["id"], 12);
        assert_eq!(body(&resp)["error"]["code"], -32603);

        let resp = service(local.clone(), DEAD_LEGACY, true, C).call(trace_req(params, 13)).await;
        assert_eq!(body(&resp)["id"], 13);
        assert_eq!(body(&resp)["error"]["code"], -32603);

        assert!(local.calls().is_empty(), "legacy failures must not fall back to local");
    }

    /// Legacy URL not configured -> always local, legacy never contacted.
    #[tokio::test]
    async fn disabled_routes_local() {
        let (url, legacy_calls) = spawn_legacy(legacy_traces).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), &url, false, C);
        for params in [
            json!([{"fromBlock":"0x64","toBlock":"0x12b"}]),
            json!([{"fromBlock":"0x64","toBlock":"0x1f4"}]),
        ] {
            let resp = svc.call(trace_req(params, 1)).await;
            assert_eq!(body(&resp)["result"][0]["src"], "local");
        }
        assert!(legacy_calls.lock().unwrap().is_empty());
        assert_eq!(local.calls().len(), 2);
    }

    /// C = 0 -> no history, legal ranges are local.
    #[tokio::test]
    async fn zero_cutoff_routes_local() {
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), DEAD_LEGACY, true, 0);
        let resp = svc.call(trace_req(json!([{"fromBlock":"earliest","toBlock":"0x1"}]), 1)).await;
        assert!(resp.is_success());
        assert_eq!(local.calls().len(), 1);
    }

    /// Missing params -> -32602; unrecognized filter / inverted range -> local.
    #[tokio::test]
    async fn invalid_params_handling() {
        let local = LocalMock::new(vec![]);
        let svc = service(local.clone(), DEAD_LEGACY, true, C);

        let resp = svc.call(Request::owned("trace_filter".to_string(), None, Id::Number(4))).await;
        let json = body(&resp);
        assert_eq!(json["id"], 4);
        assert_eq!(json["error"]["code"], INVALID_PARAMS_CODE);
        assert_eq!(json["error"]["message"], "Missing required params");

        for params in [json!(["0x1"]), json!([{"fromBlock":"0x1f4","toBlock":"0x64"}]), json!([])] {
            let resp = svc.call(trace_req(params, 1)).await;
            assert!(resp.is_success(), "unrecognized filter must be served locally");
        }
        assert_eq!(local.calls().len(), 3);
    }

    /// Batch with historical and hybrid trace_filter plus another RPC: each item
    /// is routed independently and keeps its own id.
    #[tokio::test]
    async fn batch_routes_each_item_with_own_id() {
        let (url, legacy_calls) = spawn_legacy(legacy_traces).await;
        let local = LocalMock::new(vec![("trace_filter", local_traces())]);
        let svc = service(local.clone(), &url, true, C);

        let mut batch = Batch::new();
        batch.push(trace_req(json!([{"fromBlock":"0x64","toBlock":"0x12b"}]), 21));
        batch.push(trace_req(json!([{"fromBlock":"0x64","toBlock":"0x1f4"}]), 22));
        batch.push(Request::owned(
            "eth_chainId".to_string(),
            Some(RawValue::from_string("[]".to_string()).unwrap()),
            Id::Number(23),
        ));

        let resp = svc.batch(batch).await;
        let items: Vec<Value> = serde_json::from_str(resp.as_json().get()).unwrap();
        assert_eq!(items.len(), 3);
        let by_id = |id: u64| items.iter().find(|i| i["id"] == id).unwrap().clone();

        assert_eq!(by_id(21)["result"].as_array().unwrap().len(), 2);
        let blocks: Vec<u64> = by_id(22)["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["blockNumber"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks, vec![150, 200, 301, 350]);
        assert_eq!(by_id(23)["result"], "LOCAL_OK");

        assert_eq!(legacy_calls.lock().unwrap().len(), 2);
        let local_methods: Vec<String> = local.calls().into_iter().map(|(m, _)| m).collect();
        assert_eq!(local_methods.iter().filter(|m| *m == "trace_filter").count(), 1);
        assert!(local_methods.contains(&"eth_chainId".to_string()));
    }
}
