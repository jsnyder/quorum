//! #748: the decision-model stacker was removed (maintainer decision,
//! 2026-12-10); P(real) alone decides "disputed". A `calibrator_model.toml`
//! written by an earlier release can still carry `[real_score.decision]`:
//! the review must load it, score with P(real) exactly as without the
//! section, make no `/decisions` call, and say once per run how to drop it.
mod support;

// `expect` with a real message on the cited line, not `.unwrap()`: since #829
// an axis finding on a line the local-AST unwrap rule flags is folded into
// the rule finding, and this file is about the axis finding.
const SUBJECT: &str =
    "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().expect(\"a numeric argument\")\n}\n";
const TITLE: &str = "unwrap() on a fallible parse can panic";
const NOTE: &str = "the decision stacker was removed in this version";

/// A deployed model as `quorum calibrate --decision-model` wrote it, with
/// P(real) = sigmoid(`intercept`) for every finding.
fn model(intercept: f64, with_stacker: bool) -> String {
    let mut m = format!(
        r#"word_lor = {{}}
family_fp_rate = {{}}
language_fp_rate = {{}}
[meta]
computed_at = "2026-12-09"
feedback_count = 1
global_fp_rate = 0.2
[weights]
score = 0.5
word_lor = 1.0
family_fp_inv = 1.0
language_fp_inv = 0.5
[real_score]
computed_at = "2026-12-09"
n_samples = 1000
n_false = 300
intercept = {intercept:.1}
threshold = 0.5
[real_score.weights]
"#
    );
    if with_stacker {
        // Weights that would have disputed everything had the stacker acted.
        m += r#"[real_score.decision]
model = "luna-test"
n_samples = 400
prompt_version = 2
w_real = 0.0
w_dec_real = 1.0
w_dec_act = 0.0
intercept = -10.0
threshold = 0.99
"#;
    }
    m
}

struct Run {
    code: Option<i32>,
    kept: usize,
    stderr: String,
    sent: Vec<serde_json::Value>,
}

/// Reviews two files with `--axes correctness` against the recorded
/// `rust_unwrap_finding` answer, with `model_toml` deployed and `env` set.
fn review(model_toml: &str, env: &[(&str, &str)]) -> Run {
    let tmp = tempfile::tempdir().unwrap();
    let files: Vec<_> = ["a.rs", "b.rs"]
        .iter()
        .map(|n| {
            let p = tmp.path().join(n);
            std::fs::write(&p, SUBJECT).unwrap();
            p
        })
        .collect();
    let home = tempfile::tempdir().unwrap();
    let q = home.path().join(".quorum");
    std::fs::create_dir_all(&q).unwrap();
    std::fs::write(q.join("calibrator_model.toml"), model_toml).unwrap();
    // Calibration runs only with some feedback present.
    std::fs::write(
        q.join("feedback.jsonl"),
        serde_json::json!({"file_path": "x.py", "finding_title": "Unrelated",
            "finding_category": "performance", "verdict": "tp", "reason": "r",
            "model": null, "timestamp": "2026-11-01T00:00:00Z", "provenance": "human"})
        .to_string()
            + "\n",
    )
    .unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args([
            "review",
            "--json",
            "--skip-context7",
            "--axes",
            "correctness",
        ])
        .args(&files)
        .envs(env.iter().copied())
        .output()
        .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"));
    let kept = v
        .as_array()
        .unwrap_or_else(|| panic!("expected per-file array: {stdout}"))
        .iter()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["title"] == TITLE)
        .count();
    assert!(stderr.contains("Reviewed 2 file(s)"), "{stderr}");
    Run {
        code: out.status.code(),
        kept,
        stderr,
        sent,
    }
}

/// The section is ignored: P(real) decides exactly as without it, at both
/// ends of the threshold, and nothing is asked of a decision model.
#[test]
fn a_model_with_the_removed_stacker_scores_by_p_real_alone() {
    for intercept in [3.0, -3.0] {
        let old = review(&model(intercept, true), &[]);
        let new = review(&model(intercept, false), &[]);
        // Both runs must complete: two failed runs (exit 3) would also agree
        // on the code and on zero findings (CodeRabbit on #819).
        assert!(matches!(old.code, Some(0..=2)), "{}", old.stderr);
        assert!(matches!(new.code, Some(0..=2)), "{}", new.stderr);
        assert_eq!(old.code, new.code, "exit changed:\n{}", old.stderr);
        assert_eq!(old.kept, new.kept, "findings changed:\n{}", old.stderr);
        // sigmoid(3) keeps both files' finding; sigmoid(-3) disputes them.
        let expected = if intercept > 0.0 { 2 } else { 0 };
        assert_eq!(
            old.kept, expected,
            "P(real) did not decide:\n{}",
            old.stderr
        );
        assert!(
            old.sent.iter().all(|b| b.get("questions").is_none()),
            "a decision call was made"
        );
    }
}

/// Not silent and not blocking: one note per run (two files reviewed),
/// naming the fix, and none for a model without the section.
#[test]
fn the_removed_stacker_is_announced_once_per_run() {
    let old = review(&model(3.0, true), &[]);
    assert!(matches!(old.code, Some(0..=2)), "{}", old.stderr);
    assert_eq!(old.stderr.matches(NOTE).count(), 1, "{}", old.stderr);
    assert!(
        old.stderr.contains("Run `quorum calibrate` to drop it"),
        "{}",
        old.stderr
    );
    let new = review(&model(3.0, false), &[]);
    assert_eq!(new.stderr.matches(NOTE).count(), 0, "{}", new.stderr);
}

/// With the calibrator off nothing reads the model's score, so the note
/// (which says how to fix the model file for calibration) is not printed
/// (CodeRabbit on #819).
#[test]
fn no_note_when_the_calibrator_is_disabled() {
    let off = review(&model(3.0, true), &[("QUORUM_DISABLE_CALIBRATOR", "1")]);
    assert!(matches!(off.code, Some(0..=2)), "{}", off.stderr);
    assert_eq!(off.stderr.matches(NOTE).count(), 0, "{}", off.stderr);
}
