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
    // Traces that join the feedback, so calibrate computes fresh rate maps.
    // One trace per distinct finding (duplicates are skipped as ambiguous).
    let traces: String = [
        ("noisy-rule: flagged", "src/a.py", "maintainability"),
        ("Unchecked index", "src/b.rs", "correctness"),
    ]
    .iter()
    .map(|(title, file, cat)| {
        serde_json::json!({"finding_title": title, "file_path": file,
            "finding_category": cat, "tp_weight": 0.0, "fp_weight": 1.0,
            "wontfix_weight": 0.0, "full_suppress_weight": 1.0, "soft_fp_weight": 0.0,
            "matched_precedents": [], "action": null,
            "input_severity": "medium", "output_severity": "medium"})
        .to_string()
            + "\n"
    })
    .collect();
    std::fs::write(dir.path().join("calibrator_traces.jsonl"), traces).unwrap();
    // The deployed model's logistic (today's deciding score) must survive a
    // recalibration, or the week-end comparison loses its shadow.
    std::fs::write(
        dir.path().join("calibrator_model.toml"),
        r#"word_lor = { sentinel = 1.5 }
family_fp_rate = {}
language_fp_rate = {}
category_fp_rate_map = { sentinel = 0.123 }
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

    // No joined traces, so no thresholds: the deployed ones must survive.
    let thresholds = "[suppress]\nprecision_target = 0.95\nthreshold = 0.3\n";
    std::fs::write(dir.path().join("calibrator_thresholds.toml"), thresholds).unwrap();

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
    assert!(
        stderr.contains("Joined corpus:") && !stderr.contains("Joined corpus: 0 samples"),
        "traces did not join, so the map refresh is not exercised: {stderr}"
    );

    let text = std::fs::read_to_string(dir.path().join("calibrator_model.toml")).unwrap();
    let model: toml::Value = toml::from_str(&text).unwrap();
    let rs = &model["real_score"];
    assert_eq!(rs["n_samples"].as_integer(), Some(300), "{text}");
    let w = rs["weights"]["rule=noisy-rule"].as_float().unwrap();
    assert!(w < 0.0, "noisy rule should lower P(real): {w}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("calibrator_thresholds.toml")).unwrap(),
        thresholds,
        "deployed thresholds overwritten"
    );
    assert_eq!(
        model["logistic_model"]["computed_at"].as_str(),
        Some("2026-06-10"),
        "deployed logistic not carried over: {text}"
    );
    assert_eq!(
        model["word_lor"]["sentinel"].as_float(),
        Some(1.5),
        "the logistic's feature state was not carried with it: {text}"
    );
    assert_eq!(
        model["category_fp_rate_map"]["sentinel"].as_float(),
        Some(0.123),
        "rate maps refreshed under the carried logistic: {text}"
    );
}

/// A recalibration that cannot train (too few verdicts) keeps the deployed score.
#[test]
fn failed_retrain_keeps_deployed_real_score() {
    let dir = tempfile::tempdir().unwrap();
    let rows: String = (0..150)
        .map(|k| {
            format!(
                "{}\n",
                serde_json::json!({"file_path": "src/b.rs", "finding_title": "t",
                    "finding_category": "correctness", "verdict": if k % 2 == 0 { "tp" } else { "fp" },
                    "reason": "r", "model": "m", "timestamp": "2026-11-01T00:00:00Z", "provenance": "human"})
            )
        })
        .collect();
    std::fs::write(dir.path().join("feedback.jsonl"), rows).unwrap();
    std::fs::write(dir.path().join("calibrator_traces.jsonl"), "").unwrap();
    let deployed = r#"word_lor = {}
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
[real_score]
computed_at = "2026-12-01"
n_samples = 5000
n_false = 1500
intercept = 1.0
threshold = 0.5
[real_score.weights]
"rule=noisy-rule" = -3.0
"#;
    std::fs::write(dir.path().join("calibrator_model.toml"), deployed).unwrap();
    let out = support::quorum_with_quorum_home(dir.path())
        .arg("calibrate")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(dir.path().join("calibrator_model.toml")).unwrap();
    let model: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        model["real_score"]["computed_at"].as_str(),
        Some("2026-12-01"),
        "deployed real_score lost: {text}"
    );
}

