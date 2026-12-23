//! `QUORUM_STAGED=1` for the standard review (#938): the stages of
//! `tests/staged_deep.rs` with no lookups. The axes selected for a file are
//! lenses, one line each in the candidates and the verify request, in both
//! modes. Off, and where the setting does not apply, the axes send what they
//! always did.
//!
//! `staged_lenses` is hand-written, like `staged_deep`: one object that
//! answers every request (`--deep`'s read request with no lookups). Its four candidates are on lines 1 to 4 of
//! [`SUBJECT`] and name as their lens "reliability", "Testing Antipatterns",
//! "performance" and "readability"; each also asks for a lookup nobody
//! offered. No
//! candidate names a file, so they are about whichever file was sent. The first
//! is the defect a rule flags on line 2.
mod support;

use std::path::Path;

const SETTING: &str = "QUORUM_STAGED";
const ON: &[(&str, &str)] = &[(SETTING, "1")];
const CASSETTE: &str = "staged_lenses";

const SUBJECT: &str = "\
fn save(path: &std::path::Path, data: &str) -> usize {
    std::fs::write(path, data);
    let n = data.len();
    n * 2
}
";
const TESTS: &str = "\n#[test]\nfn saves() {\n    save(std::path::Path::new(\"x\"), \"y\");\n}\n";

const CORRECTNESS: &str =
    "- Correctness: Behavior vs. spec, edge cases, unchecked assumptions, error handling";
const SECURITY: &str =
    "- Security: Input validation, auth boundaries, secrets, injection vectors, crypto misuse";
const TESTING: &str = "- Testing Antipatterns: Test reliability, isolation, determinism, and common testing anti-patterns";

/// A repository with `src/a.rs` (no tests), `src/t.rs` (the same with a
/// test) and `src/c.rs`.
fn project(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for sub in [".git", ".quorum", "src", "fixtures"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    for (path, text) in [
        ("Cargo.toml", "[package]\nname = \"p\"\n".to_string()),
        (".quorum/review.toml", config.to_string()),
        ("src/a.rs", SUBJECT.to_string()),
        ("src/t.rs", format!("{SUBJECT}{TESTS}")),
        ("src/c.rs", SUBJECT.to_string()),
        (
            "fixtures/planted.rs",
            "pub fn planted_helper() {}\n".to_string(),
        ),
    ] {
        std::fs::write(dir.path().join(path), text).unwrap();
    }
    dir
}

struct Run {
    code: Option<i32>,
    stderr: String,
    json: serde_json::Value,
    sent: Vec<serde_json::Value>,
    home: tempfile::TempDir,
}

fn review_off(
    cassette: &str,
    dir: &Path,
    env: &[(&str, &str)],
    args: &[&str],
    files: &[&str],
) -> Run {
    review_at_home(
        tempfile::tempdir().unwrap(),
        cassette,
        dir,
        env,
        args,
        files,
    )
}

fn review_at_home(
    home: tempfile::TempDir,
    cassette: &str,
    dir: &Path,
    env: &[(&str, &str)],
    args: &[&str],
    files: &[&str],
) -> Run {
    let (out, sent) = support::with_cassette(home.path(), cassette, |mut cmd| {
        cmd.envs(env.iter().copied())
            .args(["review", "--json", "--skip-context7"])
            .args(args)
            .args(files.iter().map(|f| dir.join(f)))
            .output()
            .unwrap()
    });
    Run {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        json: serde_json::from_slice(&out.stdout).unwrap_or_default(),
        sent,
        home,
    }
}

fn review(dir: &Path, env: &[(&str, &str)], args: &[&str], files: &[&str]) -> Run {
    review_off(CASSETTE, dir, env, args, files)
}

impl Run {
    fn findings(&self) -> Vec<&serde_json::Value> {
        let files = self.json.as_array().into_iter().flatten();
        files
            .flat_map(|f| f["findings"].as_array().into_iter().flatten())
            .collect()
    }

    fn incomplete(&self) -> serde_json::Value {
        let files = self.json.as_array().into_iter().flatten();
        files
            .filter_map(|e| e["_meta"].get("incomplete").cloned())
            .next()
            .unwrap_or_default()
    }

    /// Sent requests, whole, in an order `--parallel` does not decide.
    fn requests(&self) -> Vec<String> {
        let mut all: Vec<String> = self.sent.iter().map(|r| r.to_string()).collect();
        all.sort();
        all
    }
}

fn message<'a>(req: &'a serde_json::Value, role: &str) -> &'a str {
    let messages = req["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    let of_role = messages.iter().find(|m| m["role"] == role).unwrap();
    of_role["content"].as_str().unwrap()
}

