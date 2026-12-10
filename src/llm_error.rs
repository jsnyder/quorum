//! What kind of failure a model call was (#761).
//!
//! Every reviewer failure used to reach the skill audit as `network_error`.
//! In the eval/real fable runs of 2026-12-09 about 630 of those were a spent
//! budget at the proxy (HTTP 400) and 18 were the proxy's own 60 s timeout.
//! The fixes differ (raise the budget, raise the proxy's timeout, re-run), so
//! the kind is carried as a type from the client to the audit record instead
//! of being guessed from a string later.
//!
//! The client (`OpenAiClient`, in the binary) builds this error; the skill
//! executor maps the kind to its audit `FailureReason`, whose variants carry
//! the same names. `message` is stored already redacted and capped: the
//! client sanitises the provider's body before it constructs the error, so
//! no consumer can print an unredacted body by accident.

/// The kind of a failed model call, decided once where the response is seen.
/// Named like the `FailureReason` each is logged as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrorKind {
    /// The key's spend cap or quota is used up: raise it; retrying, or
    /// falling back to another model on the same key, cannot help.
    ProviderBudget,
    /// The key itself is missing, wrong or revoked (HTTP 401, or a 403 that
    /// says so): every model on it fails the same way.
    ProviderAuth,
    /// The key is valid but may not use this model (a plain 403, or wording
    /// like "not allowed to access model"): another model may work, so a
    /// fallback is still tried.
    ProviderModelAccess,
    /// Any other 4xx: the endpoint refused the request as sent (unknown
    /// model, unsupported parameter).
    ProviderRejected,
    /// HTTP 429 after quorum's own retries.
    ModelRateLimit,
    /// The call ran out of time: quorum's client timeout, or a proxy's own
    /// (HTTP 408/504, or a 5xx whose body says it timed out).
    ModelTimeout,
    /// 5xx after quorum's own retries.
    ProviderServerError,
    /// No answer at all: connect or read failure.
    NetworkError,
}

impl LlmErrorKind {
    /// Every kind, for tests that must cover them all.
    pub const ALL: [Self; 8] = [
        Self::ProviderBudget,
        Self::ProviderAuth,
        Self::ProviderModelAccess,
        Self::ProviderRejected,
        Self::ModelRateLimit,
        Self::ModelTimeout,
        Self::ProviderServerError,
        Self::NetworkError,
    ];

    /// Whether the same call might succeed if sent again. A spent budget, a
    /// rejected key, or a refused request will not: retrying those, or
    /// falling back to another model on the same key, only repeats them.
    #[must_use]
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            Self::ModelRateLimit
                | Self::ModelTimeout
                | Self::ProviderServerError
                | Self::NetworkError
        )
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

/// How much of a body classification reads. Error bodies are already capped
/// by the client; this bounds every caller, including an `error` object
/// found in a 2xx answer whose body the client read in full.
pub const CLASSIFY_MAX_BYTES: usize = 16 * 1024;

/// The kind of an HTTP error answer, from its status and raw body.
///
/// The body is consulted because a spent budget arrives under whatever
/// status the endpoint picks (LiteLLM: 400, the same as a malformed request;
/// OpenAI: 429, the same as a rate limit). The wording matched is generic,
/// not one provider's exception names: quorum has no provider-specific paths.
#[must_use]
pub fn classify_http(status: u16, raw_body: &str) -> LlmErrorKind {
    let prefix = bounded_prefix(raw_body, CLASSIFY_MAX_BYTES);
    let cut_json = prefix.len() < raw_body.len() && prefix.trim_start().starts_with('{');
    // A JSON body cut at the bound does not parse, and its prefix need not
    // contain the error: classify it by status alone rather than read
    // unrelated fields as text.
    let body = if cut_json {
        String::new()
    } else {
        error_text(prefix).to_ascii_lowercase()
    };
    // HTTP 402 Payment Required is a spent budget whatever its body says
    // (#777): a depleted account must not send every fallback after it.
    if status == 402 || says_budget_spent(&body) {
        return LlmErrorKind::ProviderBudget;
    }
    // A timeout is only read from the body of a non-4xx answer: a 4xx that
    // mentions "timeout" is a refused request (an unsupported parameter).
    let timed_out =
        !(400..=499).contains(&status) && (body.contains("timed out") || body.contains("timeout"));
    if status == 408 || status == 504 || timed_out {
        return LlmErrorKind::ModelTimeout;
    }
    // #777: a key refused for this model is not a bad key; LiteLLM sends that
    // refusal as a 401, so the wording decides before the status does.
    if (400..=499).contains(&status) && says_model_access_denied(&body) {
        return LlmErrorKind::ProviderModelAccess;
    }
    match status {
        401 => LlmErrorKind::ProviderAuth,
        403 if says_bad_credentials(&body) => LlmErrorKind::ProviderAuth,
        403 => LlmErrorKind::ProviderModelAccess,
        429 => LlmErrorKind::ModelRateLimit,
        500..=599 => LlmErrorKind::ProviderServerError,
        _ => LlmErrorKind::ProviderRejected,
    }
}

