use crate::category::Category;
use serde::{Deserialize, Serialize};

/// Generate a fresh ULID for a Finding's `id`.
///
/// Used both as the FindingBuilder default and as the serde-default for
/// pre-rollout JSON dumps that lack the `id` field. ULID is monotonic-ish,
/// 26 chars in Crockford base32 — short enough to display in CLI output,
/// stable enough to dedup feedback against.
pub fn new_finding_ulid() -> String {
    ulid::Ulid::generate().to_string()
}

/// Collect the stable IDs of a slice of findings, in order.
///
/// Used at review-write time to populate `ReviewRecord.finding_ids` so
/// `feedback.jsonl` entries (`FeedbackEntry.finding_id`) can be joined
/// back to their originating review for per-finding precision math.
pub fn collect_finding_ids(findings: &[Finding]) -> Vec<String> {
    findings.iter().map(|f| f.id.clone()).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    /// The lowercase name, identical to the serde representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Low => "low",
            Severity::Medium => "medium",
            Severity::High => "high",
            Severity::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CalibratorAction {
    Confirmed,
    Disputed,
    Adjusted,
    Added,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrecisionTier {
    #[default]
    High,
    Medium,
    Speculative,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JudgeRequirement {
    Required,
    Optional,
    #[default]
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JudgeVerdict {
    Approved,
    Rejected,
    Uncertain,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    LocalAst,
    Linter(String),
    Llm(String),
}

impl Source {
    pub fn provider_name(&self) -> &str {
        match self {
            Source::LocalAst => "local-ast",
            Source::Linter(name) => name,
            Source::Llm(name) => name,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Source::LocalAst => "local-ast",
            Source::Linter(_) => "linter",
            Source::Llm(_) => "llm",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GroundingStatus {
    Verified,
    VerifiedElsewhere,
    SymbolNotFound,
    LineOutOfRange,
    NotChecked,
}

/// What `--deep`'s verify turn ruled on a kept finding (#896). Refuted
/// candidates are dropped, so there is no value for them. Findings from
/// every other route have none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyVerdict {
    Confirmed,
    Unconfirmed,
    /// The verify turn gave no verdict for the candidate (#902): the
    /// finding was built from the candidate, and nothing checked it. Not
    /// the model's `unconfirmed`, which is a verdict it gave.
    Unanswered,
}

/// What a review could not do. Carried in the `_meta` entry of `--json`
/// output and into the PR report so that a review whose skill axes failed
/// cannot masquerade as a clean one: a bare `[]` and a "No findings." are
/// what hid the parser regression for two months.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewIncomplete {
    /// Skill cells (axis x model x file) that produced no usable answer.
    pub axes_failed: usize,
    /// Skill cells attempted (a budget-capped cell counts: it was owed).
    pub axes_total: usize,
    /// One label per failed cell: `file: axis/model (class or reason)`.
    #[serde(default)]
    pub cells: Vec<String>,
    /// Files the repository's `.quorum/review.toml` kept from the model
    /// (#632). Not a failure, but the same kind of fact: something this
    /// review did not do, which a reader of the JSON or the PR must see.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_excluded: Vec<String>,
    /// Files whose review failed (#753, fail fast): `path: reason`. The run
    /// exits 3, and the JSON and the PR review name them, so a partial
    /// review cannot read as a complete one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_failed: Vec<String>,
    /// Judge calls that failed (#801): `file: judge/model (kind)`, labelled
    /// like `cells`. The findings they were to rule on keep their pre-judge
    /// disposition, so the review is not what `--judge` asked for: exit 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judge_failed: Vec<String>,
}

impl ReviewIncomplete {
    /// Anything a reader of the JSON or the PR must be told.
    pub fn reportable(&self) -> bool {
        self.axes_failed > 0
            || !self.scope_excluded.is_empty()
            || !self.files_failed.is_empty()
            || !self.judge_failed.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Stable per-finding identifier (ULID, 26 chars). Generated at build
    /// time so it's available for feedback recording, dedup, and reviews.jsonl
    /// linkage. `#[serde(default)]` mints a fresh ULID for legacy JSON
    /// dumps that pre-date this field.
    #[serde(default = "new_finding_ulid")]
    pub id: String,
    pub title: String,
    pub description: String,
    pub severity: Severity,
    pub category: Category,
    pub source: Source,
    pub line_start: u32,
    pub line_end: u32,
    pub evidence: Vec<String>,
    pub calibrator_action: Option<CalibratorAction>,
    pub similar_precedent: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_fix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub based_on_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_lines: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding_status: Option<GroundingStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding_confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_agreement: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_verdict: Option<JudgeVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision_tier: Option<PrecisionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_diff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub originating_skill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_run_id: Option<String>,
    /// The severity before a cap lowered it: an axis finding above its
    /// skill's ceiling, or an unconfirmed `--deep` finding above
    /// [`UNVERIFIED_SEVERITY_CAP`] (#896).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clamped_from_severity: Option<Severity>,
    /// `--deep`'s verify verdict (#896); `None` for every other finding.
    /// The structured form of the "Unconfirmed: " title label, which stays
    /// for now for consumers that read titles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_verdict: Option<VerifyVerdict>,
    /// Axis findings folded into this rule finding because they describe
    /// the same defect on its lines (#829), as they were before the fold.
    /// Kept whole so their producer stays structured: the review record
    /// writes each one's attribution, so a verdict still reaches the axis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded: Vec<Finding>,
}

/// An unverified finding is never shown above this (#896): measured on 232
/// labelled `--deep` findings, 31% of unconfirmed ones were a known defect
/// against 55% of confirmed ones, yet 22 of 94 came out `high`.
pub const UNVERIFIED_SEVERITY_CAP: Severity = Severity::Medium;

impl Finding {
    /// A `--deep` finding the verify turn did not confirm (it said
    /// `unconfirmed`, or gave no verdict, #902): shown in a lower tier by
    /// the human output and the PR review.
    pub fn is_unverified(&self) -> bool {
        matches!(
            self.verify_verdict,
            Some(VerifyVerdict::Unconfirmed | VerifyVerdict::Unanswered)
        )
    }

    /// Records `--deep`'s verify verdict; the one place it is set (#896).
    /// An unverified finding above [`UNVERIFIED_SEVERITY_CAP`] is lowered
    /// to it, and what it was goes in `clamped_from_severity`.
    pub fn set_verify_verdict(&mut self, verdict: VerifyVerdict) {
        self.verify_verdict = Some(verdict);
        if self.is_unverified() && self.severity > UNVERIFIED_SEVERITY_CAP {
            self.clamped_from_severity = Some(self.severity.clone());
            self.severity = UNVERIFIED_SEVERITY_CAP;
        }
    }

    /// Lowers the severity to `max` when it is above it. What it was goes in
    /// `clamped_from_severity`, unless an earlier cap already said.
    pub fn cap_severity(&mut self, max: &Severity) {
        if self.severity > *max {
            let from = std::mem::replace(&mut self.severity, max.clone());
            self.clamped_from_severity.get_or_insert(from);
        }
    }

    pub fn is_valid(&self) -> bool {
        self.line_start >= 1 && self.line_start <= self.line_end
    }

    pub fn normalize_line_range(&mut self) {
        self.line_start = self.line_start.max(1);
        self.line_end = self.line_end.max(1);
        if self.line_start > self.line_end {
            std::mem::swap(&mut self.line_start, &mut self.line_end);
        }
    }

    pub fn anchor_line(&self) -> u32 {
        self.cited_lines
            .map(|(start, _)| start)
            .unwrap_or(self.line_start)
            .max(1)
    }

    /// Confidence multiplier for the calibrator's decision.
    pub fn calibration_factor(&self) -> f32 {
        match self.calibrator_action {
            Some(CalibratorAction::Confirmed) => 1.1,
            Some(CalibratorAction::Disputed) => 0.6,
            Some(CalibratorAction::Adjusted) => 0.85,
            Some(CalibratorAction::Added) => 0.7,
            None => 1.0,
        }
    }

    /// Scale an already-fused confidence (the integrator's, on the axes
    /// route) by the calibrator's decision, without recomputing its base the
    /// way [`Self::compute_confidence`] does.
    pub fn apply_calibration_to_confidence(&mut self) {
        let factor = self.calibration_factor();
        if let Some(c) = self.confidence.as_mut() {
            *c = (*c * factor).clamp(0.0, 1.0);
        }
    }

    pub fn compute_confidence(&mut self) {
        let base = match (&self.source, &self.precision_tier) {
            (Source::LocalAst, Some(PrecisionTier::High)) | (Source::LocalAst, None) => 0.95,
            (Source::LocalAst, Some(PrecisionTier::Medium)) => 0.80,
            (Source::LocalAst, Some(PrecisionTier::Speculative)) => 0.50,
            (Source::Linter(_), Some(PrecisionTier::High)) | (Source::Linter(_), None) => 0.90,
            (Source::Linter(_), Some(PrecisionTier::Medium)) => 0.75,
            (Source::Linter(_), Some(PrecisionTier::Speculative)) => 0.45,
            (Source::Llm(_), _) => self
                .grounding_confidence
                .filter(|c| c.is_finite())
                .map(|c| c.clamp(0.0, 1.0))
                .unwrap_or_else(|| match self.grounding_status {
                    Some(GroundingStatus::Verified) => 0.90,
                    Some(GroundingStatus::VerifiedElsewhere) => 0.75,
                    Some(GroundingStatus::LineOutOfRange) => 0.30,
                    Some(GroundingStatus::SymbolNotFound) => 0.20,
                    Some(GroundingStatus::NotChecked) | None => 0.50,
                }),
        };
        let base = self
            .judge_confidence
            .filter(|c| c.is_finite())
            .map(|c| c.clamp(0.0, 1.0))
            .unwrap_or(base);
        let cal_factor = self.calibration_factor();
        let agreement_factor = match (&self.source, self.model_agreement) {
            (Source::Llm(_), Some(a)) if a.is_finite() => {
                let a = a.clamp(0.0, 1.0);
                0.85 + 0.30 * a
            }
            _ => 1.0,
        };
        self.confidence = Some((base * cal_factor * agreement_factor).clamp(0.0, 1.0));
    }

    pub fn severity_label(&self) -> &'static str {
        match self.severity {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
        }
    }
}

// Builder for `Finding` values.
//
// Previously gated behind `#[cfg(test)]`, but the bin/lib hybrid split made
// that unworkable: `#[cfg(test)]` is per-crate, so when `cargo test --bin
// quorum` builds the bin in test mode, the lib (where `Finding` now lives)
// is built in non-test mode and the gated builder is invisible to the bin's
// `#[cfg(test)]` modules. The builder is small, allocation-only, and adds
// negligible production binary size; keeping it always-on is the simplest
// fix.
pub struct FindingBuilder {
    inner: Finding,
}

impl Default for FindingBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl FindingBuilder {
    pub fn new() -> Self {
        Self {
            inner: Finding {
                id: new_finding_ulid(),
                title: "Test finding".into(),
                description: "Test description".into(),
                severity: Severity::Info,
                category: Category::Maintainability,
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
            },
        }
    }

    /// Override the auto-generated ULID. Use only when reconstructing a
    /// known finding (e.g. JSON re-parse, MCP round-trip); production code
    /// should let `new()` mint a fresh ULID. Empty strings are rejected
    /// because `id` is the join key for `collect_finding_ids` and
    /// `analytics::linkage_stats` — an empty id would collide with every
    /// other empty id and silently corrupt linkage.
    pub fn id(mut self, id: &str) -> Self {
        assert!(!id.is_empty(), "FindingBuilder::id: id must be non-empty");
        self.inner.id = id.into();
        self
    }

    pub fn title(mut self, t: &str) -> Self {
        self.inner.title = t.into();
        self
    }

    pub fn description(mut self, d: &str) -> Self {
        self.inner.description = d.into();
        self
    }

    pub fn severity(mut self, s: Severity) -> Self {
        self.inner.severity = s;
        self
    }

    pub fn category(mut self, c: Category) -> Self {
        self.inner.category = c;
        self
    }

    pub fn reasoning(mut self, r: &str) -> Self {
        self.inner.reasoning = Some(r.into());
        self
    }

    pub fn llm_confidence(mut self, c: f32) -> Self {
        self.inner.llm_confidence = Some(c);
        self
    }

    pub fn confidence(mut self, c: f32) -> Self {
        self.inner.confidence = Some(c);
        self
    }

    pub fn cited_lines(mut self, start: u32, end: u32) -> Self {
        self.inner.cited_lines = Some((start, end));
        self
    }

    pub fn source(mut self, s: Source) -> Self {
        self.inner.source = s;
        self
    }

    pub fn lines(mut self, start: u32, end: u32) -> Self {
        self.inner.line_start = start;
        self.inner.line_end = end;
        self
    }

    pub fn line_start(mut self, start: u32) -> Self {
        self.inner.line_start = start;
        self
    }

    pub fn line_end(mut self, end: u32) -> Self {
        self.inner.line_end = end;
        self
    }

    pub fn evidence(mut self, e: &str) -> Self {
        self.inner.evidence.push(e.into());
        self
    }

    pub fn calibrator_action(mut self, a: CalibratorAction) -> Self {
        self.inner.calibrator_action = Some(a);
        self
    }

    pub fn canonical_pattern(mut self, p: &str) -> Self {
        self.inner.canonical_pattern = Some(p.into());
        self
    }

    pub fn suggested_fix(mut self, s: &str) -> Self {
        self.inner.suggested_fix = Some(s.into());
        self
    }

    pub fn based_on_excerpt(mut self, s: &str) -> Self {
        self.inner.based_on_excerpt = Some(s.to_string());
        self
    }

    pub fn grounding_status(mut self, s: GroundingStatus) -> Self {
        self.inner.grounding_status = Some(s);
        self
    }

    pub fn grounding_confidence(mut self, c: f32) -> Self {
        self.inner.grounding_confidence = Some(c);
        self
    }

    pub fn model_agreement(mut self, a: f32) -> Self {
        self.inner.model_agreement = Some(a);
        self
    }

    pub fn precedent(mut self, p: &str) -> Self {
        self.inner.similar_precedent.push(p.into());
        self
    }

    pub fn rule_id(mut self, r: &str) -> Self {
        self.inner.rule_id = Some(r.into());
        self
    }

    pub fn originating_skill(mut self, s: &str) -> Self {
        self.inner.originating_skill = Some(s.into());
        self
    }

    pub fn skill_version(mut self, v: &str) -> Self {
        self.inner.skill_version = Some(v.into());
        self
    }

    pub fn manifest_sha256(mut self, h: &str) -> Self {
        self.inner.manifest_sha256 = Some(h.into());
        self
    }

    pub fn prompt_family(mut self, f: &str) -> Self {
        self.inner.prompt_family = Some(f.into());
        self
    }

    pub fn skill_run_id(mut self, id: &str) -> Self {
        self.inner.skill_run_id = Some(id.into());
        self
    }

    pub fn clamped_from_severity(mut self, s: Severity) -> Self {
        self.inner.clamped_from_severity = Some(s);
        self
    }

    pub fn build(self) -> Finding {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    /// `as_str` is the serde name, so a prompt that names a severity names it
    /// the way the parser reads it back.
    #[test]
    fn severity_as_str_matches_serde() {
        for s in [
            Severity::Info,
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ] {
            assert_eq!(
                serde_json::to_value(&s).unwrap(),
                serde_json::Value::from(s.as_str()),
                "{s:?}"
            );
        }
    }

    #[test]
    fn calibration_scales_a_fused_confidence() {
        let mut f = FindingBuilder::new().title("t").build();
        f.confidence = Some(0.99);
        f.apply_calibration_to_confidence();
        assert_eq!(f.confidence, Some(0.99), "no decision, no change");
        f.calibrator_action = Some(CalibratorAction::Disputed);
        f.apply_calibration_to_confidence();
        assert!(
            (f.confidence.unwrap() - 0.594).abs() < 1e-6,
            "{:?}",
            f.confidence
        );
        f.confidence = None;
        f.apply_calibration_to_confidence();
        assert_eq!(f.confidence, None);
    }

    use super::*;

    // -- ULID minting --

    /// Pins what the ulid 3 port claims to preserve: a fresh id is a real
    /// 26-char Crockford ULID stamped with the current time and carrying a
    /// random component, so ids still sort against and never collide with
    /// the ones already in reviews.jsonl / feedback.jsonl.
    #[test]
    fn new_finding_ulid_is_a_current_random_ulid() {
        let a = new_finding_ulid();
        let b = new_finding_ulid();
        assert_eq!(a.len(), 26);
        assert!(
            a.bytes()
                .all(|c| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&c)),
            "not Crockford base32: {a}"
        );
        assert_ne!(a, b, "two ids in one millisecond must differ (random bits)");
        let stamped = ulid::Ulid::from_string(&a).unwrap().datetime();
        let skew = std::time::SystemTime::now()
            .duration_since(stamped)
            .unwrap_or_default();
        assert!(skew.as_secs() < 5, "timestamp not current: {skew:?}");
    }

    // -- Severity ordering --

    #[test]
    fn severity_ordering_critical_is_highest() {
        assert!(Severity::Critical > Severity::High);
        assert!(Severity::High > Severity::Medium);
        assert!(Severity::Medium > Severity::Low);
        assert!(Severity::Low > Severity::Info);
    }

    #[test]
    fn severity_equality() {
        assert_eq!(Severity::Critical, Severity::Critical);
        assert_ne!(Severity::Critical, Severity::Info);
    }

    // -- Source accessors --

    #[test]
    fn source_provider_name() {
        assert_eq!(Source::LocalAst.provider_name(), "local-ast");
        assert_eq!(Source::Linter("ruff".into()).provider_name(), "ruff");
        assert_eq!(Source::Llm("gpt-5.4".into()).provider_name(), "gpt-5.4");
    }

    #[test]
    fn source_kind() {
        assert_eq!(Source::LocalAst.kind(), "local-ast");
        assert_eq!(Source::Linter("ruff".into()).kind(), "linter");
        assert_eq!(Source::Llm("gpt-5.4".into()).kind(), "llm");
    }

    // -- Source serialization shape --

    #[test]
    fn source_serialization_shape() {
        assert_eq!(
            serde_json::to_value(Source::LocalAst).unwrap(),
            serde_json::json!("local-ast")
        );
        assert_eq!(
            serde_json::to_value(Source::Linter("ruff".into())).unwrap(),
            serde_json::json!({"linter": "ruff"})
        );
        assert_eq!(
            serde_json::to_value(Source::Llm("gpt-5.4".into())).unwrap(),
            serde_json::json!({"llm": "gpt-5.4"})
        );
    }

    // -- Finding JSON roundtrip --

    #[test]
    fn finding_serializes_to_json_with_all_fields() {
        let f = Finding {
            id: new_finding_ulid(),
            title: "Unvalidated input".into(),
            description: "User input flows to db.execute()".into(),
            severity: Severity::Critical,
            category: "security".into(),
            source: Source::LocalAst,
            line_start: 42,
            line_end: 58,
            evidence: vec!["dataflow: req.query -> db.execute()".into()],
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
        let json = serde_json::to_value(&f).unwrap();
        assert_eq!(json["title"], "Unvalidated input");
        assert_eq!(json["severity"], "critical");
        assert_eq!(json["source"], "local-ast");
        assert_eq!(json["line_start"], 42);
        assert_eq!(json["line_end"], 58);
        assert_eq!(json["category"], "security");
        assert!(json["evidence"].is_array());
        assert!(json["calibrator_action"].is_null());
        assert!(json["similar_precedent"].is_array());
    }

    #[test]
    fn finding_json_roundtrip() {
        let original = Finding {
            id: new_finding_ulid(),
            title: "Test finding".into(),
            description: "A test".into(),
            severity: Severity::High,
            category: "test".into(),
            source: Source::Llm("claude".into()),
            line_start: 1,
            line_end: 10,
            evidence: vec!["evidence1".into(), "evidence2".into()],
            calibrator_action: Some(CalibratorAction::Confirmed),
            similar_precedent: vec!["similar TP in auth.py".into()],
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
        let json_str = serde_json::to_string(&original).unwrap();
        let deserialized: Finding = serde_json::from_str(&json_str).unwrap();
        assert_eq!(original, deserialized);
    }

    #[test]
    fn finding_with_empty_optional_fields_serializes_cleanly() {
        let f = Finding {
            id: new_finding_ulid(),
            title: "Minimal".into(),
            description: "Desc".into(),
            severity: Severity::Info,
            category: "style".into(),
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
        let json = serde_json::to_value(&f).unwrap();
        assert!(json["calibrator_action"].is_null());
        assert_eq!(json["evidence"].as_array().unwrap().len(), 0);
    }

    // -- Line range validation --

    #[test]
    fn finding_line_range_valid() {
        let f = Finding {
            id: new_finding_ulid(),
            title: "T".into(),
            description: "D".into(),
            severity: Severity::Info,
            category: "c".into(),
            source: Source::LocalAst,
            line_start: 10,
            line_end: 20,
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
        assert!(f.is_valid());
    }

    #[test]
    fn finding_line_range_single_line_valid() {
        let f = Finding {
            id: new_finding_ulid(),
            title: "T".into(),
            description: "D".into(),
            severity: Severity::Info,
            category: "c".into(),
            source: Source::LocalAst,
            line_start: 5,
            line_end: 5,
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
        assert!(f.is_valid());
    }

    #[test]
    fn finding_line_range_inverted_invalid() {
        let f = Finding {
            id: new_finding_ulid(),
            title: "T".into(),
            description: "D".into(),
            severity: Severity::Info,
            category: "c".into(),
            source: Source::LocalAst,
            line_start: 20,
            line_end: 10,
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
        assert!(!f.is_valid());
    }

    #[test]
    fn finding_line_range_zero_start_invalid() {
        let f = Finding {
            id: new_finding_ulid(),
            title: "T".into(),
            description: "D".into(),
            severity: Severity::Info,
            category: "c".into(),
            source: Source::LocalAst,
            line_start: 0,
            line_end: 5,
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
        assert!(!f.is_valid());
    }

    // -- CalibratorAction serialization --

    #[test]
    fn calibrator_action_serializes_as_lowercase_string() {
        let actions = vec![
            (CalibratorAction::Confirmed, "confirmed"),
            (CalibratorAction::Disputed, "disputed"),
            (CalibratorAction::Adjusted, "adjusted"),
            (CalibratorAction::Added, "added"),
        ];
        for (action, expected) in actions {
            let json = serde_json::to_value(&action).unwrap();
            assert_eq!(json.as_str().unwrap(), expected);
        }
    }

    // -- Severity serialization --

    #[test]
    fn severity_serializes_as_lowercase() {
        assert_eq!(
            serde_json::to_value(Severity::Critical).unwrap(),
            "critical"
        );
        assert_eq!(serde_json::to_value(Severity::High).unwrap(), "high");
        assert_eq!(serde_json::to_value(Severity::Medium).unwrap(), "medium");
        assert_eq!(serde_json::to_value(Severity::Low).unwrap(), "low");
        assert_eq!(serde_json::to_value(Severity::Info).unwrap(), "info");
    }

    // -- FindingBuilder (test support) --

    #[test]
    fn builder_produces_valid_finding_with_defaults() {
        let f = FindingBuilder::new().build();
        assert!(f.is_valid());
        assert_eq!(f.severity, Severity::Info);
        assert_eq!(f.source, Source::LocalAst);
    }

    #[test]
    fn builder_overrides_all_fields() {
        let f = FindingBuilder::new()
            .title("Custom title")
            .description("Custom desc")
            .severity(Severity::Critical)
            .category(Category::Security)
            .source(Source::Llm("gpt-5.4".into()))
            .lines(10, 20)
            .evidence("some evidence")
            .calibrator_action(CalibratorAction::Confirmed)
            .precedent("similar finding")
            .build();

        assert_eq!(f.title, "Custom title");
        assert_eq!(f.description, "Custom desc");
        assert_eq!(f.severity, Severity::Critical);
        assert_eq!(f.category, Category::Security);
        assert_eq!(f.source, Source::Llm("gpt-5.4".into()));
        assert_eq!(f.line_start, 10);
        assert_eq!(f.line_end, 20);
        assert_eq!(f.evidence, vec!["some evidence".to_string()]);
        assert_eq!(f.calibrator_action, Some(CalibratorAction::Confirmed));
        assert_eq!(f.similar_precedent, vec!["similar finding".to_string()]);
    }

    #[test]
    fn finding_suggested_fix_serializes() {
        let f = FindingBuilder::new()
            .suggested_fix("Use parameterized queries instead")
            .build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("suggested_fix"));
        assert!(json.contains("Use parameterized queries instead"));
    }

    #[test]
    fn finding_no_suggested_fix_omitted_from_json() {
        let f = FindingBuilder::new().build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("suggested_fix"));
    }

    #[test]
    fn finding_based_on_excerpt_serializes() {
        let f = FindingBuilder::new()
            .based_on_excerpt("lines 1-150 of 500")
            .build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("based_on_excerpt"));
        assert!(json.contains("lines 1-150 of 500"));
    }

    #[test]
    fn finding_no_excerpt_omitted_from_json() {
        let f = FindingBuilder::new().build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("based_on_excerpt"));
    }

    // ─── Stats redesign Phase 0: Finding.id (per-finding identity) ───

    #[test]
    fn finding_builder_assigns_unique_ulid_id() {
        let a = FindingBuilder::new().build();
        let b = FindingBuilder::new().build();
        assert_eq!(
            a.id.len(),
            26,
            "ULID is 26 chars in canonical Crockford encoding"
        );
        assert_ne!(a.id, b.id, "each FindingBuilder produces a fresh ULID");
        // ULID monotonicity isn't guaranteed across rapid calls; just check
        // both are valid Crockford-base32 — alphanumeric, no I/L/O/U.
        for c in a.id.chars() {
            assert!(
                c.is_ascii_alphanumeric(),
                "ULID char must be alphanumeric: {c}"
            );
        }
    }

    #[test]
    fn finding_id_explicit_overrides_builder_default() {
        let f = FindingBuilder::new().id("my-explicit-id").build();
        assert_eq!(f.id, "my-explicit-id");
    }

    #[test]
    #[should_panic(expected = "non-empty")]
    fn finding_builder_id_rejects_empty_string() {
        // Empty IDs would silently corrupt collect_finding_ids /
        // linkage_stats: every finding with id="" would join to every
        // feedback row with the same empty id. The default
        // (`new_finding_ulid`) is non-empty by construction; the explicit
        // setter must enforce the same invariant for round-trip /
        // test-fixture callers.
        let _ = FindingBuilder::new().id("").build();
    }

    #[test]
    fn finding_serializes_id_into_json() {
        let f = FindingBuilder::new().id("01HXYZ").build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(
            json.contains("\"id\":\"01HXYZ\""),
            "id must appear in JSON: {json}"
        );
    }

    #[test]
    fn finding_legacy_json_without_id_deserializes_with_default() {
        // Pre-rollout JSON dumps (e.g. piped output saved to disk before the
        // schema bump) must still load. They get a freshly-minted ULID.
        let legacy = r#"{"title":"t","description":"d","severity":"info","category":"maintainability","source":"local-ast","line_start":1,"line_end":1,"evidence":[],"calibrator_action":null,"similar_precedent":[]}"#;
        let f: Finding = serde_json::from_str(legacy).expect("legacy load");
        assert_eq!(f.id.len(), 26, "missing id deserializes to a fresh ULID");
    }

    #[test]
    fn collect_finding_ids_preserves_order() {
        let a = FindingBuilder::new().id("ID-A").build();
        let b = FindingBuilder::new().id("ID-B").build();
        let c = FindingBuilder::new().id("ID-C").build();
        let ids = collect_finding_ids(&[a, b, c]);
        assert_eq!(ids, vec!["ID-A", "ID-B", "ID-C"]);
    }

    #[test]
    fn collect_finding_ids_empty_input_yields_empty_vec() {
        let ids = collect_finding_ids(&[]);
        assert!(ids.is_empty());
    }

    // -- compute_confidence --

    #[test]
    fn confidence_local_ast_is_high() {
        let mut f = FindingBuilder::new().source(Source::LocalAst).build();
        f.compute_confidence();
        assert_eq!(f.confidence, Some(0.95));
    }

    #[test]
    fn confidence_linter_is_high() {
        let mut f = FindingBuilder::new()
            .source(Source::Linter("clippy".into()))
            .build();
        f.compute_confidence();
        assert_eq!(f.confidence, Some(0.90));
    }

    #[test]
    fn confidence_llm_verified_grounding() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.grounding_confidence = Some(1.0);
        f.compute_confidence();
        assert_eq!(f.confidence, Some(1.0));
    }

    #[test]
    fn confidence_llm_symbol_not_found() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.grounding_confidence = Some(0.3);
        f.compute_confidence();
        assert_eq!(f.confidence, Some(0.3));
    }

    #[test]
    fn confidence_llm_no_grounding_uses_default() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.compute_confidence();
        assert_eq!(f.confidence, Some(0.5));
    }

    #[test]
    fn confidence_calibrator_confirmed_boosts() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .calibrator_action(CalibratorAction::Confirmed)
            .build();
        f.grounding_confidence = Some(0.5);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.55).abs() < 0.01);
    }

    #[test]
    fn confidence_calibrator_disputed_penalizes() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .calibrator_action(CalibratorAction::Disputed)
            .build();
        f.grounding_confidence = Some(1.0);
        f.compute_confidence();
        assert_eq!(f.confidence, Some(0.6));
    }

    #[test]
    fn confidence_clamped_to_one() {
        let mut f = FindingBuilder::new()
            .source(Source::LocalAst)
            .calibrator_action(CalibratorAction::Confirmed)
            .build();
        f.compute_confidence();
        assert_eq!(f.confidence, Some(1.0));
    }

    #[test]
    fn confidence_full_agreement_boosts() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .model_agreement(1.0)
            .build();
        f.grounding_confidence = Some(0.5);
        f.compute_confidence();
        // 0.5 * 1.0 * (0.85 + 0.30) = 0.575
        assert!((f.confidence.unwrap() - 0.575).abs() < 0.01);
    }

    #[test]
    fn confidence_half_agreement_neutral() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .model_agreement(0.5)
            .build();
        f.grounding_confidence = Some(0.5);
        f.compute_confidence();
        // 0.5 * 1.0 * (0.85 + 0.15) = 0.5
        assert!((f.confidence.unwrap() - 0.5).abs() < 0.01);
    }

    #[test]
    fn confidence_no_agreement_info_unchanged() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.grounding_confidence = Some(0.5);
        f.compute_confidence();
        assert_eq!(f.confidence, Some(0.5));
    }

    #[test]
    fn confidence_low_agreement_penalizes() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .model_agreement(0.33)
            .build();
        f.grounding_confidence = Some(1.0);
        f.compute_confidence();
        // 1.0 * 1.0 * (0.85 + 0.099) = 0.949
        assert!(f.confidence.unwrap() < 1.0);
        assert!(f.confidence.unwrap() > 0.9);
    }

    #[test]
    fn confidence_nan_grounding_uses_default() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.grounding_confidence = Some(f32::NAN);
        f.compute_confidence();
        let c = f.confidence.unwrap();
        assert!(c.is_finite(), "NaN grounding must not propagate");
        assert!((c - 0.5).abs() < 0.01, "should fall back to 0.5 default");
    }

    #[test]
    fn confidence_inf_grounding_uses_default() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.grounding_confidence = Some(f32::INFINITY);
        f.compute_confidence();
        let c = f.confidence.unwrap();
        assert!(c.is_finite(), "Inf grounding must not propagate");
        assert!((c - 0.5).abs() < 0.01);
    }

    #[test]
    fn confidence_out_of_range_grounding_clamped() {
        let mut f = FindingBuilder::new()
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        f.grounding_confidence = Some(1.5);
        f.compute_confidence();
        assert!(
            f.confidence.unwrap() <= 1.0,
            "grounding > 1.0 must be clamped"
        );
    }

    // -- rule_id field --

    #[test]
    fn finding_rule_id_defaults_to_none() {
        let f = FindingBuilder::new().build();
        assert_eq!(f.rule_id, None);
    }

    #[test]
    fn finding_rule_id_set_via_builder() {
        let f = FindingBuilder::new()
            .rule_id("ast-grep:python/bare-except-pass")
            .build();
        assert_eq!(
            f.rule_id.as_deref(),
            Some("ast-grep:python/bare-except-pass")
        );
    }

    #[test]
    fn finding_rule_id_survives_json_roundtrip() {
        let f = FindingBuilder::new()
            .rule_id("local-ast:complexity")
            .build();
        let json = serde_json::to_string(&f).unwrap();
        let parsed: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.rule_id.as_deref(), Some("local-ast:complexity"));
    }

    #[test]
    fn finding_without_rule_id_omits_from_json() {
        let f = FindingBuilder::new().build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("rule_id"));
    }

    #[test]
    fn legacy_json_without_rule_id_deserializes_as_none() {
        let json = r#"{"title":"t","description":"d","severity":"info","category":"maintainability","source":"local-ast","line_start":1,"line_end":1,"evidence":[],"similar_precedent":[]}"#;
        let f: Finding = serde_json::from_str(json).unwrap();
        assert_eq!(f.rule_id, None);
    }

    // -- PrecisionTier / JudgeRequirement / JudgeVerdict --

    #[test]
    fn precision_tier_default_is_high() {
        let tier: PrecisionTier = Default::default();
        assert_eq!(tier, PrecisionTier::High);
    }

    #[test]
    fn precision_tier_serde_roundtrip() {
        let tier = PrecisionTier::Speculative;
        let json = serde_json::to_string(&tier).unwrap();
        assert_eq!(json, "\"speculative\"");
        let parsed: PrecisionTier = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, PrecisionTier::Speculative);
    }

    #[test]
    fn judge_requirement_default_is_skip() {
        let req: JudgeRequirement = Default::default();
        assert_eq!(req, JudgeRequirement::Skip);
    }

    #[test]
    fn judge_verdict_serde_roundtrip() {
        let v = JudgeVerdict::Approved;
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(json, "\"approved\"");
        let parsed: JudgeVerdict = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, JudgeVerdict::Approved);
    }

    #[test]
    fn finding_judge_fields_default_to_none() {
        let f = FindingBuilder::new().build();
        assert_eq!(f.judge_verdict, None);
        assert_eq!(f.judge_confidence, None);
        assert_eq!(f.precision_tier, None);
    }

    #[test]
    fn finding_with_judge_fields_survives_roundtrip() {
        let mut f = FindingBuilder::new().build();
        f.judge_verdict = Some(JudgeVerdict::Approved);
        f.judge_confidence = Some(0.85);
        f.precision_tier = Some(PrecisionTier::Speculative);
        let json = serde_json::to_string(&f).unwrap();
        let parsed: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.judge_verdict, Some(JudgeVerdict::Approved));
        assert_eq!(parsed.judge_confidence, Some(0.85));
        assert_eq!(parsed.precision_tier, Some(PrecisionTier::Speculative));
    }

    #[test]
    fn finding_without_judge_fields_omits_from_json() {
        let f = FindingBuilder::new().build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("judge_verdict"));
        assert!(!json.contains("judge_confidence"));
        assert!(!json.contains("precision_tier"));
    }

    // -- Tier-aware confidence --

    #[test]
    fn confidence_speculative_local_ast_is_050() {
        let mut f = FindingBuilder::new().source(Source::LocalAst).build();
        f.precision_tier = Some(PrecisionTier::Speculative);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.50).abs() < 0.01);
    }

    #[test]
    fn confidence_medium_local_ast_is_080() {
        let mut f = FindingBuilder::new().source(Source::LocalAst).build();
        f.precision_tier = Some(PrecisionTier::Medium);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.80).abs() < 0.01);
    }

    #[test]
    fn confidence_medium_linter_is_075() {
        let mut f = FindingBuilder::new()
            .source(Source::Linter("ast-grep".into()))
            .build();
        f.precision_tier = Some(PrecisionTier::Medium);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.75).abs() < 0.01);
    }

    #[test]
    fn confidence_speculative_linter_is_045() {
        let mut f = FindingBuilder::new()
            .source(Source::Linter("ast-grep".into()))
            .build();
        f.precision_tier = Some(PrecisionTier::Speculative);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.45).abs() < 0.01);
    }

    #[test]
    fn confidence_judge_overrides_base() {
        let mut f = FindingBuilder::new().source(Source::LocalAst).build();
        f.precision_tier = Some(PrecisionTier::Speculative);
        f.judge_confidence = Some(0.85);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.85).abs() < 0.01);
    }

    #[test]
    fn confidence_no_tier_matches_legacy_behavior() {
        let mut f = FindingBuilder::new().source(Source::LocalAst).build();
        f.precision_tier = None;
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.95).abs() < 0.01);
    }

    #[test]
    fn confidence_judge_nan_falls_back_to_base() {
        let mut f = FindingBuilder::new().source(Source::LocalAst).build();
        f.judge_confidence = Some(f32::NAN);
        f.compute_confidence();
        assert!((f.confidence.unwrap() - 0.95).abs() < 0.01);
    }

    // -- in_diff field --

    #[test]
    fn in_diff_serde_round_trip() {
        let mut f = FindingBuilder::new().build();
        assert_eq!(f.in_diff, None);

        f.in_diff = Some(true);
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"in_diff\":true"));
        let parsed: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.in_diff, Some(true));

        f.in_diff = Some(false);
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"in_diff\":false"));
        let parsed: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.in_diff, Some(false));
    }

    #[test]
    fn in_diff_omitted_deserializes_as_none() {
        let json = r#"{"title":"t","description":"d","severity":"info","category":"maintainability","source":"local-ast","line_start":1,"line_end":1,"evidence":[],"similar_precedent":[]}"#;
        let f: Finding = serde_json::from_str(json).unwrap();
        assert_eq!(f.in_diff, None);
    }

    #[test]
    fn in_diff_none_not_serialized() {
        let f = FindingBuilder::new().build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("in_diff"));
    }

    // -- Per-skill identity fields (#405) --

    #[test]
    fn legacy_finding_json_without_skill_fields_deserializes_cleanly() {
        let legacy = r#"{"title":"t","description":"d","severity":"info","category":"maintainability","source":"local-ast","line_start":1,"line_end":1,"evidence":[],"calibrator_action":null,"similar_precedent":[]}"#;
        let f: Finding = serde_json::from_str(legacy).expect("legacy load");
        assert_eq!(f.originating_skill, None);
        assert_eq!(f.skill_version, None);
        assert_eq!(f.manifest_sha256, None);
        assert_eq!(f.prompt_family, None);
        assert_eq!(f.skill_run_id, None);
        assert_eq!(f.clamped_from_severity, None);
    }

    #[test]
    fn finding_with_skill_identity_roundtrips() {
        let f = FindingBuilder::new()
            .originating_skill("security-reviewer")
            .skill_version("1.2.0")
            .manifest_sha256("abcdef1234567890")
            .prompt_family("security-v2")
            .skill_run_id("01HXYZ")
            .clamped_from_severity(Severity::Critical)
            .build();

        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"originating_skill\":\"security-reviewer\""));
        assert!(json.contains("\"skill_version\":\"1.2.0\""));
        assert!(json.contains("\"manifest_sha256\":\"abcdef1234567890\""));
        assert!(json.contains("\"prompt_family\":\"security-v2\""));
        assert!(json.contains("\"skill_run_id\":\"01HXYZ\""));
        assert!(json.contains("\"clamped_from_severity\":\"critical\""));

        let back: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(back.originating_skill.as_deref(), Some("security-reviewer"));
        assert_eq!(back.skill_version.as_deref(), Some("1.2.0"));
        assert_eq!(back.manifest_sha256.as_deref(), Some("abcdef1234567890"));
        assert_eq!(back.prompt_family.as_deref(), Some("security-v2"));
        assert_eq!(back.skill_run_id.as_deref(), Some("01HXYZ"));
        assert_eq!(back.clamped_from_severity, Some(Severity::Critical));

        // Re-serialize and verify deterministic output
        let json2 = serde_json::to_string(&back).unwrap();
        assert_eq!(json, json2);
    }

    #[test]
    fn finding_skill_fields_omitted_when_none() {
        let f = FindingBuilder::new().build();
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("originating_skill"));
        assert!(!json.contains("skill_version"));
        assert!(!json.contains("manifest_sha256"));
        assert!(!json.contains("prompt_family"));
        assert!(!json.contains("skill_run_id"));
        assert!(!json.contains("clamped_from_severity"));
    }

    /// #896: the verify verdict is in the JSON only when a finding has one,
    /// and JSON written before the field existed still loads.
    #[test]
    fn verify_verdict_serializes_only_when_set_and_roundtrips() {
        let mut f = FindingBuilder::new().build();
        assert!(
            !serde_json::to_string(&f)
                .unwrap()
                .contains("verify_verdict")
        );
        assert!(!f.is_unverified());
        f.set_verify_verdict(VerifyVerdict::Unconfirmed);
        let json = serde_json::to_string(&f).unwrap();
        assert!(
            json.contains("\"verify_verdict\":\"unconfirmed\""),
            "{json}"
        );
        let back: Finding = serde_json::from_str(&json).unwrap();
        assert!(back.is_unverified());
        f.set_verify_verdict(VerifyVerdict::Confirmed);
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"verify_verdict\":\"confirmed\""), "{json}");
        assert!(!f.is_unverified());
        let legacy = r#"{"title":"Unconfirmed: t","description":"d","severity":"info","category":"maintainability","source":"local-ast","line_start":1,"line_end":1,"evidence":[],"calibrator_action":null,"similar_precedent":[]}"#;
        let f: Finding = serde_json::from_str(legacy).expect("legacy load");
        assert_eq!(f.verify_verdict, None);
        assert!(!f.is_unverified());
    }

    /// #902: a candidate the verify turn skipped is unverified like an
    /// unconfirmed one (lower tier, capped at medium), under its own value.
    #[test]
    fn an_unanswered_finding_is_unverified_and_capped_under_its_own_value() {
        let mut f = FindingBuilder::new().severity(Severity::High).build();
        f.set_verify_verdict(VerifyVerdict::Unanswered);
        assert!(f.is_unverified());
        assert_eq!(
            (f.severity.clone(), f.clamped_from_severity.clone()),
            (Severity::Medium, Some(Severity::High))
        );
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"verify_verdict\":\"unanswered\""), "{json}");
        let back: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(back.verify_verdict, Some(VerifyVerdict::Unanswered));
    }

    #[test]
    fn builder_skill_fields_default_to_none() {
        let f = FindingBuilder::new().build();
        assert_eq!(f.originating_skill, None);
        assert_eq!(f.skill_version, None);
        assert_eq!(f.manifest_sha256, None);
        assert_eq!(f.prompt_family, None);
        assert_eq!(f.skill_run_id, None);
        assert_eq!(f.clamped_from_severity, None);
    }

    #[test]
    fn builder_with_skill_fields_builds_correctly() {
        let f = FindingBuilder::new()
            .originating_skill("lint-skill")
            .skill_version("0.1.0")
            .manifest_sha256("deadbeef")
            .prompt_family("lint-v1")
            .skill_run_id("run-42")
            .clamped_from_severity(Severity::High)
            .build();
        assert_eq!(f.originating_skill.as_deref(), Some("lint-skill"));
        assert_eq!(f.skill_version.as_deref(), Some("0.1.0"));
        assert_eq!(f.manifest_sha256.as_deref(), Some("deadbeef"));
        assert_eq!(f.prompt_family.as_deref(), Some("lint-v1"));
        assert_eq!(f.skill_run_id.as_deref(), Some("run-42"));
        assert_eq!(f.clamped_from_severity, Some(Severity::High));
    }

    // -- normalize_line_range --

    #[test]
    fn normalize_clamps_zero_start() {
        let mut f = FindingBuilder::new().lines(0, 10).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, 1);
        assert_eq!(f.line_end, 10);
    }

    #[test]
    fn normalize_swaps_inverted_range() {
        let mut f = FindingBuilder::new().lines(10, 5).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, 5);
        assert_eq!(f.line_end, 10);
    }

    #[test]
    fn normalize_clamps_and_swaps() {
        let mut f = FindingBuilder::new().lines(0, 0).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, 1);
        assert_eq!(f.line_end, 1);
    }

    #[test]
    fn normalize_noop_on_valid() {
        let mut f = FindingBuilder::new().lines(5, 10).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, 5);
        assert_eq!(f.line_end, 10);
    }

    #[test]
    fn normalize_single_line() {
        let mut f = FindingBuilder::new().lines(7, 7).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, 7);
        assert_eq!(f.line_end, 7);
    }

    #[test]
    fn normalize_clamps_zero_end_then_swaps() {
        let mut f = FindingBuilder::new().lines(5, 0).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, 1);
        assert_eq!(f.line_end, 5);
    }

    #[test]
    fn normalize_max_u32() {
        let mut f = FindingBuilder::new().lines(u32::MAX, u32::MAX).build();
        f.normalize_line_range();
        assert_eq!(f.line_start, u32::MAX);
        assert_eq!(f.line_end, u32::MAX);
    }
}

