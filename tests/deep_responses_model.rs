//! #776: `--deep` runs a tool-calling loop over `/chat/completions`, and a
//! Responses-only model (the codex models) is not served there. It used to
//! send every turn of every file to the wrong endpoint and fail per call.
//! Now the run stops before any model call: exit 3, naming the model and the
//! way out, with nothing sent.
mod support;

use std::path::Path;

/// One of the models the single-turn path routes to `/responses`.
const RESPONSES_ONLY_MODEL: &str = "gpt-5.3-codex";

fn subject(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        "fn f(text: &str) -> i32 {\n    text.parse().unwrap()\n}\n",
    )
    .unwrap();
    path
}

fn assert_refused_up_front(out: &std::process::Output, sent: &[serde_json::Value]) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(RESPONSES_ONLY_MODEL),
        "the message must name the model:\n{stderr}"
    );
    assert!(
        stderr.contains("--deep"),
        "the message must name the flag that cannot use it:\n{stderr}"
    );
    assert!(
        stderr.contains("chat-completions model"),
        "the message must say the way out:\n{stderr}"
    );
    assert!(
        sent.is_empty(),
        "no request may be sent before the run is refused, got {}:\n{stderr}",
        sent.len()
    );
}

#[test]
fn deep_with_a_responses_only_model_exits_3_before_any_call() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path(), "subject.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args(["review", "--deep", "--model", RESPONSES_ONLY_MODEL])
            .arg(&file)
            .output()
            .unwrap()
    });
    assert_refused_up_front(&out, &sent);
}

/// The parallel deep path (`--parallel` over several files) is a second copy
/// of the loop; the check sits before both.
#[test]
fn parallel_deep_with_a_responses_only_model_exits_3_before_any_call() {
    let tmp = tempfile::tempdir().unwrap();
    let a = subject(tmp.path(), "a.rs");
    let b = subject(tmp.path(), "b.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args([
            "review",
            "--deep",
            "--parallel",
            "2",
            "--model",
            RESPONSES_ONLY_MODEL,
        ])
        .arg(&a)
        .arg(&b)
        .output()
        .unwrap()
    });
    assert_refused_up_front(&out, &sent);
}

/// The model `--deep` would use comes from `QUORUM_MODEL` when no `--model`
/// is given; the check reads the resolved model, not the flag.
#[test]
fn deep_with_a_responses_only_quorum_model_exits_3_before_any_call() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path(), "subject.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_MODEL", RESPONSES_ONLY_MODEL)
            .args(["review", "--deep"])
            .arg(&file)
            .output()
            .unwrap()
    });
    assert_refused_up_front(&out, &sent);
}
