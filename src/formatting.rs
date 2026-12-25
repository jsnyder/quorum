/// Numeric formatting: human-readable k/M suffixes per DESIGN.md section 11.
use std::time::Duration;

pub fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms >= 4_000 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        format!("{}ms", ms)
    }
}

pub fn format_cost(dollars: f64) -> String {
    format!("${:.2}", dollars)
}

pub fn format_pct(ratio: f64) -> String {
    format!("{}%", (ratio * 100.0).round() as u32)
}

/// Estimated cost in USD of what one model used at one service tier. `None`
/// when the model or the tier has no known price: a guess would be summed
/// into a total that looks exact (#961).
pub fn estimate_cost(u: &crate::llm_client::ModelUsage) -> Option<f64> {
    let (input, cached, output) = model_pricing(&u.model)?;
    let tier = match u.tier.as_deref() {
        None | Some("default" | "standard" | "auto") => 1.0,
        Some("flex") => 0.5,
        Some(_) => return None,
    };
    let fresh = u.tokens_in.saturating_sub(u.tokens_cache_read);
    // Claude charges 1.25x input for a cache write (5 minutes, the lifetime
    // quorum asks for).
    let name = u.model.rsplit('/').next().unwrap_or_default();
    let surcharge = if name.starts_with("claude-") {
        u.tokens_cache_write.min(fresh) as f64 * input * 0.25
    } else {
        0.0
    };
    Some(
        (fresh as f64 * input
            + surcharge
            + u.tokens_cache_read as f64 * cached
            + u.tokens_out as f64 * output)
            * tier
            / 1_000_000.0,
    )
}

/// (input, cached input, output) in USD per 1M tokens, for exactly the models
/// listed. A prefix match would price `o3-mini` as `o3`.
// ponytail: hand-maintained, so it drifts and a new model is unpriced until
// added. Gemini Pro's dearer rate above 200k input tokens is not applied.
// Upgrade path: read <base_url>/model/info once and cache it.
fn model_pricing(model: &str) -> Option<(f64, f64, f64)> {
    // Proxies expose `openai/gpt-6.1-terra` and `openrouter/anthropic/
    // claude-opus-4.7`; Anthropic itself spells that one `claude-opus-4-7`.
    let model = model.rsplit('/').next().unwrap_or(model);
    let model = if model.starts_with("claude-") {
        model.replace('.', "-")
    } else {
        model.to_owned()
    };
    // Verified 2026-12-23 against the LiteLLM proxy's /model/info.
    let price = match without_date(&model) {
        "gpt-6.2-astra" => (8.0, 0.4, 40.0),
        "gpt-6.1-terra" => (1.0, 0.05, 5.0),
        "gpt-6.1-sol" | "gpt-6.2-sol" => (2.0, 0.1, 10.0),
        "gpt-5.6" | "gpt-5.6-terra" => (5.0, 0.5, 30.0),
        "gpt-5.5" => (3.0, 0.5, 15.0),
        "gpt-5.4" => (2.5, 0.25, 15.0),
        "gpt-5.4-mini" => (0.75, 0.075, 4.5),
        "gpt-5.4-nano" => (0.20, 0.02, 1.25),
        "gpt-5.2" | "gpt-5.3-codex" => (1.75, 0.175, 14.0),
        "gpt-5" | "gpt-5.1" | "gpt-5-codex" | "gpt-5.1-codex" => (1.25, 0.125, 10.0),
        "gpt-5-mini" | "gpt-5.1-codex-mini" => (0.25, 0.025, 2.0),
        "gpt-5-nano" => (0.05, 0.005, 0.40),
        "gpt-4o" => (2.5, 1.25, 10.0),
        "gpt-4o-mini" => (0.15, 0.075, 0.60),
        "gpt-4.1" | "o3" => (2.0, 0.5, 8.0),
        "gpt-4.1-mini" => (0.40, 0.10, 1.60),
        "o4-mini" => (1.1, 0.275, 4.4),
        "claude-fable-5" => (10.0, 1.0, 50.0),
        "claude-fable-5-1" => (10.0, 0.25, 50.0),
        "claude-fable-5-2" => (8.0, 0.2, 40.0),
        "claude-opus-4-6" | "claude-opus-4-7" | "claude-opus-4-8" | "claude-opus-5" => {
            (5.0, 0.5, 25.0)
        }
        "claude-opus-5-5" | "claude-opus-5-6" => (4.0, 0.2, 20.0),
        "claude-sonnet-4-6" => (3.0, 0.3, 15.0),
        "claude-sonnet-5" => (2.0, 0.2, 10.0),
        "claude-sonnet-5-5" | "claude-sonnet-5-6" => (2.0, 0.1, 10.0),
        "claude-haiku-4-5" => (1.0, 0.1, 5.0),
        "gemini-3.1-pro-preview" | "gemini-3-pro-preview" => (2.0, 0.2, 12.0),
        "gemini-3-flash-preview" => (0.50, 0.05, 3.0),
        "gemini-3.1-flash-lite" => (0.25, 0.025, 1.50),
        "gemini-3.5-flash-lite" => (0.30, 0.03, 2.50),
        "gemini-2.5-pro" => (1.25, 0.125, 10.0),
        "gemini-2.5-flash" => (0.30, 0.03, 2.50),
        _ => return None,
    };
    Some(price)
}