/// At most `max` bytes of `s`, cut at a character boundary.
fn bounded_prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// What the body says failed. For a JSON body that is the error's own
/// fields (`message`, `type`, `code`, `detail`, of `error` or of the top
/// level), so words elsewhere in the body (metadata, an echoed request)
/// cannot combine into a kind. Anything else is read as text.
fn error_text(body: &str) -> String {
    use serde_json::Value;
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return body.to_owned();
    };
    match v.get("error").unwrap_or(&v) {
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            let fields: Vec<&str> = ["message", "type", "code", "detail"]
                .iter()
                .filter_map(|k| o.get(*k).and_then(Value::as_str))
                .collect();
            if fields.is_empty() {
                body.to_owned()
            } else {
                fields.join(" ")
            }
        }
        _ => body.to_owned(),
    }
}

/// A valid key refused for this model ("not allowed to access model", "do
/// not have access to model"). `body` is lowercase.
fn says_model_access_denied(body: &str) -> bool {
    body.contains("model")
        && (body.contains("not allowed to access")
            || body.contains("have access to")
            || body.contains("access to model"))
}

/// The key itself is wrong, missing or expired. `body` is lowercase.
fn says_bad_credentials(body: &str) -> bool {
    [
        "api key",
        "api_key",
        "authentication",
        "token",
        "credential",
    ]
    .iter()
    .any(|w| body.contains(w))
}

/// A spend or billing limit that is used up, in any provider's words
/// ("budget has been exceeded", "over budget", "exceeded your current quota
/// ... billing", `insufficient_quota`, credits). A quota over a time window
/// (requests or tokens per minute) is a rate limit, not this: it clears by
/// itself, so it is retried and may fall back. `body` is lowercase.
fn says_budget_spent(body: &str) -> bool {
    let rate_window = [
        "per minute",
        "per second",
        "per hour",
        "per min",
        "requests per",
        "tokens per",
        "rate limit",
        "rate_limit",
    ]
    .iter()
    .any(|w| body.contains(w));
    if rate_window {
        return false;
    }
    let money = [
        "budget",
        "spend",
        "billing",
        "credit",
        "funds",
        "balance",
        "insufficient_quota",
    ]
    .iter()
    .any(|w| body.contains(w));
    let limit = money || (body.contains("quota") && body.contains("plan"));
    let spent = [
        "exceed",
        "over budget",
        "over the budget",
        "over your budget",
        "insufficient_quota",
        "insufficient credit",
        "insufficient funds",
        "insufficient balance",
        "balance is too low",
        "exhausted",
    ]
    .iter()
    .any(|w| body.contains(w));
    limit && spent
}

#[cfg(test)]
mod tests {
    use super::*;
    use LlmErrorKind as K;

    const LITELLM_BUDGET: &str = r#"{"error":{"message":"Budget has been exceeded! Current cost: 100.02, Max budget: 100.0","type":"budget_exceeded","param":null,"code":"400"}}"#;

    #[test]
    fn litellm_budget_error_is_budget_not_a_bad_request() {
        assert_eq!(classify_http(400, LITELLM_BUDGET), K::ProviderBudget);
    }

    #[test]
    fn status_alone_decides_the_other_http_kinds() {
        let body = r#"{"error":{"message":"nope"}}"#;
        assert_eq!(classify_http(401, body), K::ProviderAuth);
        assert_eq!(classify_http(403, body), K::ProviderModelAccess);
        assert_eq!(classify_http(429, body), K::ModelRateLimit);
        assert_eq!(classify_http(400, body), K::ProviderRejected);
        assert_eq!(classify_http(404, body), K::ProviderRejected);
        assert_eq!(classify_http(500, body), K::ProviderServerError);
        assert_eq!(classify_http(503, body), K::ProviderServerError);
    }

