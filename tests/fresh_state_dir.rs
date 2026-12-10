//! Codex on #779: a fresh install has no state dir. #758 made store and
//! review-log failures loud, so "nothing there yet" must not be one of them:
//! the first `review`, `feedback` and `stats` run cleanly and say nothing
//! alarming.

mod support;

use std::process::Output;
use tempfile::TempDir;

fn run(args: &[&str]) -> (Output, TempDir) {
    let home = TempDir::new().unwrap();
    let fresh = home.path().join("not-created-yet");
    let out = support::quorum_with_separate_quorum_home(home.path(), &fresh)
        .args(args)
        .output()
        .unwrap();
    (out, home)
}

fn assert_clean(out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{stderr}");
    assert!(
        !stderr.contains("Warning:") && !stderr.contains("Error:") && !stderr.contains("error:"),
        "a fresh install must not warn or error; stderr:\n{stderr}"
    );
}

#[test]
fn first_review_on_a_fresh_state_dir_is_clean() {
    let (out, _home) = run(&["review", "--json", "tests/fixtures/rust/clean.rs"]);
    assert_clean(&out);
}

#[test]
fn first_feedback_on_a_fresh_state_dir_is_recorded() {
    let (out, home) = run(&[
        "feedback",
        "--file",
        "src/a.rs",
        "--finding",
        "Something",
        "--verdict",
        "tp",
        "--reason",
        "fixed",
        "--category",
        "security",
    ]);
    assert_clean(&out);
    assert!(home.path().join("not-created-yet/feedback.jsonl").exists());
}

#[test]
fn first_stats_on_a_fresh_state_dir_is_clean() {
    let (out, _home) = run(&["stats"]);
    assert_clean(&out);
}
