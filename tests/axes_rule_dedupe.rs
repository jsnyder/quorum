//! #829: an axis finding about the defect a rule already flagged, on the
//! same lines, is folded into the rule finding instead of reaching the
//! output as a second finding. The axes route appended its integrated
//! findings to the rule and local-AST findings with no dedupe, so one
//! `fs::write` whose result is dropped was reported twice, once by
//! `ignored-io-result` and once by the correctness axis.
//!
//! `axis_agrees_with_rule.json` is a synthetic cassette (like
//! `grounding_mixed_findings.json`) with two axis findings:
//! - one on line 2, the line `ignored-io-result` matches, naming the same
//!   defect;
//! - one on line 4, which no rule matches.
mod support;

const SUBJECT: &str = "\
fn save(path: &std::path::Path, data: &str) -> usize {
    std::fs::write(path, data);
    let n = data.len();
    n * 2
}
";

const AGREEING_AXIS_TITLE: &str =
    "Result of fs::write is discarded, so a failed write goes unnoticed";
const OTHER_AXIS_TITLE: &str = "Multiplication can overflow on large inputs";

/// Each reviewed file's findings, off the cassette. Two files, because a
/// single file takes the sequential path whatever `--parallel` says.
fn findings_per_file(cassette: &str, subject: &str, parallel: &str) -> Vec<Vec<serde_json::Value>> {
    let tmp = tempfile::tempdir().unwrap();
    let files: Vec<_> = ["a.rs", "b.rs"]
        .iter()
        .map(|n| {
            let p = tmp.path().join(n);
            std::fs::write(&p, subject).unwrap();
            p
        })
        .collect();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), cassette, |mut cmd| {
        cmd.args(["review", "--json", "--skip-context7"])
            .args(["--axes", "correctness", "--parallel", parallel])
            .args(&files)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "--parallel {parallel}: review failed: {stderr}"
    );
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"));
    let per_file: Vec<Vec<serde_json::Value>> = v
        .as_array()
        .unwrap_or_else(|| panic!("expected per-file array: {v}"))
        .iter()
        .filter(|e| e.get("file").is_some())
        .map(|f| f["findings"].as_array().cloned().unwrap_or_default())
        .collect();
    assert_eq!(per_file.len(), files.len(), "--parallel {parallel}: {v}");
    per_file
}

fn on_line(findings: &[serde_json::Value], line: u64) -> Vec<&serde_json::Value> {
    findings
        .iter()
        .filter(|f| f["line_start"].as_u64() == Some(line))
        .collect()
}

#[test]
fn an_axis_agreeing_with_a_rule_on_the_same_line_is_one_finding_naming_both() {
    for parallel in ["1", "4"] {
        for all in findings_per_file("axis_agrees_with_rule", SUBJECT, parallel) {
            // Same line, same defect: one finding, the rule's, carrying the axis.
            let line2 = on_line(&all, 2);
            assert_eq!(line2.len(), 1, "--parallel {parallel}: line 2: {line2:#?}");
            let merged = line2[0];
            assert!(
                merged["rule_id"]
                    .as_str()
                    .is_some_and(|r| r.ends_with("ignored-io-result")),
                "--parallel {parallel}: the rule's anchor and id are kept: {merged:#}"
            );
            assert_eq!(merged["line_end"], 2, "--parallel {parallel}: {merged:#}");
            let evidence: Vec<&str> = merged["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e.as_str())
                .collect();
            assert!(
                evidence.contains(&"Also flagged by the correctness axis"),
                "--parallel {parallel}: the agreeing axis is recorded: {merged:#}"
            );
            let description = merged["description"].as_str().unwrap();
            assert!(
                description.contains("I/O `Result` discarded")
                    && description.contains("the disk is full"),
                "--parallel {parallel}: both descriptions survive: {description}"
            );
            // The axis said high; the rule said medium. The integrator keeps the max.
            assert_eq!(merged["severity"], "high", "--parallel {parallel}");
            assert_eq!(
                merged["suggested_fix"], "std::fs::write(path, data)?;",
                "--parallel {parallel}: the axis's fix fills the rule's empty one"
            );
            assert!(
                all.iter()
                    .all(|f| f["title"].as_str() != Some(AGREEING_AXIS_TITLE)),
                "--parallel {parallel}: the axis duplicate is gone: {all:#?}"
            );

            // Another line: the axis finding stands on its own.
            let line4 = on_line(&all, 4);
            assert_eq!(line4.len(), 1, "--parallel {parallel}: line 4: {line4:#?}");
            assert_eq!(line4[0]["title"], OTHER_AXIS_TITLE);
            assert!(
                line4[0]
                    .get("rule_id")
                    .is_none_or(serde_json::Value::is_null)
            );
            assert_eq!(all.len(), 2, "--parallel {parallel}: {all:#?}");
        }
    }
}

/// One pattern, three instances. `ignored-io-result` flags lines 2 and 3
/// (line 4 discards the result with `.ok()`, which it does not match); the
/// axis (`axis_pattern_instances.json`) flags lines 3 and 4. The axis
/// finding on line 3 folds into the rule finding on line 3, never the one on
/// line 2, and the one on line 4 stays a finding of its own.
const THREE_INSTANCES: &str = "\
fn save(a: &std::path::Path, b: &std::path::Path, c: &std::path::Path) {
    std::fs::write(a, \"x\");
    std::fs::write(b, \"y\");
    std::fs::write(c, \"z\").ok();
}
";

#[test]
fn an_axis_finding_folds_only_into_the_rule_finding_on_its_own_lines() {
    for parallel in ["1", "4"] {
        for all in findings_per_file("axis_pattern_instances", THREE_INSTANCES, parallel) {
            let ctx = format!("--parallel {parallel}: {all:#?}");
            let rule_on = |line: u64| {
                let hits: Vec<_> = on_line(&all, line)
                    .into_iter()
                    .filter(|f| {
                        f["rule_id"]
                            .as_str()
                            .is_some_and(|r| r.ends_with("ignored-io-result"))
                    })
                    .collect();
                assert_eq!(hits.len(), 1, "rule finding on line {line}: {ctx}");
                hits[0].clone()
            };
            let agreed = |f: &serde_json::Value| {
                f["evidence"].as_array().is_some_and(|e| {
                    e.iter()
                        .any(|v| v == "Also flagged by the correctness axis")
                })
            };
            assert!(
                !agreed(&rule_on(2)),
                "line 2 absorbed the line-3 axis finding: {ctx}"
            );
            assert!(
                agreed(&rule_on(3)),
                "line 3 did not absorb its axis finding: {ctx}"
            );

            let line4 = on_line(&all, 4);
            assert_eq!(line4.len(), 1, "line 4: {ctx}");
            assert_eq!(line4[0]["originating_skill"], "correctness", "{ctx}");
            assert_eq!(all.len(), 3, "{ctx}");
        }
    }
}
