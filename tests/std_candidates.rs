//! #883: every axis call of a standard review asks the model to enumerate
//! candidates (and every further instance of the same slip) before deciding
//! findings. Same call, same output schema. On by default; `--no-candidates`
//! or `QUORUM_STD_CANDIDATES=0` sends what `main` sent before #883. These pin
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

/// One review of `files` with `QUORUM_STD_CANDIDATES` set to `value` (unset
/// when `None`) and `extra` flags: exit code, stderr and every request sent.
fn review(
    files: &[std::path::PathBuf],
    value: Option<&str>,
    parallel: &str,
    extra: &[&str],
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
        .args(extra)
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

/// One file takes the sequential path whatever `--parallel` says; two
/// files with `--parallel 4` take the parallel one. Both are wired, and the
/// instruction is there with nothing set (unset) and with `1`.
#[test]
fn by_default_every_axis_call_carries_the_instruction() {
    for value in [None, Some("1")] {
        for (parallel, n_files) in [("1", 1), ("4", 2)] {
            let tmp = tempfile::tempdir().unwrap();
            let files: Vec<_> = ["a.rs", "b.rs"][..n_files]
                .iter()
                .map(|n| subject_named(tmp.path(), n))
                .collect();
            let (code, stderr, sent) = review(&files, value, parallel, &[]);
            let at = format!("{value:?} --parallel {parallel}");
            assert!(matches!(code, Some(0..=2)), "{at}: review failed: {stderr}");
            // correctness and security per file; testing-antipatterns skips
            // a non-test file.
            assert_eq!(sent.len(), 2 * n_files, "{at}: one call per axis per file");
            for req in &sent {
                let text = request_text(req);
                assert_eq!(
                    text.matches(MARKER).count(),
                    1,
                    "{at}: instruction once in every call:\n{text}"
                );
            }
        }
    }
}

/// The two opt-outs send the same requests, none with the instruction.
#[test]
fn no_candidates_and_0_send_the_same_requests_and_no_instruction() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let (code, stderr, flag) = review(std::slice::from_ref(&file), None, "1", &["--no-candidates"]);
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert_eq!(flag.len(), 2, "the axes made calls: {stderr}");
    for req in &flag {
        assert!(!request_text(req).contains(MARKER), "{req}");
    }
    let (code, stderr, zero) = review(std::slice::from_ref(&file), Some("0"), "1", &[]);
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert_eq!(zero, flag, "QUORUM_STD_CANDIDATES=0 is --no-candidates");
}

/// A typo must not quietly pick a mode: checked before any call, also when
/// the flag would turn the instruction off anyway.
#[test]
fn a_value_other_than_0_or_1_is_exit_3_before_any_call() {
    for extra in [&[][..], &["--no-candidates"][..]] {
        let tmp = tempfile::tempdir().unwrap();
        let file = subject(tmp.path());
        let (code, stderr, sent) = review(std::slice::from_ref(&file), Some("yes"), "1", extra);
        assert_eq!(code, Some(3), "{extra:?}: {stderr}");
        assert!(
            stderr.contains("QUORUM_STD_CANDIDATES"),
            "{extra:?}: {stderr}"
        );
        assert!(sent.is_empty(), "{extra:?}: no model call: {sent:?}");
    }
}

/// `--no-candidates` changes the axes' prompt only. A run that does not use
/// the axes (`--deep`, `--ensemble`, `--mode plan|docs` without `--axes`)
/// would silently ignore it, so it is refused before any call.
#[test]
fn no_candidates_on_a_run_without_axes_is_exit_3_before_any_call() {
    let mut failures = Vec::new();
    for extra in [
        &["--deep"][..],
        &["--ensemble"][..],
        &["--mode", "plan"][..],
        &["--mode", "docs"][..],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let file = subject(tmp.path());
        let mut args = vec!["--no-candidates"];
        args.extend_from_slice(extra);
        let (code, stderr, sent) = review(std::slice::from_ref(&file), None, "1", &args);
        // Every case is checked before failing, so a broken refusal names
        // each path it lets through.
        if code != Some(3) || !stderr.contains("--no-candidates") || !sent.is_empty() {
            let calls = sent.len();
            failures.push(format!(
                "{extra:?}: exit {code:?}, {calls} call(s): {stderr}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// `--mode plan --axes default` runs the axes, so the instruction (and its
/// opt-out) applies there too.
#[test]
fn a_prose_mode_with_explicit_axes_carries_the_instruction() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let plan = ["--mode", "plan", "--axes", "correctness"];
    let (code, stderr, sent) = review(std::slice::from_ref(&file), None, "1", &plan);
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert_eq!(sent.len(), 1, "{stderr}");
    assert_eq!(request_text(&sent[0]).matches(MARKER).count(), 1);
    let mut off = plan.to_vec();
    off.push("--no-candidates");
    let (code, stderr, sent) = review(std::slice::from_ref(&file), None, "1", &off);
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert_eq!(sent.len(), 1, "{stderr}");
    assert!(!request_text(&sent[0]).contains(MARKER));
}

/// A value that is not UTF-8 is not "unset": it is refused like any other
/// value that is not 0 or 1.
#[cfg(unix)]
#[test]
fn a_non_utf8_value_is_exit_3_before_any_call() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env(
            "QUORUM_STD_CANDIDATES",
            std::ffi::OsStr::from_bytes(b"\xff"),
        )
        .args(["review", "--json", "--skip-context7"])
        .arg(&file)
        .output()
        .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_STD_CANDIDATES"), "{stderr}");
    assert!(sent.is_empty(), "no model call: {sent:?}");
}

/// As `QUORUM_DEEP_CANDIDATES` is read only by `--deep` (#882), the
/// variable is read only by a run that uses the axes: it is a standing
/// preference, and a run that never sends the instruction does not check it.
#[test]
fn the_variable_is_not_read_by_a_run_without_axes() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let (code, stderr, sent) = review(std::slice::from_ref(&file), Some("yes"), "1", &["--deep"]);
    assert!(matches!(code, Some(0..=2)), "review failed: {stderr}");
    assert!(!sent.is_empty(), "{stderr}");
}

/// An AST-only run (no API key) resolves the axes but sends no axis call,
/// so it does not read the variable either (CI quorum review on #885).
#[test]
fn the_variable_is_not_read_by_an_ast_only_run() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .env("QUORUM_STD_CANDIDATES", "yes")
        .args(["review", "--json"])
        .arg(&file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "AST-only review failed: {stderr}"
    );
}
