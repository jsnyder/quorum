//! #961: a review's record says how it ran and how it ended: strategy,
//! reasoning effort, failed files, suppressed findings, what `--deep`'s
//! verify turns ruled, and the exit code.
mod support;

use serde_json::{Value, json};
use std::path::Path;

const SOURCE: &str = "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";

/// Runs one review off `cassette` in `project`; its record's outcome, after
/// checking that the recorded exit code is the one the process ended with.
fn outcome(cassette: Option<(u16, &str)>, project: &Path, args: &[&str]) -> Value {
    let home = tempfile::tempdir().unwrap();
    let run = |mut cmd: assert_cmd::Command| {
        cmd.current_dir(project)
            .args(["review", "--json", "--skip-context7"])
            .args(args)
            .output()
            .unwrap()
    };
    let out = match cassette {
        Some((status, c)) => support::with_cassette_status(home.path(), status, c, run).0,
        None => run(support::quorum(home.path())),
    };
    let stored: String = rusqlite::Connection::open(home.path().join(".quorum/quorum.db"))
        .unwrap()
        .query_row("SELECT outcome FROM reviews", [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["exit_code"], json!(out.status.code()), "{stored}");
    stored
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for f in ["a.rs", "b.rs"] {
        std::fs::write(dir.path().join(f), SOURCE).unwrap();
    }
    dir
}

/// `deep_unanswered_candidates` rules on one candidate of three per file.
/// The parallel path runs its own copy of the loop, so both are checked.
#[test]
fn a_deep_run_records_its_verdicts_and_its_failed_file() {
    let dir = project();
    for parallel in ["1", "4"] {
        let got = outcome(
            Some((200, "deep_unanswered_candidates")),
            dir.path(),
            &[
                "--deep",
                "--parallel",
                parallel,
                "a.rs",
                "b.rs",
                "missing.rs",
            ],
        );
        assert_eq!(
            got,
            json!({
                "strategy": "deep",
                "reasoning_effort": "none",
                "files_failed": 1,
                "suppressed": 0,
                "deep": {"confirmed": 2, "unconfirmed": 0, "unanswered": 4},
                "exit_code": 3,
            }),
            "--parallel {parallel}"
        );
    }
}

#[test]
fn an_axes_run_records_the_effort_asked_for_and_what_was_suppressed() {
    let dir = project();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::create_dir_all(dir.path().join(".quorum")).unwrap();
    std::fs::write(
        dir.path().join(".quorum/suppress.toml"),
        "[[suppress]]\npattern = \"fallible parse\"\nreason = \"fixture\"\n",
    )
    .unwrap();
    let got = outcome(
        Some((200, "rust_unwrap_finding")),
        dir.path(),
        &[
            "--axes",
            "correctness",
            "--reasoning-effort",
            "high",
            "a.rs",
        ],
    );
    assert_eq!(got["strategy"], "axes");
    assert_eq!(got["reasoning_effort"], "high");
    assert_eq!(got["files_failed"], 0);
    assert_eq!(got["suppressed"], 1, "{got}");
    assert_eq!(got["deep"], Value::Null);
}

#[test]
fn a_run_without_a_model_is_local_and_has_no_effort() {
    let dir = project();
    let got = outcome(None, dir.path(), &["a.rs"]);
    assert_eq!(got["strategy"], "local");
    assert_eq!(got["reasoning_effort"], Value::Null);
}

/// Two models failing on one file are one failed file.
#[test]
fn a_file_two_models_failed_on_counts_once() {
    let dir = project();
    let got = outcome(
        Some((400, "litellm_budget_exceeded")),
        dir.path(),
        &[
            "--ensemble",
            "--model",
            "gpt-6.1-terra,claude-sonnet-5-6",
            "a.rs",
        ],
    );
    assert_eq!(got["strategy"], "ensemble");
    assert_eq!(got["files_failed"], 1, "{got}");
}
