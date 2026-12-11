//! #693: axes findings go through feedback calibration like pipeline
//! findings do. Recorded fp precedents for the cassette's finding must
//! suppress it on the sequential and the parallel axes paths; with no
//! feedback the same finding survives (the control).
mod support;

const TITLE: &str = "unwrap() on a fallible parse can panic";

fn llm_findings(home: &std::path::Path, files: &[std::path::PathBuf], parallel: &str) -> usize {
    let (out, _sent) = support::with_cassette(home, "rust_unwrap_finding", |mut cmd| {
        cmd.args([
            "review",
            "--json",
            "--skip-context7",
            "--axes",
            "correctness",
        ])
        .args(["--parallel", parallel])
        .args(files)
        .output()
        .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // 0 clean, 1 warnings, 2 critical; 3 is a tool error, and
    // "no findings" from a failed run would prove nothing.
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"));
    let files: Vec<_> = v
        .as_array()
        .unwrap_or_else(|| panic!("expected per-file array: {stdout}"))
        .iter()
        .filter(|e| e.get("file").is_some())
        .collect();
    // Files left with no findings are omitted from the JSON, so the summary
    // line is what proves both were reviewed.
    assert!(stderr.contains("Reviewed 2 file(s)"), "{stderr}");
    files
        .into_iter()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["title"] == TITLE)
        .count()
}

/// Line 2 is what the cassette's finding cites. It is an `expect` with a
/// real message, not the `.unwrap()` the title names: since #829 an axis
/// finding on a line a rule also flags (the local-AST unwrap rule) is folded
/// into the rule finding, and this file is about the axis finding's own
/// calibration.
fn subjects(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    ["a.rs", "b.rs"]
        .iter()
        .map(|n| {
            let p = dir.join(n);
            std::fs::write(
                &p,
                "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().expect(\"a numeric argument\")\n}\n",
            )
            .unwrap();
            p
        })
        .collect()
}

fn seed_precedents(home: &std::path::Path, files: &[std::path::PathBuf], verdict: &str) {
    let q = home.join(".quorum");
    std::fs::create_dir_all(&q).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let rows: String = files
        .iter()
        .flat_map(|f| std::iter::repeat_n(f, 4))
        .map(|f| {
            serde_json::json!({
                "file_path": f.to_string_lossy(), "finding_title": TITLE,
                "finding_category": "correctness", "verdict": verdict,
                "reason": "parse input is validated upstream", "model": "gpt-5.6",
                "timestamp": now, "provenance": "human",
            })
            .to_string()
                + "\n"
        })
        .collect();
    std::fs::write(q.join("feedback.jsonl"), rows).unwrap();
}

#[test]
fn fp_precedents_suppress_axes_findings_sequential_and_parallel() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());

        let control = tempfile::tempdir().unwrap();
        assert_eq!(
            llm_findings(control.path(), &files, parallel),
            2,
            "control, --parallel {parallel}"
        );

        let home = tempfile::tempdir().unwrap();
        seed_precedents(home.path(), &files, "fp");
        assert_eq!(
            llm_findings(home.path(), &files, parallel),
            0,
            "fp precedents ignored on the axes path, --parallel {parallel}"
        );
    }
}

/// Retained axes findings carry the calibrator's decision in their
/// confidence, scaled from the integrator's fused value (codex on #750).
#[test]
fn tp_precedents_confirm_axes_findings_and_scale_confidence() {
    let tmp = tempfile::tempdir().unwrap();
    let files = subjects(tmp.path());
    let home = tempfile::tempdir().unwrap();
    seed_precedents(home.path(), &files, "tp");
    let (out, _) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args([
            "review",
            "--json",
            "--skip-context7",
            "--axes",
            "correctness",
        ])
        .args(&files)
        .output()
        .unwrap()
    });
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let found: Vec<_> = v
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["title"] == TITLE)
        .collect();
    assert_eq!(found.len(), 2, "{v}");
    for f in found {
        assert_eq!(f["calibrator_action"], "confirmed", "{f}");
        // The cassette's 0.9, times the Confirmed factor 1.1.
        let c = f["confidence"].as_f64().unwrap();
        assert!(
            (c - 0.99).abs() < 1e-3,
            "confidence {c} not scaled by the decision"
        );
    }
}
