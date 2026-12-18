//! Prototype: `QUORUM_DEEP_CANDIDATES=1` ends a `--deep` loop with a
//! candidates turn and a verify turn instead of one "produce findings" turn.
//! These pin the wiring through the binary; the turn logic itself is tested
//! against a fake in `src/agent.rs`.
//!
//! The cassette answers every request with the same findings envelope, so
//! with the switch on the loop's first turn ends it (a final answer), the
//! candidates turn gets that envelope back, and it is not a candidate list:
//! the file fails (exit 3) rather than falling back.
mod support;

const CANDIDATES_MARKER: &str = "list every suspected defect";

fn subject(dir: &std::path::Path) -> std::path::PathBuf {
    let p = dir.join("a.rs");
    std::fs::write(
        &p,
        "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    p
}

/// The text of every message of a recorded request, joined.
fn request_text(req: &serde_json::Value) -> String {
    req["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .filter_map(|m| m["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

#[test]
fn unset_the_deep_loop_sends_one_turn_and_no_candidates_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args(["review", "--json", "--skip-context7", "--deep"])
            .arg(&file)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert_eq!(sent.len(), 1, "one agent turn: {sent:?}");
    assert!(!request_text(&sent[0]).contains(CANDIDATES_MARKER));
    assert!(!stderr.contains("Deep candidates:"), "{stderr}");
}

#[test]
fn set_the_deep_loop_asks_for_candidates_and_an_unparseable_list_fails_the_file() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let file = subject(tmp.path());
        let home = tempfile::tempdir().unwrap();
        let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
            cmd.env("QUORUM_DEEP_CANDIDATES", "1")
                .args(["review", "--json", "--skip-context7", "--deep"])
                .args(["--parallel", parallel])
                .arg(&file)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(3),
            "--parallel {parallel}: a candidates answer that is not a list fails: {stderr}"
        );
        assert_eq!(
            sent.len(),
            2,
            "--parallel {parallel}: loop turn, then the candidates turn"
        );
        assert!(
            request_text(&sent[1]).contains(CANDIDATES_MARKER),
            "--parallel {parallel}: second request is the candidates turn"
        );
        assert!(
            stderr.contains("Deep candidates: ")
                && stderr.contains("failed at the candidates turn"),
            "--parallel {parallel}: {stderr}"
        );
    }
}

#[test]
fn a_value_other_than_0_or_1_is_exit_3_before_any_call() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_DEEP_CANDIDATES", "yes")
            .args(["review", "--json", "--skip-context7", "--deep"])
            .arg(&file)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_DEEP_CANDIDATES"), "{stderr}");
    assert!(sent.is_empty(), "no model call: {sent:?}");
}