/// A plain recalibration keeps a deployed decision stacker (fitting one
/// costs paid calls; dropping it silently would switch the feature off).
#[test]
fn recalibration_keeps_the_deployed_decision_stacker() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = String::new();
    for k in 0..150 {
        let ts = format!("2026-11-{:02}T00:00:00Z", k % 28 + 1);
        rows += &format!(
            "{}\n{}\n",
            serde_json::json!({"file_path": "src/a.py", "finding_title": "noisy-rule: flagged",
                "finding_category": "maintainability", "verdict": if k % 30 == 0 { "tp" } else { "fp" },
                "reason": "r", "model": null, "timestamp": ts, "provenance": "human"}),
            serde_json::json!({"file_path": "src/b.rs", "finding_title": "Unchecked index",
                "finding_category": "correctness", "verdict": if k % 10 == 0 { "fp" } else { "tp" },
                "reason": "r", "model": "m", "timestamp": ts, "provenance": "human"}),
        );
    }
    std::fs::write(dir.path().join("feedback.jsonl"), rows).unwrap();
    std::fs::write(dir.path().join("calibrator_traces.jsonl"), "").unwrap();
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
[real_score]
computed_at = "2026-12-01"
n_samples = 5000
n_false = 1500
intercept = 1.0
threshold = 0.5
[real_score.weights]
[real_score.decision]
model = "luna-test"
prompt_version = 2
n_samples = 400
w_real = 0.5
w_dec_real = 1.0
w_dec_act = 0.5
intercept = 0.0
threshold = 0.4
"#,
    )
    .unwrap();
    let out = support::quorum_with_quorum_home(dir.path())
        .arg("calibrate")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let text = std::fs::read_to_string(dir.path().join("calibrator_model.toml")).unwrap();
    let model: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        model["real_score"]["n_samples"].as_integer(),
        Some(300),
        "real_score retrained: {text}"
    );
    assert_eq!(
        model["real_score"]["decision"]["model"].as_str(),
        Some("luna-test"),
        "deployed stacker dropped: {text}"
    );
    assert!(stderr.contains("kept the decision stacker"), "{stderr}");
}

/// A deployed stacker fitted for another prompt version is dropped, not
/// carried forward: keeping it would fail every review until a refit that
/// may not fit (CodeRabbit on #755).
#[test]
fn recalibration_drops_a_stacker_for_another_prompt_version() {
    // 150 pairs retrain real_score; 40 pairs are too few, so the deployed
    // real_score (stale stacker inside) is carried forward (codex on #755).
    for pairs in [150, 40] {
        drops_stale_stacker(pairs);
    }
}

fn drops_stale_stacker(pairs: usize) {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = String::new();
    for k in 0..pairs {
        let ts = format!("2026-11-{:02}T00:00:00Z", k % 28 + 1);
        rows += &format!(
            "{}\n{}\n",
            serde_json::json!({"file_path": "src/a.py", "finding_title": "noisy-rule: flagged",
                "finding_category": "maintainability", "verdict": if k % 30 == 0 { "tp" } else { "fp" },
                "reason": "r", "model": null, "timestamp": ts, "provenance": "human"}),
            serde_json::json!({"file_path": "src/b.rs", "finding_title": "Unchecked index",
                "finding_category": "correctness", "verdict": if k % 10 == 0 { "fp" } else { "tp" },
                "reason": "r", "model": "m", "timestamp": ts, "provenance": "human"}),
        );
    }
    std::fs::write(dir.path().join("feedback.jsonl"), rows).unwrap();
    std::fs::write(dir.path().join("calibrator_traces.jsonl"), "").unwrap();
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
[real_score]
computed_at = "2026-12-01"
n_samples = 5000
n_false = 1500
intercept = 1.0
threshold = 0.5
[real_score.weights]
[real_score.decision]
model = "luna-test"
n_samples = 400
w_real = 0.5
w_decision = 1.0
intercept = 0.0
threshold = 0.4
"#,
    )
    .unwrap();
    let out = support::quorum_with_quorum_home(dir.path())
        .arg("calibrate")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let text = std::fs::read_to_string(dir.path().join("calibrator_model.toml")).unwrap();
    let model: toml::Value = toml::from_str(&text).unwrap();
    assert!(
        model["real_score"].get("decision").is_none(),
        "stale stacker kept: {text}"
    );
    assert!(stderr.contains("dropped the decision stacker"), "{stderr}");
}
