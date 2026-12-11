//! A review whose skill axes failed must say so everywhere a consumer
//! looks: the summary line, the `_meta.incomplete` entry of `--json`, and
//! the exit code. Before, a fully failed review printed `[]` and "0
//! finding(s)" and CI read it as clean.

mod support;

#[test]
fn failed_axes_are_visible_in_summary_json_and_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join("subject.rs");
    std::fs::write(
        &subject,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();

    // The cassette answers every axis with prose instead of JSON.
    let (out, sent) = support::with_cassette(home.path(), "malformed_response", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness,security")
            .arg(&subject)
            .output()
            .unwrap()
    });
    assert_eq!(sent.len(), 2, "one call per axis");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("2 of 2 skill axes failed (review incomplete)"),
        "summary line must say the review is incomplete:\n{stderr}"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let incomplete = entries
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|e| e.get("_meta").and_then(|m| m.get("incomplete")).cloned())
        .expect("_meta.incomplete must be present when an axis failed");
    assert_eq!(incomplete["axes_failed"], 2, "{stdout}");
    assert_eq!(incomplete["axes_total"], 2, "{stdout}");
    let cells = incomplete["cells"].as_array().expect("cells listed");
    assert_eq!(cells.len(), 2);
    assert!(
        cells[0].as_str().unwrap_or("").contains("not_json"),
        "each cell names its failure class: {cells:?}"
    );

    // #761: exit 1 also means "warnings found", so a script could not tell a
    // review whose model calls failed from a successful one with findings.
    assert_eq!(
        out.status.code(),
        Some(3),
        "a failed axis is a tool error (fail fast), not warnings:\n{stderr}"
    );
}

/// The same file with a well-formed answer has no `_meta.incomplete` and
/// exits by its findings alone, so the entry means something when present.
#[test]
fn complete_review_carries_no_incomplete_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join("subject.rs");
    std::fs::write(
        &subject,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness,security")
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("\"incomplete\""), "{stdout}");
    assert!(!stderr.contains("review incomplete"));
    // An all-axes-ok run still exits by its findings: the unwrap finding is
    // a warning or worse, never a tool error.
    assert!(
        matches!(out.status.code(), Some(1 | 2)),
        "exit {:?}\n{stderr}",
        out.status.code()
    );
}

/// A response cut off by the output-token limit is logged and labelled as
/// `truncated`, not as a network error, through the real client.
#[test]
fn truncated_axes_are_labelled_truncated() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join("subject.rs");
    std::fs::write(
        &subject,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "truncated_response", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness,security")
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let cells = entries
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|e| {
            e.get("_meta")
                .and_then(|m| m.get("incomplete"))
                .and_then(|i| i.get("cells"))
                .cloned()
        })
        .expect("_meta.incomplete.cells present");
    assert!(
        cells
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c.as_str().unwrap().contains("(truncated)")),
        "every cell must be labelled truncated: {cells}"
    );
}

/// A hard error (an unreadable input) beside failed axes must not collapse
/// the JSON to a bare `[]`: `quorum report` would post it as clean.
#[test]
fn hard_error_run_still_reports_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join("subject.rs");
    std::fs::write(
        &subject,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    let missing = tmp.path().join("does-not-exist.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "malformed_response", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness,security")
            .arg(&subject)
            .arg(&missing)
            .output()
            .unwrap()
    });
    assert_eq!(
        out.status.code(),
        Some(3),
        "unreadable input is a tool error"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"incomplete\""),
        "the payload must still carry _meta.incomplete:\n{stdout}"
    );
}

