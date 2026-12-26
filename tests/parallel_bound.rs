//! #849: `--parallel N` bounds every model call and every Context7 search,
//! on every review path: the per-file fan-out of a multi-file run (axes and
//! `--deep`), and a single-file or `--parallel 1` run, which used to have no
//! semaphore at all.
//!
//! The stubs count requests in flight themselves ([`support::InFlightStub`]),
//! so the upper bound is exact rather than inferred from arrival times. The
//! lower bound ("still parallel") holds each reply for `HOLD`, long enough
//! that two requests released together overlap even on a loaded runner.

mod support;

use std::time::Duration;

/// As in tests/cache_warmup.rs: a loaded CI runner can stall a thread, and
/// only the "still parallel" check depends on this margin.
const HOLD: Duration = Duration::from_millis(1500);

fn small_files(dir: &std::path::Path, n: usize) -> Vec<std::path::PathBuf> {
    (0..n)
        .map(|i| {
            let p = dir.join(format!("f{i}.rs"));
            std::fs::write(
                &p,
                "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
            )
            .unwrap();
            p
        })
        .collect()
}

/// A source with a library hint (`sqlx`, declared and imported), so every
/// axis asks Context7 its question.
fn write_file_with_library_hint(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n\n[dependencies]\nsqlx = \"0.8\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let path = dir.join("src").join(name);
    std::fs::write(
        &path,
        "use sqlx::PgPool;\nuse sqlx::query_as;\n\npub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    path
}

#[test]
fn parallel_two_over_six_files_never_has_more_than_two_model_calls_in_flight() {
    let tmp = tempfile::tempdir().unwrap();
    let files = small_files(tmp.path(), 6);
    let home = tempfile::tempdir().unwrap();

    let (out, stub) =
        support::with_cassette_in_flight(home.path(), "rust_unwrap_finding", HOLD, |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--axes",
                "correctness",
            ])
            .args(["--parallel", "2"])
            .args(&files)
            .output()
            .unwrap()
        });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert_eq!(stub.total(), 6, "one correctness call per file: {stderr}");
    let peak = stub.max_in_flight();
    assert!(
        peak <= 2,
        "--parallel 2 had {peak} model calls in flight at once"
    );
    // Bounded, not serialised: after the warm-up (#847), two run together.
    assert!(peak >= 2, "the calls after the warm-up ran one at a time");
}

#[test]
fn deep_parallel_two_over_four_files_never_has_more_than_two_model_calls_in_flight() {
    let tmp = tempfile::tempdir().unwrap();
    let files = small_files(tmp.path(), 4);
    let home = tempfile::tempdir().unwrap();

    let (out, stub) =
        support::with_cassette_in_flight(home.path(), "deep_unwrap_candidates", HOLD, |mut cmd| {
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .args(["--parallel", "2"])
                .args(&files)
                .output()
                .unwrap()
        });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert!(
        stub.total() >= 4,
        "at least one agent turn per file, got {}: {stderr}",
        stub.total()
    );
    let peak = stub.max_in_flight();
    assert!(
        peak <= 2,
        "--deep --parallel 2 had {peak} model calls in flight at once"
    );
    assert!(peak >= 2, "--deep files ran one at a time");
}

/// #974: the judge's calls count too. They took no permit, so every file of
/// a `--parallel` run could ask the judge at once.
#[test]
fn judge_calls_are_bounded_by_parallel() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let files = small_files(tmp.path(), 4);
    let home = tempfile::tempdir().unwrap();
    let rules = home.path().join(".quorum/rules/rust");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("qh-probe.yml"),
        "id: qh-probe\nlanguage: Rust\nseverity: warning\nmessage: \"qh-probe fired\"\n\
         rule:\n  pattern: $A.len()\nmetadata:\n  precision: speculative\n  judge: optional\n",
    )
    .unwrap();
    let (out, stub) =
        support::with_cassette_in_flight(home.path(), "judge_tp_dual_shape", HOLD, |mut cmd| {
            cmd.args(["review", "--json", "--skip-context7", "--judge"])
                .args(["--axes", "correctness", "--parallel", "2"])
                .args(&files)
                .output()
                .unwrap()
        });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(matches!(out.status.code(), Some(0..=2)), "{stderr}");
    assert_eq!(
        stub.total(),
        8,
        "a judge and an axis call per file: {stderr}"
    );
    let peak = stub.max_in_flight();
    assert_eq!(
        peak, 2,
        "--parallel 2 had {peak} model calls in flight: {stderr}"
    );
}

#[test]
fn a_single_file_parallel_one_run_sends_its_context7_searches_one_at_a_time() {
    let proj = tempfile::tempdir().unwrap();
    let subject = write_file_with_library_hint(proj.path(), "a.rs");
    let home = tempfile::tempdir().unwrap();

    // Every search answers "no documentation" (an answer, not a failure).
    let context7 = support::InFlightStub::start(
        404,
        r#"{"error":"no_documentation_found"}"#.to_owned(),
        Duration::from_millis(300),
    );
    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args(["review", "--json", "--axes", "audit", "--parallel", "1"])
            .arg(&subject)
            // A dummy key so searches are sent, to the stub. The private
            // address is allowed by the QUORUM_ALLOW_PRIVATE_BASE_URL the
            // cassette already sets.
            .env("QUORUM_CONTEXT7_BASE_URL", context7.uri())
            .env("CONTEXT7_API_KEY", "ctx7-dummy-not-a-real-key")
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert!(
        context7.total() >= 2,
        "the audit axes each ask Context7 a question; got {} searches: {stderr}",
        context7.total()
    );
    let peak = context7.max_in_flight();
    assert_eq!(
        peak, 1,
        "--parallel 1 had {peak} Context7 searches in flight at once"
    );
}

/// A Context7 base URL that fails the validator (plaintext http to a
/// public host) stops the run before any file is reviewed, rather than
/// sending the key there or quietly reviewing without docs.
#[test]
fn a_context7_base_url_the_validator_rejects_is_a_tool_error() {
    let proj = tempfile::tempdir().unwrap();
    let subject = write_file_with_library_hint(proj.path(), "a.rs");
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--json"])
        .arg(&subject)
        .env("QUORUM_CONTEXT7_BASE_URL", "http://context7.com/api")
        .env("CONTEXT7_API_KEY", "ctx7-dummy-not-a-real-key")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_CONTEXT7_BASE_URL"), "{stderr}");
}