// ---------------------------------------------------------------------------
// LlmFinding: the narrow DTO an LLM actually emits
// ---------------------------------------------------------------------------
//
// Lives here (lib) rather than in review.rs (binary-only) so BOTH the legacy
// review path and the skill/axis path parse into the same shape. skill_output.rs
// previously deserialized straight into `Finding`, whose `source`, `evidence`,
// `calibrator_action` and `similar_precedent` fields have no serde default --
// so every non-empty skill response failed as `wrong_schema` and the axis
// reviewer emitted zero findings for its entire history.

/// A single finding as returned by the LLM (before normalization).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LlmFinding {
    pub title: String,
    pub description: String,
    pub severity: String,
    pub category: String,
    pub line_start: u32,
    pub line_end: u32,
    /// Supporting evidence lines. Every bundled skill prompt asks for this;
    /// without the field serde silently discarded it. Defaulted so the legacy
    /// review path, whose prompt does not request it, keeps parsing.
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub suggested_fix: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default, deserialize_with = "deserialize_confidence")]
    pub confidence: Option<f32>,
}

/// Deserialize `confidence` leniently: accept a JSON number as `Some(f32)`,
/// `null` / missing as `None`, and any other type (e.g. the LLM emitting
/// `"confidence": "high"`) as `None` rather than a hard parse error.
fn deserialize_confidence<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct ConfidenceVisitor;

    impl<'de> Visitor<'de> for ConfidenceVisitor {
        type Value = Option<f32>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a number or null")
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            #[allow(clippy::cast_possible_truncation)]
            Ok(Some(v as f32))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            #[allow(clippy::cast_possible_truncation)]
            Ok(Some(v as f32))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            #[allow(clippy::cast_possible_truncation)]
            Ok(Some(v as f32))
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        // LLM emitted a string like "high" — not a number, silently discard.
        fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(ConfidenceVisitor)
}

