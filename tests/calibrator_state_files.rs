//! #757: a damaged calibrator state file fails the run instead of quietly
//! switching calibration off. NotFound still means "not calibrated".
mod support;

use std::path::Path;

/// A file with nothing for the AST rules to flag, so an AST-only review of it
/// exits 0 when the calibrator files are fine.
fn clean_file(dir: &Path) -> std::path::PathBuf {
    let f = dir.join("clean.py");
    std::fs::write(&f, "X = 1\n").unwrap();
    f
}

fn review(qhome: &Path, file: &Path) -> std::process::Output {
    support::quorum_with_quorum_home(qhome)
        .args(["review", "--json"])
        .arg(file)
        .output()
        .unwrap()
}

fn assert_fails_naming(out: &std::process::Output, file_name: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(
        stderr.contains(file_name),
        "stderr must name {file_name}: {stderr}"
    );
    assert!(
        stderr.contains("quorum calibrate"),
        "stderr must say how to get out: {stderr}"
    );
}

#[test]
fn invalid_calibrator_model_fails_review_with_exit_3_naming_the_file() {
    let qhome = tempfile::tempdir().unwrap();
    std::fs::write(
        qhome.path().join("calibrator_model.toml"),
        "not = [valid toml",
    )
    .unwrap();
    let src = tempfile::tempdir().unwrap();
    let out = review(qhome.path(), &clean_file(src.path()));
    assert_fails_naming(&out, "calibrator_model.toml");
}

/// #813: a model that parses but whose `real_score.threshold` is out of
/// range would dispute every non-security finding; review refuses it.
#[test]
fn out_of_range_real_score_threshold_fails_review_with_exit_3_naming_file_and_field() {
    let qhome = tempfile::tempdir().unwrap();
    std::fs::write(
        qhome.path().join("calibrator_model.toml"),
        r#"
[meta]
computed_at = "2026-01-01T00:00:00Z"
feedback_count = 50
global_fp_rate = 0.25

[weights]
score = 0.5
word_lor = 1.5
family_fp_inv = 1.0
language_fp_inv = 0.5

[word_lor]

[family_fp_rate]

[language_fp_rate]

[real_score]
computed_at = "2026-01-01T00:00:00Z"
n_samples = 100
n_false = 20
intercept = 0.0
threshold = 2.0

[real_score.weights]
"#,
    )
    .unwrap();
    let src = tempfile::tempdir().unwrap();
    let out = review(qhome.path(), &clean_file(src.path()));
    assert_fails_naming(&out, "calibrator_model.toml");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("real_score.threshold"),
        "stderr must name the field: {stderr}"
    );
}

#[test]
fn invalid_calibrator_thresholds_fails_review_with_exit_3_naming_the_file() {
    let qhome = tempfile::tempdir().unwrap();
    std::fs::write(
        qhome.path().join("calibrator_thresholds.toml"),
        "[suppress\nthreshold = 0.3",
    )
    .unwrap();
    let src = tempfile::tempdir().unwrap();
    let out = review(qhome.path(), &clean_file(src.path()));
    assert_fails_naming(&out, "calibrator_thresholds.toml");
}

#[test]
fn absent_calibrator_files_review_as_before() {
    let qhome = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let out = review(qhome.path(), &clean_file(src.path()));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("calibrator_"), "stderr: {stderr}");
}

/// Where a user lands after deleting a damaged model as the load error tells
/// them to: composite thresholds with no model to score against. Not an
/// error (it is the recovery path), but announced on stderr, not just traced.
#[test]
fn composite_thresholds_without_a_model_are_announced_on_stderr() {
    let qhome = tempfile::tempdir().unwrap();
    std::fs::write(
        qhome.path().join("calibrator_thresholds.toml"),
        "composite_model = true\n\n[suppress]\nprecision_target = 0.9\nthreshold = -1.0\n\n\
         [boost]\nprecision_target = 0.9\nthreshold = 2.0\n",
    )
    .unwrap();
    let src = tempfile::tempdir().unwrap();
    let out = review(qhome.path(), &clean_file(src.path()));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    for needle in [
        "calibrator_thresholds.toml",
        "calibrator_model.toml",
        "quorum calibrate",
    ] {
        assert!(
            stderr.contains(needle),
            "stderr must mention {needle}: {stderr}"
        );
    }
}

#[test]
fn calibrate_fails_on_a_damaged_deployed_model_and_leaves_it_alone() {
    let qhome = tempfile::tempdir().unwrap();
    let model = qhome.path().join("calibrator_model.toml");
    std::fs::write(&model, "not = [valid toml").unwrap();
    let out = support::quorum_with_quorum_home(qhome.path())
        .arg("calibrate")
        .output()
        .unwrap();
    assert_fails_naming(&out, "calibrator_model.toml");
    assert_eq!(
        std::fs::read_to_string(&model).unwrap(),
        "not = [valid toml"
    );
}
