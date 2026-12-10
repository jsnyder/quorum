//! What kind of failure a model call was (#761).
//!
//! Every reviewer failure used to reach the skill audit as `network_error`.
//! In the eval/real fable runs of 2026-12-09 about 630 of those were a
//! LiteLLM budget cap (HTTP 400, `BudgetExceededError`) and 18 were the
//! proxy's own 60 s timeout. The fixes differ (raise the budget, raise the
//! proxy's `request_timeout`, re-run), so the kind is carried as a type from
//! the client to the audit record instead of being guessed from a string.
//!
//! The client (`OpenAiClient`, in the binary) builds this error; the skill
//! executor reads it. `message` is stored already redacted and capped: the
//! client sanitises the provider's body before it constructs the error, so
//! no consumer can print an unredacted body by accident.

use crate::skill_audit::FailureReason;

/// The kind of a failed model call, decided once where the response is seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrorKind {
    /// The key's spend cap was hit (LiteLLM `BudgetExceededError`): raise the
    /// budget; retrying cannot help.
    Budget,
    /// HTTP 401/403: the key is wrong, revoked, or not allowed this model.
    Auth,
    /// Any other 4xx: the endpoint refused the request as sent (unknown
    /// model, unsupported parameter).
    Rejected,
    /// HTTP 429 after quorum's own retries.
    RateLimited,
    /// The call ran out of time: quorum's client timeout, or a proxy's own
    /// (HTTP 408, or LiteLLM's `litellm.Timeout` under any status).
    Timeout,
    /// 5xx after quorum's own retries.
    Server,
    /// No answer at all: connect or read failure.
    Network,
}

impl LlmErrorKind {
    /// The audit-log reason this kind is recorded under.
    #[must_use]
    pub fn failure_reason(self) -> FailureReason {
        match self {
            Self::Budget => FailureReason::ProviderBudget,
            Self::Auth => FailureReason::ProviderAuth,
            Self::Rejected => FailureReason::ProviderRejected,
            Self::RateLimited => FailureReason::ModelRateLimit,
            Self::Timeout => FailureReason::ModelTimeout,
            Self::Server => FailureReason::ProviderServerError,
            Self::Network => FailureReason::NetworkError,
        }
    }
}

/// A model call that failed, with its kind and the provider's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmCallError {
    pub kind: LlmErrorKind,
    /// The HTTP status, when the endpoint answered at all.
    pub status: Option<u16>,
    /// The provider's message (or the transport error), already redacted and
    /// capped by the client.
    pub message: String,
    /// Which call failed (`"API Error"`, `"Judge API Error"`, ...), so the
    /// rendered error reads as it did before the type existed.
    pub context: &'static str,
}

impl std::fmt::Display for LlmCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} ({status}): {}", self.context, self.message),
            None => write!(f, "{}: {}", self.context, self.message),
        }
    }
}

impl std::error::Error for LlmCallError {}

/// The kind of an HTTP error answer, from its status and raw body.
///
/// The body is consulted because LiteLLM reports a spent budget as HTTP 400,
/// the same status as a malformed request.
#[must_use]
pub fn classify_http(status: u16, raw_body: &str) -> LlmErrorKind {
    let body = raw_body.to_ascii_lowercase();
    if body.contains("budget has been exceeded")
        || body.contains("budget_exceeded")
        || body.contains("budgetexceedederror")
    {
        return LlmErrorKind::Budget;
    }
    if status == 408 || body.contains("litellm.timeout") {
        return LlmErrorKind::Timeout;
    }
    match status {
        401 | 403 => LlmErrorKind::Auth,
        429 => LlmErrorKind::RateLimited,
        500..=599 => LlmErrorKind::Server,
        _ => LlmErrorKind::Rejected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LITELLM_BUDGET: &str = r#"{"error":{"message":"Budget has been exceeded! Current cost: 100.02, Max budget: 100.0","type":"budget_exceeded","param":null,"code":"400"}}"#;

    #[test]
    fn litellm_budget_error_is_budget_not_a_bad_request() {
        assert_eq!(classify_http(400, LITELLM_BUDGET), LlmErrorKind::Budget);
    }

    #[test]
    fn status_alone_decides_the_other_http_kinds() {
        let body = r#"{"error":{"message":"nope"}}"#;
        assert_eq!(classify_http(401, body), LlmErrorKind::Auth);
        assert_eq!(classify_http(403, body), LlmErrorKind::Auth);
        assert_eq!(classify_http(429, body), LlmErrorKind::RateLimited);
        assert_eq!(classify_http(400, body), LlmErrorKind::Rejected);
        assert_eq!(classify_http(404, body), LlmErrorKind::Rejected);
        assert_eq!(classify_http(500, body), LlmErrorKind::Server);
        assert_eq!(classify_http(503, body), LlmErrorKind::Server);
    }

    #[test]
    fn a_budget_body_wins_over_its_status() {
        // Whatever status a proxy picks for a spent budget, retrying or
        // re-running cannot help, so the body decides.
        assert_eq!(classify_http(429, LITELLM_BUDGET), LlmErrorKind::Budget);
        assert_eq!(classify_http(500, LITELLM_BUDGET), LlmErrorKind::Budget);
    }

    #[test]
    fn a_proxy_timeout_is_a_timeout_whatever_its_status() {
        // #761: LiteLLM's own per-request timeout (60 s by default) cut off
        // long reviews well inside quorum's 300 s; the fix is the proxy's
        // `request_timeout`, so it must not read as a server or bad request.
        let litellm = r#"{"error":{"message":"litellm.Timeout: Connection timed out. Timeout passed=60.0, time taken=60.004 seconds","type":null,"param":null,"code":"408"}}"#;
        assert_eq!(classify_http(408, "{}"), LlmErrorKind::Timeout);
        assert_eq!(classify_http(408, litellm), LlmErrorKind::Timeout);
        assert_eq!(classify_http(500, litellm), LlmErrorKind::Timeout);
        assert_eq!(
            LlmErrorKind::Timeout.failure_reason(),
            FailureReason::ModelTimeout
        );
    }

    #[test]
    fn each_kind_has_its_own_audit_reason() {
        use FailureReason as R;
        let cases = [
            (LlmErrorKind::Budget, R::ProviderBudget),
            (LlmErrorKind::Auth, R::ProviderAuth),
            (LlmErrorKind::Rejected, R::ProviderRejected),
            (LlmErrorKind::RateLimited, R::ModelRateLimit),
            (LlmErrorKind::Server, R::ProviderServerError),
            (LlmErrorKind::Network, R::NetworkError),
        ];
        for (kind, reason) in cases {
            assert_eq!(kind.failure_reason(), reason, "{kind:?}");
        }
    }
}
