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

/// Review `SUBJECT` with `--judge`. The reviewer's axis always succeeds;
/// only the judge's request gets `judge_status` with `judge_cassette`, so an
/// exit 3 is the judge's alone. Returns the run and the judge request count.
fn review_with_judge_answer(
    judge_status: u16,
    judge_cassette: &str,
) -> (std::process::Output, usize) {
    let dir = tempfile::tempdir().unwrap();
    let subject = dir.path().join("subject.rs");
    std::fs::write(&subject, SUBJECT).unwrap();
    let home = tempfile::tempdir().unwrap();
    let quorum_home = tempfile::tempdir().unwrap();
    let rules = quorum_home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("qh-probe.yml"), RULE).unwrap();

    let (out, sent) = support::with_cassette_judge_status(
        home.path(),
        "judge_tp_dual_shape",
        judge_status,
        judge_cassette,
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
    (out, judged)
}

/// The `_meta.incomplete.judge_failed` labels of a `--json` run.
fn judge_failed_labels(stdout: &str) -> Vec<String> {
    let entries: serde_json::Value = serde_json::from_str(stdout).expect("json output");
    let incomplete = entries
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|e| e.get("_meta").and_then(|m| m.get("incomplete")).cloned())
        .unwrap_or_else(|| panic!("_meta.incomplete present when the judge failed: {stdout}"));
    incomplete["judge_failed"]
        .as_array()
        .unwrap_or_else(|| panic!("judge_failed listed: {incomplete}"))
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_owned())
        .collect()
}

/// #801, like #761 for an axis cell: an answer the judge's parser cannot
/// read is a failed judge call, not a quiet "no verdict".
#[test]
fn unparseable_judge_answer_is_named_and_exits_3() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    // The judge answers 200 with prose instead of a JSON array.
    let (out, judged) = review_with_judge_answer(200, "malformed_response");
    assert_eq!(judged, 1, "one judge call for the one rule hit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "an unparseable judge answer is a tool error (fail fast):\n{stderr}"
    );
    let report = stderr
        .lines()
        .find(|l| l.contains("judge call(s) failed on"))
        .unwrap_or_else(|| panic!("no judge failure report on stderr:\n{stderr}"));
    assert!(report.contains("(not_json)"), "names the kind:\n{stderr}");
    assert_eq!(
        stderr.matches("cannot produce findings").count(),
        1,
        "a redacted excerpt of the answer is printed once:\n{stderr}"
    );
    let labels = judge_failed_labels(&stdout);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(
        labels[0].contains("judge/") && labels[0].ends_with("(not_json)"),
        "{labels:?}"
    );
    assert!(
        stdout.contains("qh-probe"),
        "the unjudged optional finding keeps its pre-judge disposition: {stdout}"
    );
}

#[test]
fn failed_judge_call_is_named_and_exits_3() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    // Only the judge's request gets the budget error.
    let (out, judged) = review_with_judge_answer(400, "litellm_budget_exceeded");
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

    let failed = judge_failed_labels(&stdout);
    assert_eq!(failed.len(), 1, "{failed:?}");
    let label = failed[0].as_str();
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

/// A judge answer that parses but rules on fewer findings than it was asked
/// about (here `[]`, a synthetic cassette) left the rest unjudged in silence:
/// a required rule's finding was withheld and nothing said why. It is a
/// failed call, `incomplete`, naming how many were missing.
#[test]
fn judge_answer_missing_verdicts_is_named_and_exits_3() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    let (out, judged) = review_with_judge_answer(200, "judge_empty_verdicts");
    assert_eq!(judged, 1, "one judge call for the one rule hit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a judge answer that skips findings is a tool error:\n{stderr}"
    );
    assert!(
        stderr.contains("ruled on 0 of 1 finding(s)"),
        "says how many were missing:\n{stderr}"
    );
    let labels = judge_failed_labels(&stdout);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].ends_with("(incomplete)"), "{labels:?}");
    assert!(
        stdout.contains("qh-probe"),
        "the unjudged optional finding keeps its pre-judge disposition: {stdout}"
    );
}

/// serde quotes the offending value in its error, so a credential the model
/// echoed into a wrong-typed field (`confidence`, here; a synthetic cassette)
/// reached stderr through the error text even though the excerpt beside it
/// was redacted. The whole detail line is redacted now.
#[test]
fn wrong_schema_error_text_is_redacted_on_stderr() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    const SECRET: &str = "ghp_dddddddddddddddddddddddddddddddddddd";
    let (out, _judged) = review_with_judge_answer(200, "judge_wrong_type_secret");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("(wrong_schema)"), "{stderr}");
    assert!(
        !stderr.contains(SECRET) && !String::from_utf8_lossy(&out.stdout).contains(SECRET),
        "the echoed credential reached the output:\n{stderr}"
    );
    assert!(
        stderr.contains("REDACTED"),
        "nothing was redacted, so this test proved nothing:\n{stderr}"
    );
}
