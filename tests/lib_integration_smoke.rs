//! Smoke test proving the bin/lib hybrid split (PR0) actually exposes
//! internal types to integration tests.
//!
//! Without this test, we'd ship the lib half without proof it solves the
//! problem PR1's test plan needs solved (importing internal types like
//! `CalibratorConfig`, `Finding`, `CalibratorTraceEntry` from `tests/*.rs`).
//!
//! Keep minimal: one test, no logic — just type construction to prove the
//! `pub mod` exports compile and link from an integration-test build.

use quorum::calibrator::{CalibratorConfig, calibrate};
use quorum::calibrator_trace::CalibratorTraceEntry;
use quorum::finding::{Finding, Severity, Source};

#[test]
fn lib_exports_are_reachable_from_integration_tests() {
    // CalibratorConfig must be constructible (and used below).
    let cfg = CalibratorConfig::default();
    let _ = &cfg;

    // Finding must be constructible.
    let finding = Finding {
        id: quorum::finding::new_finding_ulid(),
        title: "smoke".into(),
        description: String::new(),
        severity: Severity::Low,
        category: "smoke".into(),
        source: Source::LocalAst,
        line_start: 1,
        line_end: 1,
        evidence: vec![],
        calibrator_action: None,
        similar_precedent: vec![],
        canonical_pattern: None,
        suggested_fix: None,
        based_on_excerpt: None,
        reasoning: None,
        llm_confidence: None,
        confidence: None,
        cited_lines: None,
        grounding_status: None,
        grounding_confidence: None,
        model_agreement: None,
        rule_id: None,
        judge_verdict: None,
        judge_confidence: None,
        precision_tier: None,
        in_diff: None,
        originating_skill: None,
        skill_version: None,
        manifest_sha256: None,
        prompt_family: None,
        skill_run_id: None,
        clamped_from_severity: None,
        verify_verdict: None,
        folded: vec![],
    };

    // calibrate(...) must be callable with no precedents — exercises the
    // public function signature integration tests will rely on.
    let result = calibrate(vec![finding], &[], &cfg, "");
    assert_eq!(result.findings.len(), 1);

    // CalibratorTraceEntry must be reachable as a public type so snapshot
    // tests can deserialize traces.jsonl into it.
    let _: Option<CalibratorTraceEntry> = None;
}