/// The lens lines of a request, from after the code to the next line that is
/// not one.
fn lenses(req: &serde_json::Value) -> Vec<&str> {
    message(req, "user")
        .split_once("under one of these lenses:\n")
        .map(|(_, after)| after.lines().take_while(|l| l.starts_with("- ")).collect())
        .unwrap_or_default()
}

/// Requests per file: `--deep` first asks what to read (#943).
fn per_file(args: &[&str]) -> usize {
    2 + usize::from(args.contains(&"--deep"))
}

fn is_read(req: &serde_json::Value) -> bool {
    message(req, "user").contains("choose what to read before")
}

fn is_verify(req: &serde_json::Value) -> bool {
    message(req, "user").contains("Now verify each numbered candidate")
}

/// Two requests per file on both paths, whatever the number of axes. Neither
/// offers a tool or says a word about lookups, not even the ones the
/// candidates asked for, and neither carries an axis's own prompt.
#[test]
fn a_standard_review_costs_two_requests_per_file_and_offers_no_lookups() {
    let dir = project("");
    for (args, files) in [
        (&["--parallel", "1"][..], &["src/a.rs"][..]),
        (&["--parallel", "4"], &["src/a.rs", "src/c.rs"]),
        (&["--parallel", "1", "--axes", "audit"], &["src/t.rs"]),
    ] {
        let run = review(dir.path(), ON, args, files);
        assert!(matches!(run.code, Some(1..=2)), "{args:?}: {}", run.stderr);
        assert_eq!(run.sent.len(), 2 * files.len(), "{args:?}: {}", run.stderr);
        let verify = run.sent.iter().filter(|r| is_verify(r)).count();
        assert_eq!(verify, files.len(), "{args:?}");
        for req in &run.sent {
            assert!(req.get("tools").is_none(), "{args:?}: {:?}", req["tools"]);
            let said = format!("{}{}", message(req, "system"), message(req, "user"));
            for absent in ["lookup", "Lookup", "looked up", "skill_instructions"] {
                assert!(!said.contains(absent), "{args:?}: {absent}: {said}");
            }
        }
    }
}

/// The two modes are one set of stages: with the same file and axes, all of
/// `--deep`'s candidates request that standard's lacks is the offer of
/// lookups. The diff, the notes and the cross-file context are in both.
#[test]
fn standard_and_deep_candidates_requests_differ_only_in_the_lookup_text() {
    let dir = project("[project]\nnotes = [\"NOTED\"]\n");
    let patch = dir.path().join("change.patch");
    let hunk = |path: &str| {
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -2,1 +2,1 @@\n-    old();\n+    std::fs::write(path, data);\n"
        )
    };
    std::fs::write(&patch, hunk("src/a.rs") + &hunk("src/c.rs")).unwrap();
    let env = [(SETTING, "1"), ("QUORUM_CROSS_FILE_CONTEXT", "1")];
    let first = |mode: &[&str]| {
        let args = [&["--diff-file", patch.to_str().unwrap()], mode].concat();
        let run = review(dir.path(), &env, &args, &["src/a.rs"]);
        assert_eq!(run.sent.len(), per_file(mode), "{mode:?}: {}", run.stderr);
        run.sent[run.sent.len() - 2].clone()
    };
    for axes in [&[][..], &["--axes", "performance,security"]] {
        let standard = first(axes);
        let deep = first(&[axes, &["--deep"]].concat());
        let shown = message(&standard, "user");
        assert!(shown.contains("NOTED") && shown.contains("src/c.rs"));
        assert_eq!(message(&standard, "system"), message(&deep, "system"));

        let mut rest = message(&deep, "user").to_string();
        for (from, to) in [
            (
                " Where a candidate depends on code not shown here",
                "gives the check what they return.",
            ),
            (", \"lookups\": an array", "relative to the project's root"),
        ] {
            let start = rest.find(from).unwrap_or_else(|| panic!("{from}: {rest}"));
            let end = start + rest[start..].find(to).unwrap() + to.len();
            rest.replace_range(start..end, "");
        }
        assert_eq!(message(&standard, "user"), rest);
    }
}