/// #761: a provider budget cap (LiteLLM answers HTTP 400 with
/// `BudgetExceededError`) was labelled `network_error`, which says "re-run"
/// when the fix is "raise the budget". Stderr must name the axis, the kind,
/// and the provider's message; the run is a tool error. The cassette is
/// synthetic, shaped like LiteLLM's budget error body.
#[test]
fn provider_budget_cap_names_axis_kind_and_message() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join("subject.rs");
    std::fs::write(
        &subject,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::with_cassette_status(home.path(), 400, "litellm_budget_exceeded", |mut cmd| {
            cmd.arg("review")
                .arg("--json")
                .arg("--skip-context7")
                .arg("--axes")
                .arg("correctness")
                .arg(&subject)
                .output()
                .unwrap()
        });
    assert_eq!(sent.len(), 1, "a 400 is not retried");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");

    // The per-file report, not only the per-call line, carries the cause, so
    // it survives a stderr tail.
    let report = stderr
        .lines()
        .skip_while(|l| !l.contains("skill axes failed on"))
        .collect::<Vec<_>>()
        .join("\n");
    // The kind label on the axis, not merely "budget" somewhere: the
    // provider's own body says `budget_exceeded` whatever quorum calls it.
    assert!(
        report
            .lines()
            .next()
            .is_some_and(|l| l.contains("correctness/") && l.contains("(provider_budget)")),
        "the report names the axis and the kind:\n{stderr}"
    );
    assert!(
        report.contains("Budget has been exceeded! Current cost: 100.0213, Max budget: 100.0"),
        "the report carries the provider's message:\n{stderr}"
    );
    // One event, one line: the message is printed by the per-file report
    // only, not also by a per-call warning.
    assert_eq!(
        stderr.matches("Budget has been exceeded!").count(),
        1,
        "the provider's message is printed once:\n{stderr}"
    );
    // Every model call failed: that is not an AST-only review.
    let summary = stderr
        .lines()
        .find(|l| l.starts_with("Reviewed 1 file(s)"))
        .unwrap_or_else(|| panic!("no summary line:\n{stderr}"));
    assert!(
        summary.contains("model calls failed") && !summary.contains("AST-only"),
        "{summary}"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let cells = entries
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|e| {
            e.get("_meta")
                .and_then(|m| m.get("incomplete"))
                .and_then(|i| i.get("cells"))
                .cloned()
        })
        .expect("_meta.incomplete.cells present");
    assert!(
        cells.to_string().contains("(provider_budget)"),
        "the JSON cell is labelled with the kind: {cells}"
    );
}

/// #865: an axis whose call succeeded but whose answer does not parse printed
/// only its class (`not_json`), so nothing said what the model returned. The
/// per-file report now carries a redacted, capped excerpt of the answer, as
/// the judge does (#801). The cassette is synthetic: prose with a
/// credential-shaped token in it, which must reach stderr redacted.
#[test]
fn unparseable_axis_answer_prints_a_redacted_excerpt() {
    const SECRET: &str = "ghp_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join("subject.rs");
    std::fs::write(
        &subject,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "axis_prose_with_secret", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness")
            .arg(&subject)
            .output()
            .unwrap()
    });
    assert_eq!(sent.len(), 1, "one call, not retried");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");

    let mut report = stderr
        .lines()
        .skip_while(|l| !l.contains("skill axes failed on"));
    let header = report
        .next()
        .unwrap_or_else(|| panic!("no per-file failure report:\n{stderr}"));
    assert!(
        header.contains("correctness/") && header.contains("(not_json)"),
        "the report names the axis and the class:\n{stderr}"
    );
    let detail = report.next().unwrap_or_default();
    assert!(
        detail.trim_start().starts_with("correctness/") && detail.contains("(not_json): "),
        "a detail line labelled with the cell follows the report:\n{stderr}"
    );
    assert!(
        detail.contains("I would rather describe the problem in prose"),
        "the detail line quotes what the model returned:\n{stderr}"
    );
    assert!(
        detail.contains("REDACTED"),
        "the excerpt goes through redaction:\n{stderr}"
    );
    assert!(
        !stderr.contains(SECRET),
        "a credential in the answer must not reach stderr:\n{stderr}"
    );

    // The excerpt is for a person reading stderr; the labels that reach
    // `_meta.incomplete` and the PR body stay the bare class.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("rather describe"), "{stdout}");
    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let cells = entries
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|e| {
            e.get("_meta")
                .and_then(|m| m.get("incomplete"))
                .and_then(|i| i.get("cells"))
                .cloned()
        })
        .expect("_meta.incomplete.cells present");
    let cell = cells[0].as_str().unwrap_or_default();
    assert!(cell.ends_with("(not_json)"), "{cells}");
}
