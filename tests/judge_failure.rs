//! #801: a failed judge call is a failed part of the review, as a failed
//! axis cell is since #761. It used to be a `tracing::warn!` (hidden at the
//! default log level) and a `None`, so a review whose every judge call failed
//! could exit 0.
//!
//! Needs `ast-grep` in PATH: the judge only judges ast-grep rule hits.
//! Skipped with a note locally, a failure under CI.

mod support;

/// A user rule the judge is asked about. `judge: optional`, so without a
/// verdict the finding keeps its pre-judge disposition: shown.
const RULE: &str = "id: qh-probe\nlanguage: Rust\nseverity: warning\nmessage: \"qh-probe fired\"\n\
                    rule:\n  pattern: qh_probe_marker()\n\
                    metadata:\n  precision: speculative\n  judge: optional\n";

const SUBJECT: &str = "fn qh_probe_marker() {}\n\nfn main() {\n    qh_probe_marker();\n}\n";

#[test]
fn failed_judge_call_is_named_and_exits_3() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let subject = dir.path().join("subject.rs");
    std::fs::write(&subject, SUBJECT).unwrap();
    let home = tempfile::tempdir().unwrap();
    let quorum_home = tempfile::tempdir().unwrap();
    let rules = quorum_home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("qh-probe.yml"), RULE).unwrap();

    // The reviewer's axis succeeds; only the judge's request gets the
    // budget error, so an exit 3 here is the judge's alone.
    let (out, sent) = support::with_cassette_judge_status(
        home.path(),
        "judge_tp_dual_shape",
        400,
        "litellm_budget_exceeded",
        |mut cmd| {
            cmd.env("QUORUM_HOME", quorum_home.path())
                .arg("review")
                .arg("--json")
                .arg("--skip-context7")
                .arg("--judge")
                .arg("--axes")
                .arg("correctness")
                .arg(&subject)
                .output()
                .unwrap()
        },
    );
    let judged = sent
        .iter()
        .filter(|r| r.to_string().contains("</findings_to_judge>"))
        .count();
    assert_eq!(judged, 1, "one judge call for the one rule hit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert_eq!(
        out.status.code(),
        Some(3),
        "a failed judge call is a tool error (fail fast):\n{stderr}"
    );

    // Stderr names the judge and the kind, and carries the provider's
    // message once.
    let report = stderr
        .lines()
        .find(|l| l.contains("judge call(s) failed on"))
        .unwrap_or_else(|| panic!("no judge failure report on stderr:\n{stderr}"));
    assert!(
        report.contains("judge/") && report.contains("(provider_budget)"),
        "the report names the judge and the kind:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("Budget has been exceeded!").count(),
        1,
        "the provider's message is printed once:\n{stderr}"
    );
    let summary = stderr
        .lines()
        .find(|l| l.starts_with("Reviewed 1 file(s)"))
        .unwrap_or_else(|| panic!("no summary line:\n{stderr}"));
    assert!(
        summary.contains("judge call(s) failed (review incomplete)"),
        "{summary}"
    );

    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let incomplete = entries
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|e| e.get("_meta").and_then(|m| m.get("incomplete")).cloned())
        .unwrap_or_else(|| panic!("_meta.incomplete present when the judge failed: {stdout}"));
    let failed = incomplete["judge_failed"]
        .as_array()
        .unwrap_or_else(|| panic!("judge_failed listed: {incomplete}"));
    assert_eq!(failed.len(), 1, "{incomplete}");
    let label = failed[0].as_str().unwrap_or_default();
    assert!(
        label.contains("subject.rs")
            && label.contains("judge/")
            && label.contains("(provider_budget)"),
        "the JSON names the file, the judge and the kind: {label}"
    );
    assert!(
        !label.contains("Budget has been exceeded"),
        "the provider's message stays on stderr: {label}"
    );

    // No verdict arrived, so the optional rule's finding keeps its pre-judge
    // disposition: shown, neither approved nor rejected.
    assert!(
        stdout.contains("qh-probe"),
        "the unjudged optional finding is still reported: {stdout}"
    );
}