/// `claude-haiku-4-5-20251001` is the full name of `claude-haiku-4-5`. OpenAI's
/// dated snapshots are left alone: gpt-4o-2024-05-13 costs twice gpt-4o.
fn without_date(model: &str) -> &str {
    match model.rsplit_once('-') {
        Some((name, date))
            if model.starts_with("claude-")
                && date.len() == 8
                && date.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name
        }
        _ => model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Provider-prefixed slugs must price identically to their bare form.
    /// Proxies expose `openai/gpt-5.6-terra`, `google/gemini-2.5-pro` and the
    /// like; matching on `starts_with("gpt-5.6")` missed every one of them and
    /// silently applied the conservative fallback.
    #[test]
    fn pricing_ignores_provider_prefix() {
        for (prefixed, bare) in [
            ("openai/gpt-5.6-terra", "gpt-5.6"),
            ("openai/gpt-5.6", "gpt-5.6"),
            ("openai/gpt-6.1-terra", "gpt-6.1-terra"),
            ("google/gemini-2.5-pro", "gemini-2.5-pro"),
            ("openrouter/anthropic/claude-opus-4.7", "claude-opus-4.7"),
        ] {
            assert_eq!(
                super::model_pricing(prefixed),
                super::model_pricing(bare),
                "{prefixed} must price as {bare}"
            );
        }
        // A variant the table does not list has no price, not its family's.
        for unlisted in [
            "openai/who-knows",
            "o3-mini",
            "gpt-4.1-nano",
            "claude-opus-9",
            "gpt-4o-2024-05-13",
        ] {
            assert_eq!(super::model_pricing(unlisted), None, "{unlisted}");
        }
        let haiku = super::model_pricing("claude-haiku-4-5");
        assert!(haiku.is_some());
        assert_eq!(super::model_pricing("claude-haiku-4-5-20251001"), haiku);
    }

    /// Each variant has its own price, not its family's.
    #[test]
    fn pricing_prefers_specific_variants() {
        let cases = [
            ("gpt-6.1-terra", (1.0, 5.0)),
            ("gpt-6.1-sol", (2.0, 10.0)),
            ("gpt-5.6", (5.0, 30.0)),
            ("gpt-5.5", (3.0, 15.0)),
            ("gpt-5.4", (2.5, 15.0)),
            ("gpt-5.4-mini", (0.75, 4.5)),
            ("gpt-5.4-nano", (0.20, 1.25)),
            ("gpt-5-nano", (0.05, 0.40)),
            ("claude-fable-5", (10.0, 50.0)),
            ("claude-fable-5-2", (8.0, 40.0)),
            ("claude-opus-5-5", (4.0, 20.0)),
            ("claude-opus-5-6", (4.0, 20.0)),
            ("claude-sonnet-5-6", (2.0, 10.0)),
            ("claude-opus-5", (5.0, 25.0)),
            ("claude-sonnet-5", (2.0, 10.0)),
            ("claude-sonnet-4-6", (3.0, 15.0)),
            ("gemini-3-pro-preview", (2.0, 12.0)),
            ("gemini-3-flash-preview", (0.50, 3.0)),
            ("gemini-2.5-pro", (1.25, 10.0)),
        ];
        for (model, expected) in cases {
            let got = super::model_pricing(model).map(|(input, _, output)| (input, output));
            assert_eq!(got, Some(expected), "pricing for {model}");
        }
    }

    /// A new default model missing from the table would drop out of the cost.
    #[test]
    fn default_model_is_priced() {
        assert!(super::model_pricing(crate::config::Config::DEFAULT_MODEL).is_some());
    }

    #[test]
    fn format_count_cases() {
        let cases = [
            (0, "0"),
            (1, "1"),
            (999, "999"),
            (1_000, "1.0k"),
            (1_050, "1.1k"),
            (1_500, "1.5k"),
            (10_000, "10.0k"),
            (63_100, "63.1k"),
            (999_999, "1000.0k"),
            (1_000_000, "1.0M"),
            (1_500_000, "1.5M"),
            (42_000_000, "42.0M"),
        ];
        for (input, expected) in cases {
            assert_eq!(format_count(input), expected, "format_count({input})");
        }
    }

    #[test]
    fn format_duration_cases() {
        let cases = [
            (Duration::from_millis(0), "0ms"),
            (Duration::from_millis(50), "50ms"),
            (Duration::from_millis(1318), "1318ms"),
            (Duration::from_secs(4), "4.0s"),
            (Duration::from_millis(4200), "4.2s"),
            (Duration::from_secs(62), "62.0s"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                format_duration(input),
                expected,
                "format_duration({input:?})"
            );
        }
    }

    #[test]
    fn format_cost_cases() {
        assert_eq!(format_cost(0.0), "$0.00");
        assert_eq!(format_cost(0.005), "$0.01");
        assert_eq!(format_cost(2.14), "$2.14");
        assert_eq!(format_cost(15.7), "$15.70");
    }

    #[test]
    fn format_pct_cases() {
        assert_eq!(format_pct(0.0), "0%");
        assert_eq!(format_pct(0.5), "50%");
        assert_eq!(format_pct(0.888), "89%");
        assert_eq!(format_pct(1.0), "100%");
    }

    fn used(model: &str, tier: Option<&str>) -> crate::llm_client::ModelUsage {
        crate::llm_client::ModelUsage {
            model: model.into(),
            tier: tier.map(str::to_owned),
            calls: 1,
            tokens_in: 1_000_000,
            tokens_out: 500_000,
            tokens_cache_read: 400_000,
            ..Default::default()
        }
    }

    /// gpt-6.1-terra: 0.6M fresh at $1, 0.4M cached at $0.05, 0.5M out at $5.
    #[test]
    fn estimate_cost_prices_cached_input_and_the_served_tier() {
        let cases = [
            (None, Some(3.12)),
            (Some("default"), Some(3.12)),
            (Some("flex"), Some(1.56)),
            (Some("priority"), None),
        ];
        for (tier, want) in cases {
            let got = estimate_cost(&used("gpt-6.1-terra", tier));
            assert_eq!(
                got.map(|c| (c * 1e6).round()),
                want.map(|c: f64| (c * 1e6).round()),
                "{tier:?}"
            );
        }
    }

    /// claude-sonnet-5-6: 0.6M fresh at $2, of which 0.2M written to the
    /// cache at a quarter more, 0.4M cached at $0.1, 0.5M out at $10.
    #[test]
    fn a_claude_cache_write_costs_a_quarter_more() {
        let written = |model: &str| {
            let u = crate::llm_client::ModelUsage {
                tokens_cache_write: 200_000,
                ..used(model, None)
            };
            (estimate_cost(&u).unwrap() * 1e6).round()
        };
        assert_eq!(written("anthropic/claude-sonnet-5.6"), 6_340_000.0);
        assert_eq!(written("gpt-6.1-terra"), 3_120_000.0);
        assert_eq!(written("claude-proxy/gpt-6.1-terra"), 3_120_000.0);
    }

    #[test]
    fn estimate_cost_does_not_guess_an_unknown_model() {
        assert_eq!(estimate_cost(&used("unknown-model-xyz", None)), None);
    }
}
