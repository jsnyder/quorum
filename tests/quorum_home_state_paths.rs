//! Issue #716: `QUORUM_HOME` relocates every piece of state, not just some.
//!
//! Before the fix, `QUORUM_HOME` moved `feedback.jsonl` and the review store
//! while user ast-grep rules and `judge_cache.jsonl` still came from
//! `$HOME/.quorum`. CI callers that point `QUORUM_HOME` at a cached per-run
//! directory had to override `HOME` too, or their rules and judge verdicts
//! went to the runner's real profile.
//!
//! Every test here points `HOME` and `QUORUM_HOME` at two different temp dirs.
//! With both at one directory (as `quorum_with_quorum_home` does) the bug is
//! invisible: `$HOME/.quorum` and `QUORUM_HOME` would just be two names that
//! never collide.

mod support;

use std::path::Path;

/// A user rule that fires on one marker call. `judge` is a parameter so the
/// judge test can make the rule speculative.
fn write_rule(rules_root: &Path, id: &str, judge: &str) {
    let dir = rules_root.join("rust");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.yml")),
        format!(
            "id: {id}\nlanguage: Rust\nseverity: warning\n\
             message: \"{id} fired\"\n\
             rule:\n  pattern: qh_probe_marker()\n\
             metadata:\n  precision: speculative\n  judge: {judge}\n"
        ),
    )
    .unwrap();
}

fn write_subject(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("subject.rs");
    std::fs::write(&path, "fn main() {\n    qh_probe_marker();\n}\n").unwrap();
    path
}

/// Three separate roots: `$HOME`, `QUORUM_HOME`, and the reviewed project. The
/// project is separate so its own `rules/` directory cannot be what fired.
struct Roots {
    home: tempfile::TempDir,
    quorum_home: tempfile::TempDir,
    work: tempfile::TempDir,
}

fn roots() -> Roots {
    Roots {
        home: tempfile::tempdir().unwrap(),
        quorum_home: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
    }
}

#[test]
fn user_rules_come_from_quorum_home_not_home() {
    let r = roots();
    write_rule(&r.quorum_home.path().join("rules"), "qh-probe", "skip");
    write_rule(
        &r.home.path().join(".quorum").join("rules"),
        "home-probe",
        "skip",
    );
    let subject = write_subject(r.work.path());

    let out = support::quorum_with_separate_quorum_home(r.home.path(), r.quorum_home.path())
        .arg("review")
        .arg("--json")
        .arg(&subject)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        stdout.contains("ast-grep:rust/qh-probe"),
        "a user rule under QUORUM_HOME/rules must fire\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !stdout.contains("home-probe"),
        "a rule under $HOME/.quorum/rules must not load when QUORUM_HOME is set\n\
         stdout={stdout}"
    );
}

#[test]
fn judge_cache_is_written_under_quorum_home_and_nothing_under_home() {
    let r = roots();
    // Optional, not required: the finding survives either way, so a cache
    // miss shows up as a missing file rather than as a vanished finding.
    write_rule(&r.quorum_home.path().join("rules"), "qh-probe", "optional");
    let subject = write_subject(r.work.path());
    let quorum_home = r.quorum_home.path().to_path_buf();

    // The cassette's one item satisfies both the reviewer's finding schema and
    // the judge's verdict schema, because the mock replies to every POST with
    // the same body. It is synthetic, like `malformed_response.json`.
    let (out, sent) = support::with_cassette(r.home.path(), "judge_tp_dual_shape", |mut cmd| {
        cmd.env("QUORUM_HOME", &quorum_home)
            .arg("review")
            .arg("--json")
            .arg("--judge")
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        sent.iter().any(|b| b.to_string().contains("qh-probe")),
        "the judge was never asked about the user rule, so this test proves \
         nothing about the cache\nstderr={stderr}"
    );

    let cache = quorum_home.join("judge_cache.jsonl");
    let text = std::fs::read_to_string(&cache).unwrap_or_else(|e| {
        panic!(
            "judge cache must be written under QUORUM_HOME ({}): {e}\nstderr={stderr}",
            cache.display()
        )
    });
    assert!(
        text.contains("ast-grep:rust/qh-probe"),
        "cache should hold the verdict for the user rule, got: {text}"
    );

    let leaked = r.home.path().join(".quorum");
    assert!(
        !leaked.exists(),
        "nothing may be created under $HOME/.quorum when QUORUM_HOME is set; found {}: {:?}",
        leaked.display(),
        std::fs::read_dir(&leaked)
            .map(|d| d
                .filter_map(|e| e.ok())
                .map(|e| e.file_name())
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
}

/// A relative `QUORUM_HOME` is rejected by every command, not just
/// `quorum context`. Accepting it in `review` meant state landed under
/// whatever directory the command ran from, so two runs from two directories
/// silently used two state dirs.
#[test]
fn relative_quorum_home_is_rejected_by_review() {
    let r = roots();
    let subject = write_subject(r.work.path());
    let out = support::quorum_with_separate_quorum_home(r.home.path(), Path::new("rel-state"))
        .current_dir(r.work.path())
        .arg("review")
        .arg("--json")
        .arg(&subject)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "relative QUORUM_HOME must be a tool error\nstderr={stderr}"
    );
    assert!(
        stderr.contains("QUORUM_HOME must be an absolute path"),
        "the error must name the requirement\nstderr={stderr}"
    );
    assert!(
        !r.work.path().join("rel-state").exists(),
        "nothing may be created under the relative path"
    );
}
