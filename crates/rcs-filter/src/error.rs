//! Typed `thiserror` errors for the RCS Filter library.

use thiserror::Error;

/// Convenience result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, FilterError>;

/// All fallible operations in the filter surface one of these typed errors so callers
/// (the background worker, the startup loader) can branch on the failure mode.
#[derive(Debug, Error)]
pub enum FilterError {
    /// Transport-level failure talking to RCS (connection refused, timeout, TLS, …).
    #[error("rcs transport error: {0}")]
    Transport(String),

    /// The configured connect or total-request deadline elapsed.
    #[error("rcs request timed out: {0}")]
    Timeout(String),

    /// RCS responded with an unexpected (non-2xx / non-202) HTTP status.
    #[error("rcs unexpected status: {0}")]
    UnexpectedStatus(u16),

    /// Response body could not be decoded into the expected schema.
    #[error("rcs decode error: {0}")]
    Decode(String),

    /// `protocol_version` returned by RCS is outside the locally supported set
    /// (see [`crate::config::SUPPORTED_PROTOCOL_VERSIONS`]).
    #[error("unsupported protocol_version: {0}")]
    UnsupportedProtocol(u32),

    /// Configuration is invalid (e.g. `enabled=true` without an `rcs_base_url`).
    #[error("filter configuration error: {0}")]
    Config(String),

    /// One or more rules in an otherwise well-formed `/rules` response failed per-rule
    /// validation (e.g. empty `event_abis`, duplicate id, invalid JSONLogic). Surfaced as
    /// an error — rather than silently installing the valid subset — so a partially-invalid
    /// batch never replaces the currently-active rule set.
    #[error("rule set contains {0} invalid rule(s), rejecting entire update: {1:?}")]
    InvalidRules(usize, Vec<crate::rules::RejectedRule>),
}

/// How the deny reporter must treat one failed `POST /deny-records/batch-submit` attempt.
///
/// Every variant backs off before the next request; they differ in what happens to the in-flight
/// batch. Only [`Self::Retry`] and [`Self::Misconfigured`] keep resending the same batch, so a
/// permanently incompatible ("poison") batch can never occupy the reporter forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReportDisposition {
    /// Transient: transport/timeout, 408, 425, 429 or 5xx. Keep the batch, exponential backoff.
    Retry,
    /// 413: split the batch; a single record that is still too large is discarded on its own.
    ShrinkBatch,
    /// 400, 409, 422 or another non-retryable 4xx: the batch is discarded (never resent).
    DiscardBatch,
    /// 401/403 (auth/config) or 404/405 (endpoint unsupported or misconfigured): keep the batch
    /// but retry only at the capped backoff, so the reporter never hot-loops. The reporter is not
    /// switched off automatically; only `deny_report_enabled=false` does that.
    Misconfigured(&'static str),
    /// The request was answered but the response is not the expected protocol (202 with an
    /// undecodable body, or an unexpected 1xx/2xx/3xx). Retried a bounded number of times, then
    /// the batch is discarded.
    ProtocolMismatch,
}

impl FilterError {
    /// Classifies a deny-report failure by retryability.
    pub fn deny_report_disposition(&self) -> DenyReportDisposition {
        match self {
            Self::Transport(_) | Self::Timeout(_) => DenyReportDisposition::Retry,
            Self::UnexpectedStatus(status) => match *status {
                408 | 425 | 429 | 500..=599 => DenyReportDisposition::Retry,
                413 => DenyReportDisposition::ShrinkBatch,
                401 | 403 => DenyReportDisposition::Misconfigured("auth_rejected"),
                404 | 405 => DenyReportDisposition::Misconfigured("endpoint_unsupported"),
                400..=499 => DenyReportDisposition::DiscardBatch,
                _ => DenyReportDisposition::ProtocolMismatch,
            },
            Self::Decode(_) | Self::UnsupportedProtocol(_) => {
                DenyReportDisposition::ProtocolMismatch
            }
            // Not produced by the deny client; keep the batch rather than lose records.
            Self::Config(_) | Self::InvalidRules(..) => DenyReportDisposition::Retry,
        }
    }

    /// Low-cardinality failure class for logs.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Transport(_) => "transport",
            Self::Timeout(_) => "timeout",
            Self::UnexpectedStatus(_) => "unexpected_status",
            Self::Decode(_) => "decode",
            Self::UnsupportedProtocol(_) => "unsupported_protocol",
            Self::Config(_) => "config",
            Self::InvalidRules(..) => "invalid_rules",
        }
    }

    /// The HTTP status, when the failure is an unexpected status.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::UnexpectedStatus(status) => Some(*status),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_report_failures_are_classified_by_retryability() {
        use DenyReportDisposition::*;
        let status = FilterError::UnexpectedStatus;
        let cases = [
            (FilterError::Transport("refused".into()), Retry),
            (FilterError::Timeout("deadline".into()), Retry),
            (status(408), Retry),
            (status(425), Retry),
            (status(429), Retry),
            (status(500), Retry),
            (status(503), Retry),
            (status(599), Retry),
            (status(413), ShrinkBatch),
            (status(400), DiscardBatch),
            (status(409), DiscardBatch),
            (status(422), DiscardBatch),
            (status(410), DiscardBatch),
            (status(401), Misconfigured("auth_rejected")),
            (status(403), Misconfigured("auth_rejected")),
            (status(404), Misconfigured("endpoint_unsupported")),
            (status(405), Misconfigured("endpoint_unsupported")),
            (status(200), ProtocolMismatch),
            (status(204), ProtocolMismatch),
            (status(302), ProtocolMismatch),
            (FilterError::Decode("bad json".into()), ProtocolMismatch),
            (FilterError::UnsupportedProtocol(9), ProtocolMismatch),
        ];
        for (error, expected) in cases {
            assert_eq!(error.deny_report_disposition(), expected, "{error}");
        }
    }
}
