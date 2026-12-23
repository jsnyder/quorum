//! `QUORUM_SERVICE_TIER` (#939): every model request asks the provider for
//! that service tier. Unset or empty, no request changes.
//!
//! `served_at_default_tier` is `rust_unwrap_finding` with the tier added that
//! OpenAI and LiteLLM name in an answer; `service_tier_rejected` is
//! hand-written, a provider refusing the field.
mod support;

use std::path::Path;

const SETTING: &str = "QUORUM_SERVICE_TIER";
const FLEX: &[(&str, &str)] = &[(SETTING, "flex")];
const NOTE: &str = "the provider served a request at tier 'default'";
const REVIEWED: &str = "rust_unwrap_finding";

struct Run {
    code: Option<i32>,
    stderr: String,
    sent: Vec<serde_json::Value>,
}

fn write_subjects(dir: &Path) {
    for file in ["a.rs", "b.rs"] {
        let text = "fn parse(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";
        std::fs::write(dir.join(file), text).unwrap();
    }
}

fn review(status: u16, cassette: &str, env: &[(&str, &str)], args: &[&str]) -> Run {
    let dir = tempfile::tempdir().unwrap();
    write_subjects(dir.path());
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette_status(home.path(), status, cassette, |mut cmd| {
        cmd.current_dir(dir.path())
            .envs(env.iter().copied())
            .args(["review", "--json", "--skip-context7", "--parallel", "1"])
            .args(args)
            .args(["a.rs", "b.rs"])
            .output()
            .unwrap()
    });
    Run {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        sent,
    }
}

/// In every mode, asking for a tier adds that one field to each request and
/// changes nothing else; unset and empty send the same bytes.
#[test]
fn a_tier_adds_one_field_to_every_request_and_unset_adds_none() {
    let staged = &[("QUORUM_STAGED", "1")][..];
    for (cassette, mode, args) in [
        (REVIEWED, &[][..], &[][..]),
        // Served by the responses API.
        (REVIEWED, &[], &["--model", "gpt-5-codex"]),
        ("staged_deep", &[], &["--deep"]),
        ("staged_deep", staged, &["--deep"]),
        ("staged_deep", staged, &[]),
    ] {
        let send = |tier: &[(&str, &str)]| review(200, cassette, &[mode, tier].concat(), args);
        let unset = send(&[]);
        assert!(!unset.sent.is_empty(), "{args:?}: {}", unset.stderr);
        assert!(unset.sent.iter().all(|r| r.get("service_tier").is_none()));
        assert_eq!(unset.sent, send(&[(SETTING, "")]).sent, "{args:?}");
        for tier in ["flex", "default"] {
            let mut run = send(&[(SETTING, tier)]);
            for req in &mut run.sent {
                let asked = req.as_object_mut().unwrap().remove("service_tier");
                assert_eq!(asked, Some(tier.into()), "{mode:?} {args:?}");
            }
            assert_eq!(unset.sent, run.sent, "{mode:?} {args:?}");
        }
    }
}

/// The daemon and the MCP server read it at start, as the other settings of
/// their client.
#[test]
fn the_daemon_and_the_mcp_server_ask_for_it_too() {
    let home = tempfile::tempdir().unwrap();
    let ((_, stderr), mcp) =
        support::mcp::review_on_cassette(home.path(), REVIEWED, FLEX, "fn a() {}\n");
    let dir = tempfile::tempdir().unwrap();
    write_subjects(dir.path());
    let (_, daemon) = support::daemon::review_on_cassette_with_daemon_env(
        dir.path(),
        REVIEWED,
        FLEX,
        &[dir.path().join("a.rs").as_os_str()],
    );
    for sent in [mcp, daemon] {
        assert!(!sent.is_empty(), "{stderr}");
        assert!(sent.iter().all(|r| r["service_tier"] == "flex"), "{sent:?}");
    }
}

#[test]
fn an_unknown_tier_is_exit_3_before_any_request() {
    for (value, args) in [
        ("flx", &[][..]),
        ("Flex", &["--deep"]),
        ("auto", &["--mode", "plan"]),
    ] {
        let run = review(200, REVIEWED, &[(SETTING, value)], args);
        assert_eq!(run.code, Some(3), "{value}: {}", run.stderr);
        let says = format!("{SETTING} must be one of: default, flex (got '{value}')");
        assert!(run.stderr.contains(&says), "{}", run.stderr);
        assert!(run.sent.is_empty(), "{value}: {:?}", run.sent);
    }
}

/// The answer names the tier it was served at. When that is not the one
/// asked for, the run says so once, however many requests it was.
#[test]
fn a_request_served_at_another_tier_is_said_once() {
    let run = review(200, "served_at_default_tier", FLEX, &[]);
    assert!(run.sent.len() > 1, "{}", run.stderr);
    assert_eq!(run.stderr.matches(NOTE).count(), 1, "{}", run.stderr);
    // The tier asked for, none asked for, and an answer that names none.
    for (cassette, env) in [
        ("served_at_default_tier", &[(SETTING, "default")][..]),
        ("served_at_default_tier", &[]),
        (REVIEWED, FLEX),
    ] {
        let run = review(200, cassette, env, &[]);
        assert!(!run.stderr.contains(SETTING), "{env:?}: {}", run.stderr);
    }
}

/// A provider that refuses the field fails the review with its own words;
/// no request is sent again without it.
#[test]
fn a_provider_that_refuses_the_tier_fails_the_review() {
    for args in [&[][..], &["--deep"]] {
        let refused = review(400, "service_tier_rejected", FLEX, args);
        assert_eq!(refused.code, Some(3), "{}", refused.stderr);
        let says = "Invalid service_tier argument";
        assert!(refused.stderr.contains(says), "{}", refused.stderr);
        assert!(refused.sent.iter().all(|r| r["service_tier"] == "flex"));
        let mut bodies: Vec<_> = refused.sent.iter().map(|r| r.to_string()).collect();
        bodies.sort();
        bodies.dedup();
        assert_eq!(bodies.len(), refused.sent.len(), "sent once each");
    }
}

/// `stats` prices tokens from a table of standard prices, cached input at
/// full price, and does not know the tier a review was sent at, so each form
/// of its cost says so.
#[test]
fn the_cost_stats_shows_is_labelled_as_standard_price() {
    let dir = tempfile::tempdir().unwrap();
    write_subjects(dir.path());
    let home = tempfile::tempdir().unwrap();
    support::with_cassette(home.path(), REVIEWED, |mut cmd| {
        cmd.envs(FLEX.iter().copied())
            .args(["review", "--skip-context7"])
            .arg(dir.path().join("a.rs"))
            .output()
            .unwrap()
    });
    let stats = |form: &str| {
        let out = support::quorum(home.path())
            .args(["stats", form])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let json: serde_json::Value = serde_json::from_str(&stats("--json")).unwrap();
    assert!(json["cost_7d"].as_f64().unwrap() > 0.0);
    assert_eq!(json["cost_7d_basis"], "standard-uncached");
    let compact = stats("--compact");
    assert!(
        compact.contains("cost:$0.00@standard-uncached"),
        "{compact}"
    );
}
