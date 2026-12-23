pub trait ConfigSource {
    fn get(&self, key: &str) -> Option<String>;
}

pub struct EnvConfigSource;

impl ConfigSource for EnvConfigSource {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

#[cfg(test)]
pub struct MapConfigSource(pub std::collections::HashMap<String, String>);

#[cfg(test)]
impl ConfigSource for MapConfigSource {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

/// Every reasoning effort quorum sends, lowest first: the one list
/// `--reasoning-effort` and `QUORUM_REASONING_EFFORT` are both checked
/// against. `max` and `ultra` are the top of the gpt-6.x ladder.
pub const REASONING_EFFORTS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// The effort sent to `model` when neither `--reasoning-effort` nor
/// `QUORUM_REASONING_EFFORT` is set. `none` only for the model it was
/// measured on, by name and not as "the default model", so that changing the
/// default does not carry it along: gpt-6.1-terra found more of 64 known defects at
/// `none` than at `low` in each of four review modes, at about the same cost
/// (CHANGELOG). Not for every model: OpenAI answers `none` with HTTP 400 for
/// some, gpt-6.1-sol and gpt-6-astra among them. A provider prefix
/// (`openai/gpt-6.1-terra`) names the same model.
pub fn default_reasoning_effort(model: &str) -> &'static str {
    match model.rsplit('/').next() {
        Some("gpt-6.1-terra") => "none",
        _ => "low",
    }
}

/// `s` when it is one of [`REASONING_EFFORTS`] (case-sensitive), else the
/// valid values, for the caller to prefix with the flag or variable name.
pub fn check_reasoning_effort(s: &str) -> Result<String, String> {
    if REASONING_EFFORTS.contains(&s) {
        Ok(s.to_string())
    } else {
        Err(format!(
            "must be one of: {} (got '{s}')",
            REASONING_EFFORTS.join(", ")
        ))
    }
}

/// The service tiers a review can ask for (#939), as OpenAI names them:
/// `flex` is slower and cheaper, `default` is standard processing whatever
/// the provider project is set to.
pub const SERVICE_TIERS: &[&str] = &["default", "flex"];

/// An on/off environment value, case-insensitive; `None` when it is neither.
fn parse_switch(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub struct Config {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    /// `QUORUM_REASONING_EFFORT`, checked at load. `None` when unset or empty.
    pub reasoning_effort: Option<String>,
    /// `QUORUM_BYPASS_PROXY_CACHE`, checked at load: ask the proxy to skip
    /// its response cache. `false` when unset or empty.
    pub bypass_proxy_cache: bool,
    /// `QUORUM_SERVICE_TIER`, checked at load. `None` when unset or empty:
    /// requests then name no tier.
    pub service_tier: Option<String>,
}

impl Config {
    pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
    /// Default reviewer model.
    ///
    /// gpt-6.1-terra from the release after v0.33.0. On `eval/real` (39 real defects from merged
    /// PRs, hits judged by hand, 2026-11-14) it found 13 vs gpt-5.6's 7, at a
    /// fifth of the price ($1/$5 per M tokens vs $5/$30). It also emits more
    /// findings (244 vs 181 over the set), so expect more to triage.
    /// Previously gpt-5.6 (v0.31.0), chosen on the frozen JS recall fixture.
    ///
    /// Note the one-time cost of changing this: `model_fp_rate` is keyed by
    /// `review_model` and falls back to the global FP rate for a model it has
    /// no feedback for, so calibration precision dips until verdicts
    /// accumulate against the new default.
    pub const DEFAULT_MODEL: &str = "gpt-6.1-terra";

    pub fn load(source: &dyn ConfigSource) -> anyhow::Result<Self> {
        let base_url = Self::get_trimmed(source, "QUORUM_BASE_URL")
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or_else(|| Self::DEFAULT_BASE_URL.into());

        Self::validate_url(&base_url)?;

        let api_key = Self::get_trimmed(source, "QUORUM_API_KEY");

        let model =
            Self::get_trimmed(source, "QUORUM_MODEL").unwrap_or_else(|| Self::DEFAULT_MODEL.into());

        // Checked here, before any file is reviewed: an unknown value used to
        // go to the provider verbatim on every call.
        let reasoning_effort = Self::get_trimmed(source, "QUORUM_REASONING_EFFORT")
            .map(|v| check_reasoning_effort(&v))
            .transpose()
            .map_err(|e| anyhow::anyhow!("QUORUM_REASONING_EFFORT {e}"))?;

        // Checked for the same reason: an unrecognised value (`TRUE`, `y`)
        // used to read as "off", so the cache stayed on without a word.
        let bypass_proxy_cache = match Self::get_trimmed(source, "QUORUM_BYPASS_PROXY_CACHE") {
            None => false,
            Some(v) => parse_switch(&v).ok_or_else(|| {
                anyhow::anyhow!(
                    "QUORUM_BYPASS_PROXY_CACHE must be one of: 1, true, yes, on, 0, false, no, off \
                     (got '{v}')"
                )
            })?,
        };

        let service_tier = Self::get_trimmed(source, "QUORUM_SERVICE_TIER");
        if let Some(v) = &service_tier
            && !SERVICE_TIERS.contains(&v.as_str())
        {
            anyhow::bail!(
                "QUORUM_SERVICE_TIER must be one of: {} (got '{v}')",
                SERVICE_TIERS.join(", ")
            );
        }

        Ok(Config {
            base_url,
            api_key,
            model,
            reasoning_effort,
            bypass_proxy_cache,
            service_tier,
        })
    }

    /// Whether a client asks the proxy to skip its response cache:
    /// `no_cache_flag` (`--no-cache`) or `QUORUM_BYPASS_PROXY_CACHE`. The
    /// daemon and the MCP server have no flag and pass `false`.
    pub fn resolve_bypass_proxy_cache(&self, no_cache_flag: bool) -> bool {
        no_cache_flag || self.bypass_proxy_cache
    }

    /// The reasoning effort the user chose: `flag` (`--reasoning-effort`),
    /// else `QUORUM_REASONING_EFFORT`. `None` leaves each request to its
    /// model's [`default_reasoning_effort`]. The daemon and the MCP server
    /// have no flag and pass `None`.
    pub fn resolve_reasoning_effort(&self, flag: Option<&str>) -> Option<String> {
        flag.or(self.reasoning_effort.as_deref())
            .map(str::to_string)
    }

    fn validate_url(base_url: &str) -> anyhow::Result<()> {
        let parsed = url::Url::parse(base_url)
            .map_err(|e| anyhow::anyhow!("Invalid QUORUM_BASE_URL: {e}"))?;
        let is_local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
        if parsed.scheme() != "https" && !is_local {
            anyhow::bail!("QUORUM_BASE_URL must use https (http allowed only for localhost)");
        }
        Ok(())
    }

    fn get_trimmed(source: &dyn ConfigSource, key: &str) -> Option<String> {
        source
            .get(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn source_from(pairs: &[(&str, &str)]) -> MapConfigSource {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        MapConfigSource(map)
    }

    fn empty_source() -> MapConfigSource {
        MapConfigSource(HashMap::new())
    }

    // -- Loading from env vars --

    #[test]
    fn config_loads_all_env_vars() {
        let src = source_from(&[
            ("QUORUM_BASE_URL", "https://llm.example.com"),
            ("QUORUM_API_KEY", "sk-test-key"),
            ("QUORUM_MODEL", "claude-opus"),
        ]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.base_url, "https://llm.example.com");
        assert_eq!(config.api_key, Some("sk-test-key".into()));
        assert_eq!(config.model, "claude-opus");
    }

    // -- Defaults --

    #[test]
    fn config_defaults_when_env_unset() {
        let config = Config::load(&empty_source()).unwrap();
        assert_eq!(config.base_url, Config::DEFAULT_BASE_URL);
        assert_eq!(config.model, Config::DEFAULT_MODEL);
        assert_eq!(config.api_key, None);
    }

    #[test]
    fn config_default_base_url_is_openai_compatible() {
        assert!(Config::DEFAULT_BASE_URL.starts_with("https://"));
    }

    // -- API key handling --

    #[test]
    fn config_api_key_none_when_unset() {
        let config = Config::load(&empty_source()).unwrap();
        assert_eq!(config.api_key, None);
    }

    // -- Whitespace trimming --

    #[test]
    fn config_trims_whitespace_from_values() {
        let src = source_from(&[
            ("QUORUM_API_KEY", "  sk-test  \n"),
            ("QUORUM_MODEL", "  gpt-5.4\t"),
        ]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.api_key, Some("sk-test".into()));
        assert_eq!(config.model, "gpt-5.4");
    }

    // -- Trailing slash normalization --

    #[test]
    fn config_normalizes_trailing_slash_on_base_url() {
        let src = source_from(&[("QUORUM_BASE_URL", "https://example.com/")]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.base_url, "https://example.com");
    }

    #[test]
    fn config_no_trailing_slash_unchanged() {
        let src = source_from(&[("QUORUM_BASE_URL", "https://example.com")]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.base_url, "https://example.com");
    }

    // -- Empty string treated as unset --

    #[test]
    fn config_empty_base_url_uses_default() {
        let src = source_from(&[("QUORUM_BASE_URL", "")]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.base_url, Config::DEFAULT_BASE_URL);
    }

    #[test]
    fn config_empty_api_key_treated_as_none() {
        let src = source_from(&[("QUORUM_API_KEY", "")]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.api_key, None);
    }

    #[test]
    fn config_whitespace_only_api_key_treated_as_none() {
        let src = source_from(&[("QUORUM_API_KEY", "   ")]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.api_key, None);
    }

    // -- URL validation --

    #[test]
    fn config_rejects_invalid_url() {
        let src = source_from(&[("QUORUM_BASE_URL", "not a url")]);
        assert!(Config::load(&src).is_err());
    }

    #[test]
    fn config_rejects_http_url() {
        let src = source_from(&[("QUORUM_BASE_URL", "http://insecure.example.com")]);
        assert!(Config::load(&src).is_err());
    }

    #[test]
    fn config_accepts_https_url() {
        let src = source_from(&[("QUORUM_BASE_URL", "https://secure.example.com")]);
        assert!(Config::load(&src).is_ok());
    }

    #[test]
    fn config_accepts_localhost_http_for_development() {
        let src = source_from(&[("QUORUM_BASE_URL", "http://localhost:8080")]);
        assert!(Config::load(&src).is_ok());
    }

    // -- Reasoning effort --

    #[test]
    fn config_rejects_unknown_reasoning_effort_naming_the_variable() {
        let src = source_from(&[("QUORUM_REASONING_EFFORT", "turbo")]);
        let err = Config::load(&src).err().expect("'turbo' must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("QUORUM_REASONING_EFFORT"), "{msg}");
        assert!(msg.contains("'turbo'"), "{msg}");
        assert!(msg.contains("max, ultra"), "{msg}");
    }

    #[test]
    fn config_accepts_every_reasoning_effort() {
        for effort in REASONING_EFFORTS {
            let src = source_from(&[("QUORUM_REASONING_EFFORT", effort)]);
            let config = Config::load(&src).unwrap();
            assert_eq!(config.reasoning_effort.as_deref(), Some(*effort));
        }
    }

    #[test]
    fn config_empty_reasoning_effort_is_unset() {
        let src = source_from(&[("QUORUM_REASONING_EFFORT", "")]);
        let config = Config::load(&src).unwrap();
        assert_eq!(config.reasoning_effort, None);
    }

    #[test]
    fn reasoning_effort_resolves_flag_then_env_then_default() {
        let env = Config::load(&source_from(&[("QUORUM_REASONING_EFFORT", "high")])).unwrap();
        assert_eq!(
            env.resolve_reasoning_effort(Some("max")).as_deref(),
            Some("max")
        );
        assert_eq!(env.resolve_reasoning_effort(None).as_deref(), Some("high"));
        let unset = Config::load(&empty_source()).unwrap();
        assert_eq!(unset.resolve_reasoning_effort(None), None);
    }

    #[test]
    fn only_the_measured_model_defaults_to_no_reasoning() {
        for model in ["gpt-6.1-terra", "openai/gpt-6.1-terra"] {
            assert_eq!(default_reasoning_effort(model), "none", "{model}");
        }
        for model in [
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gpt-6.1-terra-x",
            "claude",
            "",
        ] {
            assert_eq!(default_reasoning_effort(model), "low", "{model}");
        }
    }

    #[test]
    fn config_bypass_proxy_cache_reads_on_and_off_values() {
        for v in ["1", "true", "yes", "on", "TRUE", "On"] {
            let c = Config::load(&source_from(&[("QUORUM_BYPASS_PROXY_CACHE", v)])).unwrap();
            assert!(c.bypass_proxy_cache, "{v}");
        }
        for v in ["0", "false", "no", "off", "OFF", ""] {
            let c = Config::load(&source_from(&[("QUORUM_BYPASS_PROXY_CACHE", v)])).unwrap();
            assert!(!c.bypass_proxy_cache, "{v:?}");
        }
        assert!(!Config::load(&empty_source()).unwrap().bypass_proxy_cache);
    }

    #[test]
    fn config_rejects_unknown_bypass_proxy_cache_naming_the_variable() {
        let src = source_from(&[("QUORUM_BYPASS_PROXY_CACHE", "please")]);
        let msg = Config::load(&src).err().expect("rejected").to_string();
        assert!(msg.contains("QUORUM_BYPASS_PROXY_CACHE"), "{msg}");
        assert!(msg.contains("'please'"), "{msg}");
    }

    #[test]
    fn bypass_proxy_cache_resolves_flag_or_env() {
        let unset = Config::load(&empty_source()).unwrap();
        assert!(!unset.resolve_bypass_proxy_cache(false));
        assert!(unset.resolve_bypass_proxy_cache(true));
        let env = Config::load(&source_from(&[("QUORUM_BYPASS_PROXY_CACHE", "1")])).unwrap();
        assert!(env.resolve_bypass_proxy_cache(false));
    }

    #[test]
    fn config_accepts_127_http_for_development() {
        let src = source_from(&[("QUORUM_BASE_URL", "http://127.0.0.1:4000")]);
        assert!(Config::load(&src).is_ok());
    }
}
