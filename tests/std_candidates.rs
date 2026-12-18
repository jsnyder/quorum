//! Prototype: `QUORUM_STD_CANDIDATES=1` asks every axis call of a standard
//! review to enumerate candidates (and every further instance of the same
//! slip) before deciding findings. Same call, same output schema. These pin
//! the wiring through the binary; the prompt itself is pinned against a
//! golden from `main` in `src/skill_executor.rs`.
mod support;

/// A phrase from `skill_executor::CANDIDATES_INSTRUCTION`.
const MARKER: &str =
    "search all of <code_to_review> for other instances of the same pattern or slip";

fn subject(dir: &std::path::Path) -> std::path::PathBuf {
    subject_named(dir, "a.rs")
}

fn subject_named(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let p = dir.join(name);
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

/// One standard review of `files` with `QUORUM_STD_CANDIDATES` set to
/// `value` (unset when `None`): exit code, stderr and every request sent.
fn review(
    files: &[std::path::PathBuf],
    value: Option<&str>,
    parallel: &str,
) -> (Option<i32>, String, Vec<serde_json::Value>) {
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        if let Some(v) = value {
            cmd.env("QUORUM_STD_CANDIDATES", v);
        }
        cmd.args([
            "review",
            "--json",
            "--skip-context7",
            "--parallel",
            parallel,
        ])
        .args(files)
        .output()
        .unwrap()
    });
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        sent,
    )
}

#[test]
fn unset_or_0_sends_the_same_requests_and_no_instruction() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let (code, stderr, unset) = review(std::slice::from_ref(&file), None, "1");
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert!(!unset.is_empty(), "the axes made calls: {stderr}");
    for req in &unset {
        assert!(!request_text(req).contains(MARKER), "{req}");
    }
    let (code, stderr, zero) = review(std::slice::from_ref(&file), Some("0"), "1");
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert_eq!(zero, unset, "QUORUM_STD_CANDIDATES=0 is the control arm");
}

/// One file takes the sequential path whatever `--parallel` says; two
/// files with `--parallel 4` take the parallel one. Both are wired.
#[test]
fn set_every_axis_call_carries_the_instruction() {
    for (parallel, n_files) in [("1", 1), ("4", 2)] {
        let tmp = tempfile::tempdir().unwrap();
        let files: Vec<_> = ["a.rs", "b.rs"][..n_files]
            .iter()
            .map(|n| subject_named(tmp.path(), n))
            .collect();
        let (code, stderr, sent) = review(&files, Some("1"), parallel);
        assert!(
            matches!(code, Some(0..=2)),
            "--parallel {parallel}: review failed: {stderr}"
        );
        // correctness and security per file; testing-antipatterns skips a
        // non-test file.
        assert_eq!(
            sent.len(),
            2 * n_files,
            "--parallel {parallel}: one call per axis per file"
        );
        for req in &sent {
            let text = request_text(req);
            assert_eq!(
                text.matches(MARKER).count(),
                1,
                "--parallel {parallel}: instruction once in every call:\n{text}"
            );
        }
    }
}

#[test]
fn a_value_other_than_0_or_1_is_exit_3_before_any_call() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let (code, stderr, sent) = review(std::slice::from_ref(&file), Some("yes"), "1");
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_STD_CANDIDATES"), "{stderr}");
    assert!(sent.is_empty(), "no model call: {sent:?}");
}
