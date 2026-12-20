//! `stats --json` reports how many input tokens the provider served from its
//! prompt cache, next to `tokens_in_7d`. The count was already recorded for
//! every review (`reviews.tokens_cache_read`), in `--deep` since #870, but
//! the Activity block reads the `telemetry` table, which has no such column,
//! so the CI `quorum-cost` line could not show the cached share.
//!
//! The cassettes are recorded responses whose `usage` carries
//! `prompt_tokens_details.cached_tokens = 300` of 412 prompt tokens; every
//! model call of a run replays that body.
mod support;

use rusqlite::Connection;

const PROMPT: u64 = 412;
const CACHED: u64 = 300;

/// Review one file off `cassette`, then return the `stats --json` report of
/// the same state dir, the `tokens_cache_read` the review logged, and how
/// many requests the binary sent (each was answered with the cassette's
/// usage, so the totals are that many times its numbers).
fn review_then_stats(cassette: &str, extra: &[&str]) -> (serde_json::Value, u64, u64) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.rs");
    std::fs::write(
        &file,
        "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().expect(\"a numeric argument\")\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), cassette, |mut cmd| {
        cmd.args(["review", "--json", "--skip-context7"])
            .args(extra)
            .arg(&file)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "{cassette}: review failed: {stderr}"
    );

    let logged: i64 = Connection::open(home.path().join(".quorum/quorum.db"))
        .unwrap()
        .query_row("SELECT tokens_cache_read FROM reviews", [], |r| r.get(0))
        .unwrap();

    let out = support::quorum(home.path())
        .args(["stats", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stats --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = serde_json::from_slice(&out.stdout).expect("stats --json emits JSON");
    (report, logged as u64, sent.len() as u64)
}

#[test]
fn stats_json_reports_cached_input_tokens_of_a_deep_review() {
    let (report, logged, calls) = review_then_stats("deep_unwrap_candidates", &["--deep"]);
    // Three turns for the file: the loop, candidates, verify.
    assert_eq!(calls, 3, "requests sent");
    assert_eq!(logged, 3 * CACHED, "what the review logged");
    assert_eq!(report["tokens_in_7d"], 3 * PROMPT, "{report}");
    assert_eq!(report["tokens_cache_read_7d"], 3 * CACHED, "{report}");
}

#[test]
fn stats_json_reports_cached_input_tokens_of_a_standard_review() {
    let (report, logged, calls) = review_then_stats("rust_unwrap_finding", &[]);
    // One call per axis that ran on the file; each replays the cassette.
    assert!(calls >= 1, "the review made no model call: {report}");
    assert_eq!(report["tokens_in_7d"], calls * PROMPT, "{report}");
    assert_eq!(logged, calls * CACHED, "what the review logged");
    assert_eq!(report["tokens_cache_read_7d"], calls * CACHED, "{report}");
}

/// A state dir with no reviews reports zero, not a missing key: the CI line
/// reads the key on every run, including runs where no model was called.
#[test]
fn stats_json_reports_zero_cached_tokens_with_no_reviews() {
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["stats", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(report["tokens_cache_read_7d"], 0, "{report}");
}
