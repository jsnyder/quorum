//! #803: the repository's suppression config is strict. A
//! `.quorum/suppress.toml` that does not parse, or a suppression rule with a
//! key this version does not know (in `suppress.toml` or in `review.toml`
//! `[[suppress]]`), stops the run with exit 3 before any model call, naming
//! the file and the problem. Read leniently, the run would go ahead with
//! none of the file's rules, or with a rule missing the `file` glob its
//! author misspelt, and show the findings the repository suppresses.
//!
//! Both the local and the `--daemon` path load the rules through
//! `load_run_suppressions` (#804), so each case runs on both.

mod support;

use std::path::PathBuf;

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

/// `review --json <file>` on a cassette: the output and every model request.
fn local_review(file: &std::path::Path) -> (std::process::Output, Vec<serde_json::Value>) {
    let home = tempfile::tempdir().unwrap();
    support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness")
            .arg(file)
            .output()
            .unwrap()
    })
}

/// `review --daemon --json <file>` against a cassette-backed daemon.
fn daemon_review(file: &std::path::Path) -> (std::process::Output, Vec<serde_json::Value>) {
    let home = tempfile::tempdir().unwrap();
    support::daemon::review_on_cassette(home.path(), "rust_unwrap_finding", &[file.as_os_str()])
}

/// Exit 3, no model request, and stderr names every `needle`.
fn assert_refused(
    path: &str,
    (out, sent): &(std::process::Output, Vec<serde_json::Value>),
    needles: &[&str],
) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{path}: stderr:\n{stderr}");
    assert!(
        sent.is_empty(),
        "{path}: nothing reaches the model: {sent:?}"
    );
    for n in needles {
        assert!(
            stderr.contains(n),
            "{path}: stderr must name {n:?}:\n{stderr}"
        );
    }
}

/// The control: a well-formed suppress.toml lets the review run and reach
/// the model, so the zero requests below are the config's doing.
#[test]
fn a_well_formed_suppress_toml_reviews() {
    let (_proj, src) = project(
        Some("[[suppress]]\npattern = \"fallible parse\"\nreason = \"fixture\"\n"),
        None,
    );
    let (out, sent) = local_review(&src);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!sent.is_empty(), "the control must reach the model");
}

const MALFORMED: &str = "[[suppress]\npattern = \"fallible parse\"\n";

#[test]
fn a_malformed_suppress_toml_is_exit_3() {
    let (_proj, src) = project(Some(MALFORMED), None);
    assert_refused("local", &local_review(&src), &["suppress.toml"]);
}

#[test]
fn a_malformed_suppress_toml_is_exit_3_under_daemon() {
    let (_proj, src) = project(Some(MALFORMED), None);
    assert_refused("daemon", &daemon_review(&src), &["suppress.toml"]);
}

/// `fiel` for `file`: read leniently, the rule would apply to every file.
const MISSPELT_RULE: &str = "[[suppress]]\npattern = \"fallible parse\"\nfiel = \"src/**\"\n";

#[test]
fn a_misspelt_key_in_review_toml_suppress_is_exit_3() {
    let (_proj, src) = project(None, Some(MISSPELT_RULE));
    assert_refused("local", &local_review(&src), &["review.toml", "fiel"]);
}

#[test]
fn a_misspelt_key_in_review_toml_suppress_is_exit_3_under_daemon() {
    let (_proj, src) = project(None, Some(MISSPELT_RULE));
    assert_refused("daemon", &daemon_review(&src), &["review.toml", "fiel"]);
}

#[test]
fn a_misspelt_key_in_suppress_toml_is_exit_3() {
    let (_proj, src) = project(Some(MISSPELT_RULE), None);
    assert_refused("local", &local_review(&src), &["suppress.toml", "fiel"]);
}

/// An unknown top-level table in suppress.toml (`[[suppression]]` for
/// `[[suppress]]`) would otherwise be a file with no rules.
#[test]
fn a_misspelt_table_in_suppress_toml_is_exit_3() {
    let (_proj, src) = project(
        Some("[[suppression]]\npattern = \"fallible parse\"\n"),
        None,
    );
    assert_refused(
        "local",
        &local_review(&src),
        &["suppress.toml", "suppression"],
    );
}
