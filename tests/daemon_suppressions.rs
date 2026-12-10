//! #793: a repository's suppression rules apply under `--daemon` as they do
//! without it. The client settles the daemon's findings, so it applies the
//! rules from `.quorum/suppress.toml` and `.quorum/review.toml` `[[suppress]]`
//! of the repository it has; the daemon may not have it.

mod support;

use std::path::PathBuf;

/// The title of the finding in the `rust_unwrap_finding` cassette.
const MODEL_FINDING: &str = "unwrap() on a fallible parse can panic";

const SRC: &str = "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";

/// A repository with one source file and the given `.quorum/` files.
fn project(suppress_toml: Option<&str>, review_toml: Option<&str>) -> (tempfile::TempDir, PathBuf) {
    let proj = tempfile::tempdir().unwrap();
    let root = proj.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for d in ["src", ".quorum", ".git"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    if let Some(s) = suppress_toml {
        std::fs::write(root.join(".quorum/suppress.toml"), s).unwrap();
    }
    if let Some(r) = review_toml {
        std::fs::write(root.join(".quorum/review.toml"), r).unwrap();
    }
    let src = root.join("src/lib.rs");
    std::fs::write(&src, SRC).unwrap();
    (proj, src)
}

/// `review --daemon --json <file>` against a cassette-backed daemon.
fn daemon_review(file: &std::path::Path) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::daemon::review_on_cassette(
        home.path(),
        "rust_unwrap_finding",
        &[file.as_os_str()],
    );
    assert_eq!(
        sent.len(),
        1,
        "the daemon asks the model once; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// `review --json <file>` without the daemon, on the same cassette.
fn local_review(file: &std::path::Path) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let (out, _) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness")
            .arg(file)
            .output()
            .unwrap()
    });
    out
}

fn shows_model_finding(out: &std::process::Output) -> bool {
    String::from_utf8_lossy(&out.stdout).contains(MODEL_FINDING)
}

/// A local review that ran to completion and produced JSON: the absence of
/// the finding then means it was suppressed, not that the run failed.
fn assert_completed(out: &std::process::Output) {
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "the local review must complete; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<serde_json::Value>(&stdout)
        .unwrap_or_else(|e| panic!("the local review must print JSON ({e}):\n{stdout}"));
}

/// Without a rule the daemon's finding is shown, so the tests below cannot
/// pass because the finding never arrived.
#[test]
fn without_a_rule_the_daemon_finding_is_shown() {
    let (_proj, src) = project(None, None);
    let out = daemon_review(&src);
    assert!(
        shows_model_finding(&out),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `.quorum/suppress.toml` rule hides the finding under `--daemon`, as it
/// does without it.
#[test]
fn suppress_toml_hides_the_finding_under_daemon_as_without_it() {
    let (_proj, src) = project(
        Some("[[suppress]]\npattern = \"fallible parse\"\nreason = \"fixture\"\n"),
        None,
    );

    let local = local_review(&src);
    assert_completed(&local);
    assert!(
        !shows_model_finding(&local),
        "precondition: hidden without --daemon; stdout:\n{}",
        String::from_utf8_lossy(&local.stdout)
    );

    let out = daemon_review(&src);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !shows_model_finding(&out),
        "suppressed by .quorum/suppress.toml, yet shown under --daemon:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A `[[suppress]]` rule in `.quorum/review.toml` likewise, including its
/// `file` glob, which is relative to the config's directory.
#[test]
fn review_toml_suppress_hides_the_finding_under_daemon_as_without_it() {
    let (_proj, src) = project(
        None,
        Some(
            "[[suppress]]\npattern = \"fallible parse\"\nfile = \"src/**\"\nreason = \"fixture\"\n",
        ),
    );

    let local = local_review(&src);
    assert_completed(&local);
    assert!(
        !shows_model_finding(&local),
        "precondition: hidden without --daemon; stdout:\n{}",
        String::from_utf8_lossy(&local.stdout)
    );

    let out = daemon_review(&src);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !shows_model_finding(&out),
        "suppressed by review.toml [[suppress]], yet shown under --daemon:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A review.toml that does not load stops the run before any file is sent
/// to the daemon (exit 3), as it does without `--daemon`: otherwise its
/// suppressions would be dropped without a word. An unscoped empty pattern
/// is such a config (it would suppress the whole repository).
#[test]
fn an_invalid_review_toml_is_exit_3_under_daemon() {
    let (_proj, src) = project(None, Some("[[suppress]]\npattern = \"\"\n"));
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::daemon::review_on_cassette(home.path(), "rust_unwrap_finding", &[src.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("empty pattern"), "says why:\n{stderr}");
    assert!(sent.is_empty(), "nothing reaches the model: {sent:?}");
}

/// Codex on #804: under `--diff-file`, a suppressed finding outside the
/// changed lines is hidden and suppressed in one settle step; the summary
/// must still count it, as the CLI path's does.
#[test]
fn a_suppressed_finding_outside_the_diff_is_counted() {
    let (proj, src) = project(
        Some("[[suppress]]\npattern = \"fallible parse\"\nreason = \"fixture\"\n"),
        None,
    );
    // A second function after the one the finding is in; only it changes.
    let body = format!("{SRC}\npub fn other() -> i32 {{\n    2\n}}\n");
    std::fs::write(&src, &body).unwrap();
    let patch = proj.path().join("d.patch");
    std::fs::write(
        &patch,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -6 +6 @@\n-    1\n+    2\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::daemon::review_on_cassette(
        home.path(),
        "rust_unwrap_finding",
        &[src.as_os_str(), "--diff-file".as_ref(), patch.as_os_str()],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "stderr:\n{stderr}"
    );
    assert!(
        !shows_model_finding(&out),
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("1 suppressed by the repository's .quorum rules"),
        "the out-of-diff suppression must be counted; stderr:\n{stderr}"
    );
}