    #[test]
    fn a_budget_body_wins_over_its_status() {
        // Whatever status a proxy picks for a spent budget, retrying or
        // re-running cannot help, so the body decides.
        assert_eq!(classify_http(429, LITELLM_BUDGET), K::ProviderBudget);
        assert_eq!(classify_http(500, LITELLM_BUDGET), K::ProviderBudget);
    }

    #[test]
    fn a_proxy_timeout_is_a_timeout_whatever_its_status() {
        // #761: LiteLLM's own per-request timeout (60 s by default) cut off
        // long reviews well inside quorum's 300 s; the fix is the proxy's
        // timeout, so it must not read as a server or bad request.
        let litellm = r#"{"error":{"message":"litellm.Timeout: Connection timed out. Timeout passed=60.0, time taken=60.004 seconds","type":null,"param":null,"code":"408"}}"#;
        assert_eq!(classify_http(408, "{}"), K::ModelTimeout);
        assert_eq!(classify_http(408, litellm), K::ModelTimeout);
        assert_eq!(classify_http(500, litellm), K::ModelTimeout);
    }

    /// Provider-agnostic: the matching is on generic wording, so a spent
    /// budget or quota is recognised from any OpenAI-compatible endpoint, not
    /// only from LiteLLM's exception names. LiteLLM bodies stay as fixtures.
    #[test]
    fn budget_and_quota_wording_is_recognised_from_any_provider() {
        // LiteLLM, user / end-user budget.
        let litellm_user = r#"{"error":{"message":"ExceededBudget: User=u-42 over budget. Spend=10.2, Budget=10.0","type":"auth_error","param":"None","code":"400"}}"#;
        // OpenAI, account quota (HTTP 429, which would otherwise be retried).
        let openai_quota = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#;
        // Any gateway's own wording.
        let plain = "Monthly spend limit: budget exceeded for this API key";
        assert_eq!(classify_http(400, litellm_user), K::ProviderBudget);
        // The same without the exception name: "over budget" alone decides.
        assert_eq!(
            classify_http(400, "End user u-42 is over budget. Spend: 2.0, Budget: 1.0"),
            K::ProviderBudget
        );
        assert_eq!(classify_http(429, litellm_user), K::ProviderBudget);
        assert_eq!(classify_http(429, openai_quota), K::ProviderBudget);
        assert_eq!(classify_http(402, plain), K::ProviderBudget);
        // "budget" alone is not a spent budget.
        assert_eq!(
            classify_http(400, "max_budget must be a number"),
            K::ProviderRejected
        );
    }

    #[test]
    fn timeout_wording_is_recognised_from_any_server_error() {
        assert_eq!(classify_http(504, "{}"), K::ModelTimeout);
        assert_eq!(
            classify_http(502, "upstream request timed out"),
            K::ModelTimeout
        );
        // A request the endpoint refused for naming a timeout parameter is
        // still a refusal.
        assert_eq!(
            classify_http(400, "unknown parameter: timeout"),
            K::ProviderRejected
        );
    }

    /// #777: a key refused for one model is not a bad key. Another model on
    /// the same key may work, so it must not read as `ProviderAuth`, which
    /// ends the fallback chain. The wording decides, under either status:
    /// LiteLLM sends its per-model refusal as a 401.
    #[test]
    fn a_key_refused_one_model_is_model_access_not_a_bad_key() {
        let litellm = r#"{"error":{"message":"Authentication Error, key not allowed to access model. This key can only access models=['gpt-6.1-terra']. Tried to access gpt-6.1-sol","type":"auth_error","param":"None","code":"401"}}"#;
        let openai = r#"{"error":{"message":"You do not have access to model gpt-6.1-sol in this project.","type":"invalid_request_error","code":"model_not_found"}}"#;
        assert_eq!(classify_http(401, litellm), K::ProviderModelAccess);
        assert_eq!(classify_http(403, openai), K::ProviderModelAccess);
        // A bad key is a bad key under either status.
        let bad_key = r#"{"error":{"message":"Incorrect API key provided: sk-...","type":"invalid_request_error","code":"invalid_api_key"}}"#;
        assert_eq!(classify_http(401, bad_key), K::ProviderAuth);
        assert_eq!(classify_http(403, bad_key), K::ProviderAuth);
        assert_eq!(
            classify_http(403, "Authentication failed: token expired"),
            K::ProviderAuth
        );
    }

