//! #693 (grounding half): findings from the skill axes, the default review
//! route, are checked against the source the same way the single-prompt
//! review checks its own. Before this only `review_file` called
//! `grounding::apply_grounding`, so an axis that cited a function the file
//! does not have, or a line past its end, reached the output with no
//! `grounding_status` at all.
//!
//! `grounding_mixed_findings.json` is a synthetic cassette (like
//! `malformed_response.json`): four findings, citing
//! - `other` at line 1, where it is not: verified only because the hydration
//!   context (callee signatures) names it, else `verified-elsewhere`;
//! - `parse_config`, which the file does not have;
//! - `other` at its own definition;
//! - lines past the end of the file.
//!
//! It also carries `candidates` and `verdicts` (each finding confirmed), so
//! `--deep`'s candidates and verify turns (#882) end with the same four.
//! The candidates name no `file`, so they belong to whichever file is under
//! review (the cassette answers for several).
mod support;

use std::collections::BTreeMap;

const SUBJECT: &str = "\
fn changed(text: &str) -> i32 {
    let n = text.parse::<i32>().unwrap();
    let m = n * 2;
    let k = m + 3;
    let j = k - 1;
    other(j)
}

fn other(n: i32) -> i32 {
    n + 1
}
";

const VIA_HYDRATION: &str = "`other` receives an unvalidated value";
const MISSING_SYMBOL: &str = "`parse_config` drops malformed entries";
const VERIFIED: &str = "`other` adds one without an overflow check";
const OUT_OF_RANGE: &str = "Integer overflow in the accumulator";
const TITLES: [&str; 4] = [VIA_HYDRATION, MISSING_SYMBOL, VERIFIED, OUT_OF_RANGE];

/// title -> (grounding_status, grounding_confidence), for one reviewed file.
type Grounding = BTreeMap<String, (serde_json::Value, serde_json::Value)>;

fn subjects(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    ["a.rs", "b.rs"]
        .iter()
        .map(|n| {
            let p = dir.join(n);
            std::fs::write(&p, SUBJECT).unwrap();
            p
        })
        .collect()
}

/// Run a review with `args` over `files` off the cassette (with `env` set)
/// and return the full JSON.
fn review(args: &[&str], env: &[(&str, &str)], files: &[std::path::PathBuf]) -> serde_json::Value {
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) =
        support::with_cassette(home.path(), "grounding_mixed_findings", |mut cmd| {
            cmd.envs(env.iter().copied())
                .args(["review", "--json", "--skip-context7"])
                .args(args)
                .args(files)
                .output()
                .unwrap()
        });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // 0 clean, 1 warnings, 2 critical; 3 is a tool error.
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "{args:?}: review failed: {stderr}"
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"))
}

/// Each reviewed file's grounding outcomes for the cassette's findings.
fn grounding(args: &[&str], files: &[std::path::PathBuf]) -> Vec<Grounding> {
    let v = review(args, &[], files);
    let per_file: Vec<Grounding> = v
        .as_array()
        .unwrap_or_else(|| panic!("expected per-file array: {v}"))
        .iter()
        .filter(|e| e.get("file").is_some())
        .map(|f| {
            f["findings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|f| TITLES.contains(&f["title"].as_str().unwrap_or("")))
                .map(|f| {
                    (
                        f["title"].as_str().unwrap().to_owned(),
                        (
                            f["grounding_status"].clone(),
                            f["grounding_confidence"].clone(),
                        ),
                    )
                })
                .collect()
        })
        .collect();
    assert_eq!(per_file.len(), files.len(), "{args:?}: {v}");
    per_file
}

/// What `grounding::apply_grounding` says about the cassette's findings.
/// `via_hydration` is the status of the finding that only the hydration
/// context verifies.
fn expected(via_hydration: (&str, f32)) -> Grounding {
    let row = |s: &str, c: f32| (serde_json::json!(s), serde_json::json!(c));
    BTreeMap::from([
        (
            VIA_HYDRATION.to_owned(),
            row(via_hydration.0, via_hydration.1),
        ),
        (MISSING_SYMBOL.to_owned(), row("symbol-not-found", 0.3)),
        (VERIFIED.to_owned(), row("verified", 1.0)),
        (OUT_OF_RANGE.to_owned(), row("line-out-of-range", 0.1)),
    ])
}

/// The single-prompt route (`--ensemble`) is the reference: it has always
/// grounded, against the file and its hydration context. The axes route,
/// sequential and parallel, must say the same about the same findings.
#[test]
fn axes_findings_are_grounded_like_single_prompt_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let files = subjects(tmp.path());

    let reference = grounding(&["--ensemble", "--model", "model-a,model-b"], &files);
    for file in &reference {
        assert_eq!(
            file,
            &expected(("verified", 1.0)),
            "single-prompt reference drifted"
        );
    }

    for parallel in ["1", "4"] {
        let axes = grounding(&["--axes", "correctness", "--parallel", parallel], &files);
        assert_eq!(axes, reference, "axes route, --parallel {parallel}");
    }
}

/// `--deep` findings come from the agent loop, not `review_file`, and went
/// unchecked the same way. The agent builds no hydration context, so a
/// symbol away from its cited line is only verified elsewhere.
#[test]
fn deep_findings_are_grounded() {
    let tmp = tempfile::tempdir().unwrap();
    let files = subjects(tmp.path());
    for parallel in ["1", "4"] {
        for file in grounding(&["--deep", "--parallel", parallel], &files) {
            assert_eq!(
                file,
                expected(("verified-elsewhere", 0.7)),
                "--deep, --parallel {parallel}"
            );
        }
    }
}

/// `QUORUM_DISABLE_AST_GROUNDING=1` turns grounding off on the axes route as
/// it does on the single-prompt one: no status at all.
#[test]
fn grounding_opt_out_applies_to_axes_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let files = subjects(tmp.path());
    let v = review(
        &["--axes", "correctness"],
        &[("QUORUM_DISABLE_AST_GROUNDING", "1")],
        &files,
    );
    let ours: Vec<_> = v
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| TITLES.contains(&f["title"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(ours.len(), 2 * TITLES.len(), "{v}");
    for f in ours {
        assert!(f.get("grounding_status").is_none(), "{f}");
    }
}