/// The requests of a file start with the same system message, and the
/// whole view of the file is in it, its change included, so the provider's
/// prompt cache can serve it to the later ones (#941).
#[test]
fn the_requests_of_a_file_share_a_system_message_that_holds_its_view() {
    for config in ["", "[project]\nnotes = [\"NOTED\"]\n"] {
        let dir = project(config);
        let patch = dir.path().join("change.patch");
        let hunk = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -2,1 +2,1 @@\n-    old();\n+    std::fs::write(path, data);\n";
        std::fs::write(&patch, hunk).unwrap();
        for mode in [&[][..], &["--deep"], &["--axes", "audit"]] {
            let args = [mode, &["--diff-file", patch.to_str().unwrap()]].concat();
            let run = review(dir.path(), ON, &args, &["src/a.rs"]);
            assert_eq!(run.sent.len(), per_file(&args), "{args:?}: {}", run.stderr);
            let shared = &run.sent[0]["messages"][0];
            assert_eq!(shared["role"], "system");
            for later in &run.sent[1..] {
                assert_eq!(shared, &later["messages"][0], "{args:?}");
            }
            let shown = message(&run.sent[0], "system");
            assert!(shown.ends_with("</code_under_review>"), "{shown}");
            assert!(shown.contains("n * 2") && shown.contains("-    old();"));
            for req in &run.sent {
                assert!(!message(req, "user").contains("<code_under_review>"));
            }
        }
    }
}

/// The candidates and the verify request of both modes name the axes selected for the file, one line
/// each from the manifest, and no other.
#[test]
fn both_requests_name_the_selected_axes_and_only_those() {
    let plain = project("");
    let scoped = project("[[scope]]\npaths = [\"src/**\"]\naxes = [\"security\"]\n");
    let cases: [(&tempfile::TempDir, &[&str], &str, &[&str]); 6] = [
        // The test-only axis asks nothing of a file with no tests.
        (&plain, &[], "src/a.rs", &[CORRECTNESS, SECURITY]),
        (&plain, &[], "src/t.rs", &[CORRECTNESS, SECURITY, TESTING]),
        (&plain, &["--axes", "security"], "src/t.rs", &[SECURITY]),
        (&scoped, &[], "src/t.rs", &[SECURITY]),
        // --axes outranks the scope, as without the setting.
        (
            &scoped,
            &["--axes", "correctness"],
            "src/a.rs",
            &[CORRECTNESS],
        ),
        (
            &scoped,
            &["--axes", "default"],
            "src/t.rs",
            &[CORRECTNESS, SECURITY, TESTING],
        ),
    ];
    for (dir, args, file, expected) in cases {
        for mode in [&[][..], &["--deep"]] {
            let args = [args, mode].concat();
            let run = review(dir.path(), ON, &args, &[file]);
            assert_eq!(
                run.sent.len(),
                per_file(&args),
                "{args:?} {file}: {}",
                run.stderr
            );
            for req in run.sent.iter().filter(|r| !is_read(r)) {
                assert_eq!(lenses(req), expected, "{args:?} {file}");
            }
        }
    }
}

