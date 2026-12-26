//! #838: `--deep` findings go through the same feedback calibration as the
//! axes route's (`pipeline::finish_integrated_findings`). A deployed
//! `real_score` that puts the cassette's finding below its threshold must
//! dispute it on both routes, sequential and parallel; with no model the
//! same finding survives (the control). Before #838 the agent's findings
//! were grounded but never scored, so P(real) never disputed them.
//!
//! #973 narrows that: a finding the verify turn confirmed is scored and
//! traced, but not disputed. A `--deep` run without a verify turn gives no
//! verdict, so its findings are disputed like the axes'.
mod support;

const TITLE: &str = "unwrap() on a fallible parse can panic";

/// Line 2 is what the cassette's finding cites: an `expect` with a real
/// message, so no local-AST rule flags the line and folds the model's
/// finding into its own (#829). See `tests/axes_calibration.rs`.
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

/// A deployed model whose `real_score` scores a model finding on a `.rs`
/// file at sigmoid(1 - 6) ~ 0.007, below its 0.5 threshold. The features
/// are the ones `real_score::input_from_finding` builds from the finding,
/// so both routes must hand the calibrator the same source and extension.
fn deploy_real_score(home: &std::path::Path) {
    let q = home.join(".quorum");
    std::fs::create_dir_all(&q).unwrap();
    let model = r#"word_lor = {}
family_fp_rate = {}
language_fp_rate = {}
[meta]
computed_at = "2026-12-01"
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
"srcxext=llm.rs" = -6.0
"#;
    std::fs::write(q.join("calibrator_model.toml"), model).unwrap();
}

/// How many of the cassette's findings the review kept, and the calibrator
/// traces it wrote for them.
fn review(
    home: &std::path::Path,
    route: &[&str],
    parallel: &str,
    files: &[std::path::PathBuf],
) -> (usize, Vec<serde_json::Value>) {
    let (out, _sent) = support::with_cassette(home, "deep_unwrap_candidates", |mut cmd| {
        cmd.args(["review", "--json", "--skip-context7"])
            .args(route)
            .args(["--parallel", parallel])
            .args(files)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // 0 clean, 1 warnings, 2 critical; 3 is a tool error, and "no
    // findings" from a failed run would prove nothing.
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "{route:?}: review failed: {stderr}"
    );
    assert!(stderr.contains("Reviewed 2 file(s)"), "{route:?}: {stderr}");
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"));
    let kept = v
        .as_array()
        .unwrap_or_else(|| panic!("expected per-file array: {stdout}"))
        .iter()
        .filter(|e| e.get("file").is_some())
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["title"] == TITLE)
        .count();
    let traces = std::fs::read_to_string(home.join(".quorum/calibrator_traces.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|t| t["finding_title"] == TITLE)
        .collect();
    (kept, traces)
}

#[test]
fn real_score_disputes_deep_findings_as_it_does_axes_findings() {
    let routes: [&[&str]; 2] = [
        &["--axes", "correctness"],
        &["--deep", "--deep-single-pass"],
    ];
    for route in routes {
        for parallel in ["1", "4"] {
            let tmp = tempfile::tempdir().unwrap();
            let files = subjects(tmp.path());

            let control = tempfile::tempdir().unwrap();
            let (kept, _) = review(control.path(), route, parallel, &files);
            assert_eq!(kept, 2, "control, {route:?} --parallel {parallel}");

            let home = tempfile::tempdir().unwrap();
            deploy_real_score(home.path());
            let (kept, traces) = review(home.path(), route, parallel, &files);
            assert_eq!(
                kept, 0,
                "P(real) below threshold not disputed, {route:?} --parallel {parallel}"
            );
            assert_eq!(
                traces.len(),
                2,
                "{route:?} --parallel {parallel}: {traces:?}"
            );
            for t in &traces {
                assert_eq!(
                    t["action"], "disputed",
                    "{route:?} --parallel {parallel}: {t}"
                );
                let p = t["real_p"]
                    .as_f64()
                    .unwrap_or_else(|| panic!("no real_p: {t}"));
                assert!(p < 0.01, "{route:?} --parallel {parallel}: real_p {p}");
            }
        }
    }
}

/// #973: the same finding, the same model and the same score, but the verify
/// turn confirmed it.
#[test]
fn a_finding_the_verify_turn_confirmed_is_scored_but_kept() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());
        let home = tempfile::tempdir().unwrap();
        deploy_real_score(home.path());
        let (kept, traces) = review(home.path(), &["--deep"], parallel, &files);
        assert_eq!(
            kept, 2,
            "--parallel {parallel}: a confirmed finding was removed"
        );
        assert_eq!(traces.len(), 2, "--parallel {parallel}: {traces:?}");
        for t in &traces {
            assert!(t["action"].is_null(), "--parallel {parallel}: {t}");
            let p = t["real_p"]
                .as_f64()
                .unwrap_or_else(|| panic!("no real_p: {t}"));
            assert!(p < 0.01, "--parallel {parallel}: real_p {p}");
        }
    }
}
