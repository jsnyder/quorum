//! #748: `quorum calibrate` trains the feedback-based score that decides
//! "disputed" and writes it to calibrator_model.toml.
mod support;

#[test]
fn calibrate_writes_real_score() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = String::new();
    for k in 0..150 {
        let noisy = if k % 30 == 0 { "tp" } else { "fp" };
        let llm = if k % 10 == 0 { "fp" } else { "tp" };
        let ts = format!("2026-11-{:02}T00:00:00Z", k % 28 + 1);
        rows += &format!(
            "{}\n{}\n",
            serde_json::json!({"file_path": "src/a.py", "finding_title": "noisy-rule: flagged",
                "finding_category": "maintainability", "verdict": noisy, "reason": "r",
                "model": null, "timestamp": ts, "provenance": "human"}),
            serde_json::json!({"file_path": "src/b.rs", "finding_title": "Unchecked index",
                "finding_category": "correctness", "verdict": llm, "reason": "r",
                "model": "gpt-6.1-terra", "timestamp": ts, "provenance": "human"}),
        );
    }
    std::fs::write(dir.path().join("feedback.jsonl"), rows).unwrap();
    std::fs::write(dir.path().join("calibrator_traces.jsonl"), "").unwrap();
    // The deployed model's logistic (today's deciding score) must survive a
    // recalibration, or the week-end comparison loses its shadow.
    std::fs::write(
        dir.path().join("calibrator_model.toml"),
        r#"word_lor = {}
family_fp_rate = {}
language_fp_rate = {}
[meta]
computed_at = "2026-06-10"
feedback_count = 1
global_fp_rate = 0.2
[weights]
score = 0.5
word_lor = 1.0
family_fp_inv = 1.0
language_fp_inv = 0.5
[logistic_model]
computed_at = "2026-06-10"
n_samples = 1000
n_fp = 200
selected_features = ["log1p_fp_weight"]
coefficients = [3.0]
intercept = 0.0
feature_means = [0.3]
feature_stddevs = [0.2]
suppress_threshold = 0.7
boost_threshold = 0.1
ap_score = 0.6
fp_recall_at_99_tp_recall = 0.3
baseline_ap = 0.15
"#,
    )
    .unwrap();

    let out = support::quorum_with_quorum_home(dir.path())
        .arg("calibrate")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("Real score: trained on 300 verdicts"),
        "{stderr}"
    );

    let text = std::fs::read_to_string(dir.path().join("calibrator_model.toml")).unwrap();
    let model: toml::Value = toml::from_str(&text).unwrap();
    let rs = &model["real_score"];
    assert_eq!(rs["n_samples"].as_integer(), Some(300), "{text}");
    let w = rs["weights"]["rule=noisy-rule"].as_float().unwrap();
    assert!(w < 0.0, "noisy rule should lower P(real): {w}");
    assert_eq!(
        model["logistic_model"]["computed_at"].as_str(),
        Some("2026-06-10"),
        "deployed logistic not carried over: {text}"
    );
}