/// Lines 3 and 4 carry a critical finding each, the one named "performance",
/// the other "Testing Antipatterns".
#[test]
fn a_selected_axis_caps_the_severity_of_its_candidates_and_no_others() {
    let dir = project("");
    let severities = |args: &[&str], file: &str| {
        let run = review(dir.path(), ON, args, &[file]);
        let of = |line: u64| {
            let at: Vec<_> = run
                .findings()
                .into_iter()
                .filter(|f| f["line_start"] == line)
                .collect();
            assert_eq!(at.len(), 1, "{args:?} line {line}: {}", run.json);
            [
                &at[0]["severity"],
                &at[0]["clamped_from_severity"],
                &at[0]["originating_skill"],
            ]
            .map(|v| v.as_str().unwrap_or("-").to_string())
        };
        (of(3), of(4))
    };
    let kept = ["critical", "-", "-"].map(String::from);
    let performance = ["medium", "critical", "performance"].map(String::from);
    let testing = ["high", "critical", "testing-antipatterns"].map(String::from);
    for mode in [&[][..], &["--deep"]] {
        let audit = [&["--axes", "audit"], mode].concat();
        // Neither lens is selected: both findings are kept as they are.
        assert_eq!(severities(mode, "src/a.rs"), (kept.clone(), kept.clone()));
        assert_eq!(
            severities(&audit, "src/t.rs"),
            (performance.clone(), testing.clone())
        );
    }
}

/// Verdicts on earlier findings can raise a severity, but not past the axis's
/// ceiling.
#[test]
fn precedent_does_not_lift_a_finding_past_its_axis() {
    let dir = project("");
    for args in [
        &["--parallel", "1"][..],
        &["--parallel", "4"],
        &["--deep", "--parallel", "1"],
    ] {
        let severity = |axes: &str| {
            let home = tempfile::tempdir().unwrap();
            for n in 0..6 {
                support::quorum(home.path())
                    .args(["feedback", "--file", &format!("src/f{n}.rs")])
                    .args(["--finding", "Length recomputed on every call"])
                    .args(["--verdict", "tp", "--category", "logic"])
                    .args(["--reason", "fixed", "--provenance", "post_fix"])
                    .assert()
                    .success();
            }
            let args = [args, &["--axes", axes]].concat();
            let run = review_at_home(home, "staged_medium", dir.path(), ON, &args, &["src/a.rs"]);
            let findings = run.findings();
            let f = findings.iter().find(|f| f["line_start"] == 3).unwrap();
            f["severity"].as_str().unwrap().to_string()
        };
        // Not capped, the precedents do raise it.
        assert_eq!(severity("security"), "high", "{args:?}");
        assert_eq!(severity("performance"), "medium", "{args:?}");
    }
}

/// The rule findings are still there, and the model's finding about the same
/// defect is folded into the rule's, whatever lens it named; the others go
/// through grounding.
#[test]
fn rule_findings_stay_and_absorb_their_duplicates() {
    let dir = project("");
    for (parallel, files) in [("1", &["src/a.rs"][..]), ("4", &["src/a.rs", "src/c.rs"])] {
        let run = review(dir.path(), ON, &["--parallel", parallel], files);
        for file in run.json.as_array().unwrap() {
            let Some(findings) = file["findings"].as_array() else {
                continue;
            };
            let line2: Vec<_> = findings.iter().filter(|f| f["line_start"] == 2).collect();
            assert_eq!(line2.len(), 1, "{parallel}: {line2:#?}");
            let rule = line2[0]["rule_id"].as_str().unwrap_or_default();
            assert!(rule.ends_with("ignored-io-result"), "{line2:#?}");
            assert_eq!(line2[0]["folded"].as_array().map(Vec::len), Some(1));
            let model = findings.iter().find(|f| f["line_start"] == 4);
            assert!(model.unwrap()["grounding_status"].is_string(), "{model:?}");
        }
        assert_eq!(
            run.json
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["findings"].is_array())
                .count(),
            files.len()
        );
    }
}