    /// Only the error itself is read: "budget" in metadata and "exceeded"
    /// in the message are two unrelated facts, not a spent budget.
    #[test]
    fn budget_words_in_unrelated_parts_of_a_body_are_not_a_spent_budget() {
        let body = r#"{"error":{"message":"This request exceeded the model's context window","type":"invalid_request_error"},"metadata":{"team_budget":"team-a"}}"#;
        assert_eq!(classify_http(400, body), K::ProviderRejected);
    }

    /// Classification reads a bounded prefix of the body, whatever the
    /// caller passed: wording past the bound is not consulted.
    #[test]
    fn classification_reads_a_bounded_prefix_of_the_body() {
        let body = format!(
            "{} budget has been exceeded",
            "x".repeat(CLASSIFY_MAX_BYTES)
        );
        assert_eq!(classify_http(400, &body), K::ProviderRejected);
    }

    /// #777: a JSON body cut at the bound no longer parses, and its prefix
    /// is metadata, not the error. Reading that prefix as text would let
    /// unrelated words decide, so the status alone does.
    #[test]
    fn a_json_body_cut_at_the_bound_is_classified_by_status_alone() {
        let body = format!(
            r#"{{"metadata":{{"note":"team budget exceeded last month"}},"pad":"{}","error":{{"message":"bad parameter"}}}}"#,
            "x".repeat(CLASSIFY_MAX_BYTES)
        );
        assert_eq!(classify_http(400, &body), K::ProviderRejected);
    }

    /// #777: a request-rate or token-rate quota is a rate limit: it clears
    /// in seconds, so it is retried and may fall back. Only a spend or
    /// billing limit is a spent budget.
    #[test]
    fn a_rate_window_quota_is_a_rate_limit_not_a_spent_budget() {
        let gemini_rpm = r#"{"error":{"code":429,"message":"Quota exceeded for metric: generate_content_free_tier_requests, limit: 15. Requests per minute. Please retry in 5 seconds.","status":"RESOURCE_EXHAUSTED"}}"#;
        let tpm = r#"{"error":{"message":"Quota exceeded: tokens per minute limit of 30000 reached. Please try again in 2s.","type":"tokens","code":"rate_limit_exceeded"}}"#;
        assert_eq!(classify_http(429, gemini_rpm), K::ModelRateLimit);
        assert_eq!(classify_http(429, tpm), K::ModelRateLimit);
        // Spend and billing limits stay budgets.
        let openai_billing = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        let credits = "Insufficient credits: your credit balance has been exceeded";
        assert_eq!(classify_http(429, openai_billing), K::ProviderBudget);
        assert_eq!(classify_http(402, credits), K::ProviderBudget);
    }

    /// #777: a depleted account must not read as a refused request, or
    /// every fallback model spends another call on it. HTTP 402 is a spent
    /// budget whatever it says; "insufficient credits" is one under any
    /// status.
    #[test]
    fn payment_required_and_depleted_credit_are_a_spent_budget() {
        let plain = r#"{"error":{"message":"Insufficient credits"}}"#;
        assert_eq!(classify_http(402, plain), K::ProviderBudget);
        assert_eq!(classify_http(402, "{}"), K::ProviderBudget);
        assert_eq!(classify_http(400, plain), K::ProviderBudget);
        assert_eq!(classify_http(429, plain), K::ProviderBudget);
        assert_eq!(
            classify_http(400, "Your credit balance is too low to access the API"),
            K::ProviderBudget
        );
        assert_eq!(
            classify_http(400, "Insufficient funds on this account"),
            K::ProviderBudget
        );
        assert_eq!(
            classify_http(429, "Monthly spend exhausted for this key"),
            K::ProviderBudget
        );
        // A rate window is still a rate limit, even next to money words.
        assert_eq!(
            classify_http(
                429,
                "Credit quota exhausted: requests per minute limit reached"
            ),
            K::ModelRateLimit
        );
    }
}
