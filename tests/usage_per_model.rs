//! #961: a run's tokens are recorded per model and served tier, the judge's
//! calls included, and `stats` prices each model at its own rates. They used
//! to be booked to the first configured model, without the judge's.
//!
//! Every model call of a run replays the cassette, so each answered request
//! reports the same usage: 300 of 412 prompt tokens cached.
mod support;

use rusqlite::Connection;
use serde_json::Value;

const PROMPT: u64 = 412;
const CACHED: u64 = 300;

const RULE: &str = "id: qh-probe\nlanguage: Rust\nseverity: warning\nmessage: \"qh-probe fired\"\n\
                    rule:\n  pattern: fn changed($$$A) -> i32 { $$$B }\n\
                    metadata:\n  precision: speculative\n  judge: optional\n";

struct Run {
    sent: Vec<Value>,
    usage: Vec<Value>,
    tokens_in: u64,
    stats: Value,
}

fn stats_json(home: &std::path::Path) -> Value {
    let out = support::quorum(home)
        .args(["stats", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    serde_json::from_slice(&out.stdout).expect("stats --json emits JSON")
}

fn review(cassette: &str, extra: &[&str]) -> Run {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.rs");
    std::fs::write(
        &file,
        "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    // The judge judges ast-grep rule hits alone, so give it one.
    let rules = home.path().join(".quorum/rules/rust");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("qh-probe.yml"), RULE).unwrap();
    let (_, sent) = support::with_cassette(home.path(), cassette, |mut cmd| {
        cmd.args(["review", "--json", "--skip-context7"])
            .args(extra)
            .arg(&file)
            .output()
            .unwrap()
    });
    let (usage, tokens_in): (String, i64) = Connection::open(home.path().join(".quorum/quorum.db"))
        .unwrap()
        .query_row("SELECT usage, tokens_in FROM reviews", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    Run {
        sent,
        usage: serde_json::from_str(&usage).unwrap(),
        tokens_in: tokens_in as u64,
        stats: stats_json(home.path()),
    }
}

fn row<'a>(run: &'a Run, model: &str) -> &'a Value {
    run.usage
        .iter()
        .find(|u| u["model"] == model)
        .unwrap_or_else(|| panic!("no usage row for {model}: {:?}", run.usage))
}

fn sent_to(run: &Run, model: &str) -> u64 {
    run.sent.iter().filter(|r| r["model"] == model).count() as u64
}

#[test]
fn an_ensemble_books_each_model_its_own_tokens() {
    let (a, b) = ("gpt-6.1-terra", "claude-sonnet-5-6");
    let run = review(
        "rust_unwrap_finding",
        &["--ensemble", "--model", "gpt-6.1-terra,claude-sonnet-5-6"],
    );
    let mut cost = 0.0;
    for (model, input, cached, output) in [(a, 1.0, 0.05, 5.0), (b, 2.0, 0.1, 10.0)] {
        let calls = sent_to(&run, model);
        assert!(calls > 0, "{model} was not called");
        let u = row(&run, model);
        assert_eq!(u["calls"], calls, "{u}");
        assert_eq!(u["tokens_in"], calls * PROMPT, "{u}");
        assert_eq!(u["tokens_cache_read"], calls * CACHED, "{u}");
        let out = u["tokens_out"].as_u64().unwrap() as f64;
        cost += (calls as f64 * ((PROMPT - CACHED) as f64 * input + CACHED as f64 * cached)
            + out * output)
            / 1e6;
    }
    let shown = run.stats["cost_7d"].as_f64().unwrap();
    assert!((shown - cost).abs() < 1e-9, "stats {shown}, want {cost}");
}

#[test]
fn the_judge_is_counted_under_its_own_model() {
    if !support::require_ast_grep("the judge has no rule hit to judge") {
        return;
    }
    let run = review(
        "judge_tp_dual_shape",
        &["--judge", "--judge-model", "gpt-6.1-sol"],
    );
    let calls = sent_to(&run, "gpt-6.1-sol");
    assert!(calls > 0, "the judge was not called");
    assert_eq!(row(&run, "gpt-6.1-sol")["calls"], calls);
    let total: u64 = run
        .usage
        .iter()
        .map(|u| u["tokens_in"].as_u64().unwrap())
        .sum();
    assert_eq!(run.tokens_in, total, "the run's total includes the judge");
}

#[test]
fn a_model_without_a_price_is_named_not_guessed() {
    let run = review("rust_unwrap_finding", &["--model", "made-up-model"]);
    assert_eq!(run.stats["cost_7d"], 0.0);
    assert_eq!(
        run.stats["cost_7d_unpriced_models"],
        serde_json::json!(["made-up-model"])
    );
}