/// A scope that leaves a file nothing to ask sends nothing on
/// either path, and the run says so; the other file is reviewed.
#[test]
fn a_file_a_scope_leaves_no_axes_is_not_sent_and_is_reported() {
    for axes in ["[]", "[\"testing-antipatterns\"]"] {
        let dir = project(&format!(
            "[[scope]]\npaths = [\"src/a.rs\"]\naxes = {axes}\n"
        ));
        for mode in [&[][..], &["--deep"]] {
            for (parallel, files, requests) in [
                ("1", &["src/a.rs"][..], 0),
                ("4", &["src/a.rs", "src/c.rs"], per_file(mode)),
            ] {
                let args = [&["--parallel", parallel], mode].concat();
                let run = review(dir.path(), ON, &args, files);
                assert_eq!(run.sent.len(), requests, "{axes} {args:?}: {}", run.stderr);
                for req in &run.sent {
                    assert!(message(req, "system").contains("src/c.rs`"));
                }
                let excluded = &run.incomplete()["scope_excluded"];
                assert_eq!(excluded.as_array().map(Vec::len), Some(1), "{excluded}");
                assert!(excluded[0].as_str().unwrap().ends_with("src/a.rs"));
                // The rules still ran.
                assert!(run.findings().iter().any(|f| f["rule_id"].is_string()));
            }
        }
    }
}

/// `--axes` can select only an axis that has nothing to ask of the file.
/// That is no request, as without the setting, and no scope's doing.
#[test]
fn only_a_test_axis_on_a_file_with_no_tests_sends_nothing() {
    let dir = project("");
    for mode in [&[][..], &["--deep"]] {
        let args = [&["--axes", "testing-antipatterns"], mode].concat();
        let run = review(dir.path(), ON, &args, &["src/a.rs"]);
        assert!(run.sent.is_empty(), "{args:?}: {:?}", run.sent);
        assert!(!run.stderr.contains("review.toml"), "{}", run.stderr);
    }
}

/// A failed request at either stage is a failed file on both paths: exit 3,
/// the file named, the provider's reason said once, the tokens logged. The
/// rule findings are kept, as when an axis fails.
#[test]
fn a_failed_request_fails_the_file_and_its_tokens_are_counted() {
    let dir = project("");
    for (cassette, requests) in [
        ("malformed_response", 1),
        ("truncated_response", 1),
        // The candidates can be read, the verdicts cannot.
        ("staged_verify_unreadable", 2),
    ] {
        for (parallel, files) in [("1", &["src/a.rs"][..]), ("4", &["src/a.rs", "src/c.rs"])] {
            let args = ["--parallel", parallel];
            let run = review_off(cassette, dir.path(), ON, &args, files);
            assert_eq!(run.code, Some(3), "{cassette}: {}", run.stderr);
            assert_eq!(run.sent.len(), requests * files.len(), "{cassette}");
            let incomplete = run.incomplete();
            let failed = incomplete["files_failed"].as_array().unwrap();
            assert_eq!(failed.len(), files.len(), "{failed:?}");
            for (file, label) in files.iter().zip(failed) {
                let label = label.as_str().unwrap();
                assert!(
                    label.contains(file) && label.contains("staged review failed ("),
                    "{label}"
                );
            }
            assert_eq!(
                run.stderr.matches("Error: staged review of ").count(),
                files.len(),
                "{}",
                run.stderr
            );
            assert!(run.findings().iter().any(|f| f["rule_id"].is_string()));
            let logged: i64 = rusqlite::Connection::open(run.home.path().join(".quorum/quorum.db"))
                .unwrap()
                .query_row("SELECT tokens_in FROM reviews", [], |r| r.get(0))
                .unwrap();
            assert!(logged > 0, "{cassette}");
            if cassette == "staged_verify_unreadable" {
                assert_eq!(logged, 412 * run.sent.len() as i64, "both requests");
            }
        }
    }
}

