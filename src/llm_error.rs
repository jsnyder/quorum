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
    /// Anything else the endpoint answered that quorum does not yet name.
    Network,
}

impl LlmErrorKind {
    /// The audit-log reason this kind is recorded under.
    #[must_use]
    pub fn failure_reason(self) -> FailureReason {
        match self {
            Self::Budget => FailureReason::ProviderBudget,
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
pub fn classify_http(_status: u16, raw_body: &str) -> LlmErrorKind {
    let body = raw_body.to_ascii_lowercase();
    if body.contains("budget has been exceeded")
        || body.contains("budget_exceeded")
        || body.contains("budgetexceedederror")
    {
        LlmErrorKind::Budget
    } else {
        LlmErrorKind::Network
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
}