impl LlmFinding {
    pub fn into_finding(self, model_name: &str) -> Finding {
        let severity = match self.severity.to_lowercase().as_str() {
            "critical" => Severity::Critical,
            "high" | "error" => Severity::High,
            "medium" | "warning" | "warn" => Severity::Medium,
            "low" | "note" => Severity::Low,
            "info" | "suggestion" | "hint" => Severity::Info,
            other => {
                tracing::warn!(
                    target: "review.severity_drift",
                    model = %model_name,
                    // #574: a model-supplied field value, so it goes through
                    // the same helper as any other untrusted text in a log.
                    raw_severity = %crate::redact::for_log(other, 64),
                    "unknown severity in LLM response; defaulting to Medium"
                );
                Severity::Medium
            }
        };
        Finding {
            id: crate::finding::new_finding_ulid(),
            title: self.title,
            description: self.description,
            severity,
            category: self.category.into(),
            source: Source::Llm(model_name.to_string()),
            line_start: self.line_start.max(1),
            line_end: self.line_end.max(self.line_start.max(1)),
            evidence: self.evidence,
            calibrator_action: None,
            similar_precedent: vec![],
            canonical_pattern: None,
            suggested_fix: self.suggested_fix,
            based_on_excerpt: None,
            reasoning: self.reasoning,
            llm_confidence: self.confidence.map(|c| c.clamp(0.0, 1.0)),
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
        }
    }
}