/// The trust boundary holds when `--axes` bypasses the scopes: they still
/// keep other files out of the lookups.
#[test]
fn a_deep_lookup_of_an_excluded_file_is_refused_with_axes_too() {
    let dir = project("[[scope]]\npaths = [\"fixtures/**\"]\naxes = []\n");
    let args = ["--deep", "--axes", "security"];
    let run = review_off("staged_deep", dir.path(), ON, &args, &["src/a.rs"]);
    assert_eq!(run.sent.len(), 3, "{}", run.stderr);
    let verify = message(&run.sent[2], "user");
    assert!(verify.contains("is kept from the model by"), "{verify}");
    for req in &run.sent {
        let shown = message(req, "user");
        assert!(!shown.contains("planted_helper()"), "{shown}");
    }
}

/// Unset, empty or `0`: a request per axis, each with the axis's prompt, and
/// `--axes` with `--deep` is still refused.
#[test]
fn off_the_axes_are_requests_of_their_own() {
    let dir = project("");
    for env in [&[][..], &[(SETTING, "")], &[(SETTING, "0")]] {
        let run = review(dir.path(), env, &[], &["src/t.rs"]);
        assert_eq!(run.sent.len(), 3, "{env:?}: {}", run.stderr);
        for req in &run.sent {
            assert!(req.to_string().contains("<skill_instructions>"));
        }
        assert!(!run.stderr.contains(SETTING), "{}", run.stderr);

        let run = review(
            dir.path(),
            env,
            &["--deep", "--axes", "security"],
            &["src/a.rs"],
        );
        assert_eq!(run.code, Some(3), "{}", run.stderr);
        assert!(run.stderr.contains("not supported with --deep"));
    }
}

/// Where the stages cannot stand in, the requests are the ones sent without
/// the setting, and one stderr note says it did not apply.
#[test]
fn where_the_setting_cannot_apply_the_run_says_so_once() {
    let dir = project("");
    for args in [
        &["--ensemble", "--model", "m1,m2"][..],
        &["--ensemble", "--deep"],
        // Contradicts the stages, which do not run here.
        &["--ensemble", "--deep", "--deep-single-pass"],
        &["--model", "m1,m2"],
        &["--mode", "plan"],
        &["--mode", "docs", "--axes", "security"],
    ] {
        let off = review(dir.path(), &[], args, &["src/a.rs"]);
        let on = review(dir.path(), ON, args, &["src/a.rs"]);
        assert!(!off.sent.is_empty(), "{args:?}: {}", off.stderr);
        assert_eq!(off.requests(), on.requests(), "{args:?}");
        assert_eq!(
            on.stderr.matches(SETTING).count(),
            1,
            "{args:?}: {}",
            on.stderr
        );
        assert!(!off.stderr.contains(SETTING), "{args:?}: {}", off.stderr);
    }
    // No daemon is listening: the note comes before the attempt.
    let run = review(
        dir.path(),
        ON,
        &["--daemon", "--daemon-port", "1"],
        &["src/a.rs"],
    );
    assert_eq!(run.stderr.matches(SETTING).count(), 1, "{}", run.stderr);
}

/// A value that is neither on nor off is exit 3 on every review, and so is a
/// model the stages' requests cannot reach.
#[test]
fn a_typo_or_a_model_the_stages_cannot_use_is_exit_3_before_any_request() {
    let dir = project("");
    let typo: &[(&str, &str)] = &[(SETTING, "yes")];
    for (env, args, says) in [
        (typo, &[][..], "QUORUM_STAGED=\"yes\""),
        (typo, &["--mode", "plan"], "QUORUM_STAGED=\"yes\""),
        (typo, &["--daemon"], "QUORUM_STAGED=\"yes\""),
        (
            ON,
            &["--model", "gpt-5-codex"],
            "QUORUM_STAGED=1 cannot use model 'gpt-5-codex'",
        ),
    ] {
        let run = review(dir.path(), env, args, &["src/a.rs"]);
        assert_eq!(run.code, Some(3), "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains(says), "{args:?}: {}", run.stderr);
        assert!(run.sent.is_empty(), "{args:?}: {:?}", run.sent);
    }
}
