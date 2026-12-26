//! #980: state quorum cannot read or open stops the run (exit 3, naming the
//! file) instead of being replaced by an empty one. `review` used to lose its
//! own record; `stats` used to report zero reviews.
mod support;

/// A directory where the file should be: opening or reading it fails on
/// every platform, whoever runs the tests.
fn home_with_directory_at(name: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".quorum").join(name)).unwrap();
    home
}

/// With the default axes, `--ensemble` and `--deep`: an error names the file,
/// nothing is sent, and no file is reported as reviewed.
fn review_stops_without_a_model_call(broken: &str) {
    for mode in [&[][..], &["--ensemble"], &["--deep"]] {
        let home = home_with_directory_at(broken);
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.rs");
        std::fs::write(&file, "pub fn one() -> i32 {\n    1\n}\n").unwrap();
        let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
            cmd.args(["review", "--skip-context7"])
                .args(mode)
                .arg(&file)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{mode:?}: {stderr}");
        assert!(
            stderr
                .lines()
                .any(|l| l.starts_with("Error: cannot") && l.contains(broken)),
            "{mode:?}: {stderr}"
        );
        assert!(!stderr.contains("Reviewed "), "{mode:?}: {stderr}");
        assert!(sent.is_empty(), "{mode:?}: a model call was made: {stderr}");
    }
}

#[test]
fn review_stops_when_the_database_cannot_open() {
    review_stops_without_a_model_call("quorum.db");
}

#[test]
fn review_stops_when_recorded_feedback_cannot_be_read() {
    review_stops_without_a_model_call("feedback.jsonl");
}

#[test]
fn stats_stops_when_its_data_cannot_be_read() {
    for broken in ["quorum.db", "feedback.jsonl"] {
        for args in [&["stats"][..], &["stats", "--join-health"]] {
            let home = home_with_directory_at(broken);
            let out = support::quorum_std(home.path())
                .args(args)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "{args:?} {broken}: {stderr}");
            assert!(
                stderr
                    .lines()
                    .any(|l| l.starts_with("Error") && l.contains(broken)),
                "{args:?} {broken}: {stderr}"
            );
        }
    }
}

/// #992: a damaged database used to be moved aside and replaced by an empty
/// one, and the run carried on.
#[test]
fn a_damaged_database_stops_the_run_and_is_left_alone() {
    let garbage = b"this is not a sqlite database";
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.rs");
    std::fs::write(&file, "pub fn one() -> i32 {\n    1\n}\n").unwrap();
    let file = file.to_str().unwrap();
    for args in [
        &["review", file][..],
        &["stats"],
        &["stats", "--join-health"],
    ] {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".quorum");
        let db = state.join("quorum.db");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(&db, garbage).unwrap();
        let run = || {
            support::quorum_std(home.path())
                .args(args)
                .output()
                .unwrap()
        };

        let out = run();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {stderr}");
        let at = state.to_str().unwrap();
        for part in [
            at,
            "is damaged",
            "First stop every running quorum",
            "before you run quorum again",
            "starts with an empty history",
        ] {
            assert!(stderr.contains(part), "{args:?}: no {part:?} in: {stderr}");
        }
        assert_eq!(std::fs::read(&db).unwrap(), garbage, "{args:?}");
        assert!(!state.join("quorum.db.corrupt").exists(), "{args:?}");

        // The way out the message gives works.
        std::fs::rename(&db, state.join("kept.db")).unwrap();
        let out = run();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
    }
}
