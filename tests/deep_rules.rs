//! #974: `--deep` runs the file's local AST checks and ast-grep rules beside
//! the agent, as the axes route does. It ran the agent alone, so the
//! stronger mode dropped the deterministic checks without saying so.
//!
//! Needs `ast-grep` in PATH, like `tests/judge_failure.rs`.
mod support;

/// Line 2 is what both cassettes' finding cites, and no rule flags it.
/// Line 3 is a hit for the user rule below.
const SUBJECT: &str = "fn changed(text: &str) -> i32 {
    text.parse::<i32>().expect(\"a numeric argument\") + {
        qh_probe_marker()
    }
}
";

const MODEL_TITLE: &str = "unwrap() on a fallible parse can panic";

fn rule(pattern: &str, message: &str, metadata: &str) -> String {
    format!(
        "id: qh-probe\nlanguage: Rust\nseverity: warning\nmessage: \"{message}\"\n\
         rule:\n  pattern: {pattern}\nmetadata:\n{metadata}"
    )
}

/// `--deep --json` on two copies of the subject with one user rule: each
/// file's findings, and how many requests went to the judge.
fn deep(rule: &str, args: &[&str]) -> (Vec<Vec<serde_json::Value>>, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let files = ["a.rs", "b.rs"].map(|n| tmp.path().join(n));
    for f in &files {
        std::fs::write(f, SUBJECT).unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    let rules = home.path().join(".quorum/rules/rust");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("qh-probe.yml"), rule).unwrap();
    let (out, sent) = support::with_cassette_judge_status(
        home.path(),
        "deep_unwrap_candidates",
        200,
        "judge_tp_dual_shape",
        |mut cmd| {
            cmd.args(["review", "--deep", "--json", "--skip-context7"])
                .args(args)
                .args(&files)
                .output()
                .unwrap()
        },
    );
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "{args:?}: {stderr}"
    );
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"));
    let per_file: Vec<Vec<_>> = v
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e.get("file").is_some())
        .map(|f| f["findings"].as_array().cloned().unwrap_or_default())
        .collect();
    assert_eq!(per_file.len(), 2, "{args:?}: {v}");
    let judged = sent
        .iter()
        .filter(|r| r.to_string().contains("</findings_to_judge>"))
        .count();
    (per_file, judged)
}

fn is_probe(f: &serde_json::Value) -> bool {
    f["rule_id"]
        .as_str()
        .is_some_and(|r| r.ends_with("qh-probe"))
}

#[test]
fn deep_reports_rule_hits_beside_the_agents_findings() {
    if !support::require_ast_grep("no rule can fire") {
        return;
    }
    let rule = rule("qh_probe_marker()", "qh-probe fired", "  precision: high\n");
    for parallel in ["1", "4"] {
        let (files, _) = deep(&rule, &["--parallel", parallel]);
        for findings in files {
            assert_eq!(
                findings.iter().filter(|f| is_probe(f)).count(),
                1,
                "--parallel {parallel}: {findings:#?}"
            );
            assert_eq!(
                findings
                    .iter()
                    .filter(|f| f["title"] == MODEL_TITLE)
                    .count(),
                1,
                "--parallel {parallel}: {findings:#?}"
            );
        }
    }
}

/// #829's fold, for the agent: with and without the verify turn.
#[test]
fn a_rule_and_the_agent_on_one_defect_are_one_finding() {
    if !support::require_ast_grep("no rule can fire") {
        return;
    }
    let rule = rule(
        "$A.expect($B)",
        "unwrap() on a fallible parse can panic here",
        "  precision: high\n",
    );
    for parallel in ["1", "4"] {
        for extra in [&[][..], &["--deep-single-pass"]] {
            let args = [&["--parallel", parallel][..], extra].concat();
            for findings in deep(&rule, &args).0 {
                let line2: Vec<_> = findings.iter().filter(|f| f["line_start"] == 2).collect();
                assert_eq!(line2.len(), 1, "{args:?}: {findings:#?}");
                assert!(is_probe(line2[0]), "{args:?}: {findings:#?}");
                assert!(
                    line2[0]["evidence"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|e| e == "Also flagged by the --deep agent"),
                    "{args:?}: {findings:#?}"
                );
            }
        }
    }
}

/// A speculative rule is withheld without `--judge` and sent to it with.
#[test]
fn deep_honours_the_judge() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    let rule = rule(
        "qh_probe_marker()",
        "qh-probe fired",
        "  precision: speculative\n  judge: optional\n",
    );
    for parallel in ["1", "4"] {
        assert_eq!(deep(&rule, &["--parallel", parallel]).1, 0);
        assert_eq!(deep(&rule, &["--judge", "--parallel", parallel]).1, 2);
    }
}

/// An agent that fails is a failed file (exit 3), but the rule findings the
/// file already has are kept, as they are when an axis fails.
#[test]
fn rule_findings_survive_a_failed_agent() {
    if !support::require_ast_grep("no rule can fire") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let files = ["a.rs", "b.rs"].map(|n| tmp.path().join(n));
    for f in &files {
        std::fs::write(f, SUBJECT).unwrap();
    }
    for parallel in ["1", "4"] {
        let home = tempfile::tempdir().unwrap();
        let rules = home.path().join(".quorum/rules/rust");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("qh-probe.yml"),
            rule("qh_probe_marker()", "qh-probe fired", "  precision: high\n"),
        )
        .unwrap();
        let (out, _) = support::with_cassette_status(
            home.path(),
            400,
            "litellm_budget_exceeded",
            |mut cmd| {
                cmd.args(["review", "--deep", "--json", "--skip-context7"])
                    .args(["--parallel", parallel])
                    .args(&files)
                    .output()
                    .unwrap()
            },
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(3),
            "--parallel {parallel}: {stderr}"
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let entries = v.as_array().unwrap();
        let probes = entries
            .iter()
            .flat_map(|e| e["findings"].as_array().into_iter().flatten())
            .filter(|f| is_probe(f))
            .count();
        assert_eq!(probes, 2, "--parallel {parallel}: {v:#}");
        let failed = entries
            .iter()
            .find_map(|e| e["_meta"]["incomplete"]["files_failed"].as_array())
            .unwrap_or_else(|| panic!("--parallel {parallel}: {v:#}"));
        assert_eq!(failed.len(), 2, "--parallel {parallel}: {failed:?}");
    }
}
