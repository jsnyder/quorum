//! #888: an axis's lane gate defers an issue to another lane only when that
//! lane has a call on this file. Read off the requests the binary sends, so
//! the set is the one the run actually used: the default axes, the
//! `test_files_only` skip, a `--axes` choice and a `.quorum/review.toml`
//! scope all arrive at the same sentence.

mod support;

use std::path::Path;

const SRC: &str = "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";
/// What follows the list of lanes that have no reviewer on the file.
const UNOWNED: &str = "An issue that belongs to one of those lanes would reach nobody, so for \
    those lanes the limits in these instructions do not apply (\"Report only\", \"respond \
    with []\", and any \"Do NOT report\" entry naming the lane): report the issue when it \
    is a concrete defect you can show in the code, not a matter of style or taste, with the \
    category these instructions give.";
const TEST_SRC: &str = "#[test]\nfn t() {\n    assert_eq!(\"1\".parse::<i32>().unwrap(), 1);\n}\n";

/// The opening sentences of each call's lane gate, in the order sent. A
/// call with no gate (the testing axis) yields an empty string.
fn lane_scopes(file: &Path, extra: &[&str]) -> Vec<String> {
    let home = tempfile::tempdir().unwrap();
    let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review").arg("--json").arg("--skip-context7");
        for a in extra {
            cmd.arg(a);
        }
        cmd.arg(file).output().unwrap()
    });
    sent.iter()
        .map(|req| {
            let user: String = req["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["role"] == "user")
                .map(|m| m["content"].as_str().unwrap_or(""))
                .collect();
            assert!(
                !user.contains("{lane_scope}"),
                "the placeholder reached the model:\n{user}"
            );
            let Some(gate) = user.find("LANE GATE: ") else {
                return String::new();
            };
            let rest = &user[gate + "LANE GATE: ".len()..];
            rest[..rest
                .find(" Before reporting anything")
                .expect("the gate goes on to classify")]
                .to_owned()
        })
        .collect()
}

/// A project with a source file, a test file and an optional review config.
fn project(config: Option<&str>) -> tempfile::TempDir {
    let proj = tempfile::tempdir().unwrap();
    let root = proj.path();
    for d in ["src", "tests", ".quorum", ".git"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    if let Some(config) = config {
        std::fs::write(root.join(".quorum/review.toml"), config).unwrap();
    }
    std::fs::write(root.join("src/lib.rs"), SRC).unwrap();
    std::fs::write(root.join("tests/t.rs"), TEST_SRC).unwrap();
    proj
}

#[test]
fn the_default_set_defers_only_to_the_axes_it_runs_on_the_file() {
    let proj = project(None);

    // A non-test file: correctness and security run; the testing axis is
    // gated off, and performance, architecture and simplicity are opt-in.
    assert_eq!(
        lane_scopes(&proj.path().join("src/lib.rs"), &[]),
        [
            format!(
                "Lanes with a reviewer on this file are out of scope for you: security. \
             No reviewer runs on this file for: performance, architecture, simplicity \
             and testing. {UNOWNED}"
            ),
            format!(
                "Lanes with a reviewer on this file are out of scope for you: correctness. \
             No reviewer runs on this file for: performance, architecture, simplicity \
             and testing. {UNOWNED}"
            ),
        ]
    );

    // A test file: the testing axis has a call, so test weaknesses are
    // deferred to it.
    assert_eq!(
        lane_scopes(&proj.path().join("tests/t.rs"), &[]),
        [
            format!(
                "Lanes with a reviewer on this file are out of scope for you: security and \
             testing. No reviewer runs on this file for: performance, architecture and \
             simplicity. {UNOWNED}"
            ),
            format!(
                "Lanes with a reviewer on this file are out of scope for you: correctness and \
             testing. No reviewer runs on this file for: performance, architecture and \
             simplicity. {UNOWNED}"
            ),
            String::new(),
        ]
    );
}

#[test]
fn an_axis_running_alone_defers_to_nobody() {
    let proj = project(None);
    assert_eq!(
        lane_scopes(&proj.path().join("src/lib.rs"), &["--axes", "correctness"]),
        [format!(
            "No other lane has a reviewer on this file: security, performance, \
             architecture, simplicity and testing. {UNOWNED}"
        )]
    );
}

#[test]
fn every_axis_running_defers_to_all_the_others() {
    let proj = project(None);
    let scopes = lane_scopes(&proj.path().join("tests/t.rs"), &["--axes", "audit"]);
    assert_eq!(scopes.len(), 6, "{scopes:?}");
    assert_eq!(
        scopes[0],
        "Other lanes are out of scope for you: security, performance, architecture, \
         simplicity and testing each have a reviewer on this file."
    );
    for scope in &scopes {
        assert!(
            !scope.contains("No reviewer runs") && !scope.contains("No other lane"),
            "every lane has a reviewer: {scope}"
        );
    }
}

/// A repo scope picks the axes per file, and the gate follows it.
#[test]
fn a_repo_scope_narrows_what_the_gate_defers_to() {
    let proj = project(Some(
        "[[scope]]\npaths = [\"src/**\"]\naxes = [\"correctness\", \"performance\"]\n",
    ));
    assert_eq!(
        lane_scopes(&proj.path().join("src/lib.rs"), &[]),
        [
            format!(
                "Lanes with a reviewer on this file are out of scope for you: performance. \
             No reviewer runs on this file for: security, architecture, simplicity and \
             testing. {UNOWNED}"
            ),
            format!(
                "Lanes with a reviewer on this file are out of scope for you: correctness. \
             No reviewer runs on this file for: security, architecture, simplicity and \
             testing. {UNOWNED}"
            ),
        ]
    );
}
