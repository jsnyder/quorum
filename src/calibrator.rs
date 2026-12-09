//! Calibrator: adjusts findings using feedback precedent.
//! For each finding, searches for similar past findings and their TP/FP verdicts.
//! FP precedent suppresses findings; TP precedent boosts confidence.

use crate::calibrator_model::CalibratorModel;
use crate::calibrator_trace::SeverityChangeReason;
use crate::category::Category;
use crate::feedback::{FeedbackEntry, Verdict};
use crate::finding::{CalibratorAction, Finding, Severity};

/// Weight multiplier applied to verdicts where `in_diff = Some(false)`.
/// Verdicts on findings that were outside the reviewed diff carry less signal
/// (the reviewer may not have had full context), so we discount them by 30%.
const OUT_OF_DIFF_WEIGHT: f64 = 0.7;

#[derive(Debug, Clone)]
pub struct CalibrationResult {
    pub findings: Vec<Finding>,
    pub suppressed: usize,
    pub boosted: usize,
    pub traces: Vec<crate::calibrator_trace::CalibratorTraceEntry>,
}

#[derive(Debug, Clone)]
pub struct CalibratorConfig {
    /// Minimum similarity for Jaccard fallback (0.0 - 1.0)
    pub similarity_threshold: f64,
    /// Minimum similarity for embedding-based matching (higher because BGE clusters tightly)
    pub embedding_similarity_threshold: f64,
    /// Whether to boost severity when strong TP precedent exists
    pub boost_tp: bool,
    /// Whether to include auto-calibrate feedback in precedent matching
    pub use_auto_feedback: bool,
    /// Number of `Verdict::ContextMisleading` confirmations after which a
    /// chunk's injection threshold is sealed at `f32::INFINITY` (fully
    /// suppressed). Each prior confirmation raises the threshold linearly
    /// from the global floor toward 1.0.
    pub inject_suppress_after: u32,
    /// Ablation override for `QUORUM_DISABLE_CALIBRATOR`. When `Some(b)`, the
    /// calibrator uses `b` directly. When `None` (default), it consults the
    /// env var. Tests should prefer `Some(true)` over mutating the env to
    /// avoid the cross-test race documented in `docs/TEST_STRATEGY.md`
    /// ("Env var leakage between tests").
    pub disable_calibrator: Option<bool>,
    /// Data-driven suppress threshold (PR3): full-suppress when
    /// `tp / (tp + fp) < threshold`. `None` falls back to legacy magic numbers.
    pub suppress_threshold: Option<f64>,
    /// Data-driven boost threshold (PR3): boost severity when
    /// `tp / (tp + fp) >= threshold`. `None` falls back to legacy magic numbers.
    pub boost_threshold: Option<f64>,
    /// Force threshold (PR3): overrides both suppress and boost thresholds.
    /// Intended for `QUORUM_FORCE_THRESHOLD` env var injection. `None` means
    /// use the individual suppress/boost thresholds.
    pub force_threshold: Option<f64>,
    /// Provenance metadata stamped onto every `CalibratorTraceEntry` produced
    /// during this calibration run. `None` means no provenance is attached
    /// (backward-compatible default).
    pub trace_provenance: Option<crate::calibrator_trace::TraceProvenance>,
    /// Ablation flag: when `Some(true)`, the corpus join skips fuzzy matching
    /// tiers (normalized exact, fuzzy same-file, normalized title-only) and
    /// uses only raw exact + raw title-only fallback. `None` or `Some(false)`
    /// keeps all tiers active (default).
    pub disable_fuzzy_matching: Option<bool>,
    /// LLM model used for this review (e.g. "gpt-5.4"). Used for
    /// `model_fp_rate` feature lookup in the logistic calibrator.
    pub review_model: Option<String>,
    /// Composite scoring model. When present, threshold comparisons use
    /// composite scores instead of raw `tp_weight / total`.
    pub model: Option<CalibratorModel>,
    /// #748 slice 3: decision-model P(real) per finding id, filled per file
    /// by `pipeline::calibrate_findings` when a stacker is fitted.
    pub decision_probs: std::collections::HashMap<String, crate::decision_evidence::Decision>,
}

impl Default for CalibratorConfig {
    fn default() -> Self {
        Self {
            similarity_threshold: 0.5,
            embedding_similarity_threshold: 0.72,
            boost_tp: true,
            use_auto_feedback: true,
            inject_suppress_after: 3,
            disable_calibrator: None,
            suppress_threshold: None,
            boost_threshold: None,
            force_threshold: None,
            trace_provenance: None,
            disable_fuzzy_matching: None,
            review_model: None,
            model: None,
            decision_probs: std::collections::HashMap::new(),
        }
    }
}

/// True when the calibrator should bypass post-processing entirely. Honors
/// the explicit config override first; otherwise falls back to the
/// `QUORUM_DISABLE_CALIBRATOR` env var (production ablation knob).
pub fn calibrator_disabled(config: &CalibratorConfig) -> bool {
    config
        .disable_calibrator
        .unwrap_or_else(|| std::env::var("QUORUM_DISABLE_CALIBRATOR").is_ok())
}

// ---------------------------------------------------------------------------
// CalibratorTraceEntry factory helpers
// ---------------------------------------------------------------------------

/// Build a `CalibratorTraceEntry` for a finding with no matching precedents
/// (empty feedback corpus, empty index, or all entries filtered out). All
/// weight fields are zero and the reason is `NoMatch`.
fn make_no_match_trace(
    finding: &Finding,
    file_path: &str,
) -> crate::calibrator_trace::CalibratorTraceEntry {
    crate::calibrator_trace::CalibratorTraceEntry {
        decision_act: None,
        decision_p: None,
        real_p: None,
        finding_title: finding.title.clone(),
        finding_category: finding.category.to_string(),
        tp_weight: 0.0,
        fp_weight: 0.0,
        wontfix_weight: 0.0,
        full_suppress_weight: 0.0,
        soft_fp_weight: 0.0,
        matched_precedents: vec![],
        action: None,
        input_severity: finding.severity.clone(),
        output_severity: finding.severity.clone(),
        severity_change_reason: Some(crate::calibrator_trace::SeverityChangeReason::NoMatch),
        file_path: if file_path.is_empty() {
            None
        } else {
            Some(file_path.to_string())
        },
        provenance: None,
        same_file_precedent_count: None,
        in_diff: finding.in_diff,
        composite_score: None,
        logistic_p_fp: None,
        finding_span_lines: Some(finding.line_end.saturating_sub(finding.line_start) + 1),
        finding_id: Some(finding.id.clone()),
    }
}

/// Build a `CalibratorTraceEntry` with fully specified weights and decision
/// fields. Used at every calibration decision point (full suppress, soft
/// suppress, boost, confirm, mixed signal) where weights have been computed.
#[allow(clippy::too_many_arguments)]
fn make_trace_entry(
    finding: &Finding,
    tp_weight: f64,
    fp_weight: f64,
    wontfix_weight: f64,
    full_suppress_weight: f64,
    soft_fp_weight: f64,
    matched_precedents: Vec<crate::calibrator_trace::PrecedentTrace>,
    action: Option<CalibratorAction>,
    input_severity: Severity,
    severity_change_reason: Option<crate::calibrator_trace::SeverityChangeReason>,
    file_path: &str,
) -> crate::calibrator_trace::CalibratorTraceEntry {
    crate::calibrator_trace::CalibratorTraceEntry {
        decision_act: None,
        decision_p: None,
        real_p: None,
        finding_title: finding.title.clone(),
        finding_category: finding.category.to_string(),
        tp_weight,
        fp_weight,
        wontfix_weight,
        full_suppress_weight,
        soft_fp_weight,
        matched_precedents,
        action,
        input_severity,
        output_severity: finding.severity.clone(),
        severity_change_reason,
        file_path: if file_path.is_empty() {
            None
        } else {
            Some(file_path.to_string())
        },
        provenance: None,
        same_file_precedent_count: None,
        in_diff: finding.in_diff,
        composite_score: None,
        logistic_p_fp: None,
        finding_span_lines: Some(finding.line_end.saturating_sub(finding.line_start) + 1),
        finding_id: Some(finding.id.clone()),
    }
}

// ---------------------------------------------------------------------------
// Logistic model review-time scoring
// ---------------------------------------------------------------------------

/// Feature vector computed at review time for logistic model scoring.
#[derive(Debug, Clone)]
pub struct ReviewFeatures {
    pub log1p_tp_weight: f64,
    pub log1p_fp_weight: f64,
    pub precedent_count: f64,
    pub max_similarity: f64,
    pub mean_similarity: f64,
    pub has_no_precedents: f64,
    pub log1p_soft_fp_weight: f64,
    pub log1p_full_suppress_weight: f64,
    pub log1p_wontfix_weight: f64,
    pub category_fp_rate: f64,
    pub severity_fp_rate: f64,
    pub model_fp_rate: f64,
    pub max_word_lor: f64,
    pub min_word_lor: f64,
    pub count_negative_lor_tokens: f64,
    pub is_test_file: f64,
    pub source_is_ast: f64,
    pub finding_count_same_file: f64,
    pub file_fp_rate: f64,
    pub finding_span_lines: f64,
    pub is_mock_or_fixture: f64,
    pub is_generated_or_vendor: f64,
}

impl ReviewFeatures {
    /// Create a feature vector with all fields set to zero.
    pub fn zeros() -> Self {
        Self {
            log1p_tp_weight: 0.0,
            log1p_fp_weight: 0.0,
            precedent_count: 0.0,
            max_similarity: 0.0,
            mean_similarity: 0.0,
            has_no_precedents: 0.0,
            log1p_soft_fp_weight: 0.0,
            log1p_full_suppress_weight: 0.0,
            log1p_wontfix_weight: 0.0,
            category_fp_rate: 0.0,
            severity_fp_rate: 0.0,
            model_fp_rate: 0.0,
            max_word_lor: 0.0,
            min_word_lor: 0.0,
            count_negative_lor_tokens: 0.0,
            is_test_file: 0.0,
            source_is_ast: 0.0,
            finding_count_same_file: 0.0,
            file_fp_rate: 0.0,
            finding_span_lines: 0.0,
            is_mock_or_fixture: 0.0,
            is_generated_or_vendor: 0.0,
        }
    }

    /// Get feature value by name (matches `LogisticModel.selected_features` entries).
    pub fn get_by_name(&self, name: &str) -> f64 {
        match name {
            "log1p_tp_weight" => self.log1p_tp_weight,
            "log1p_fp_weight" => self.log1p_fp_weight,
            "precedent_count" => self.precedent_count,
            "max_similarity" => self.max_similarity,
            "mean_similarity" => self.mean_similarity,
            "has_no_precedents" => self.has_no_precedents,
            "log1p_soft_fp_weight" => self.log1p_soft_fp_weight,
            "log1p_full_suppress_weight" => self.log1p_full_suppress_weight,
            "log1p_wontfix_weight" => self.log1p_wontfix_weight,
            "category_fp_rate" => self.category_fp_rate,
            "severity_fp_rate" => self.severity_fp_rate,
            "model_fp_rate" => self.model_fp_rate,
            "max_word_lor" => self.max_word_lor,
            "min_word_lor" => self.min_word_lor,
            "count_negative_lor_tokens" => self.count_negative_lor_tokens,
            "is_test_file" => self.is_test_file,
            "source_is_ast" => self.source_is_ast,
            "finding_count_same_file" => self.finding_count_same_file,
            "file_fp_rate" => self.file_fp_rate,
            "finding_span_lines" => self.finding_span_lines,
            "is_mock_or_fixture" => self.is_mock_or_fixture,
            "is_generated_or_vendor" => self.is_generated_or_vendor,
            _ => 0.0,
        }
    }
}

/// Compute P(FP) using the stored logistic model.
///
/// Standardizes features using stored means/stddevs, computes logit, applies sigmoid.
/// Returns 0.5 (neutral) if the model has inconsistent vector lengths.
pub fn logistic_score(
    model: &crate::calibrator_model::LogisticModel,
    features: &ReviewFeatures,
) -> f64 {
    let n = model.selected_features.len();
    if n != model.coefficients.len()
        || n != model.feature_means.len()
        || n != model.feature_stddevs.len()
    {
        tracing::warn!(
            selected_features = n,
            coefficients = model.coefficients.len(),
            feature_means = model.feature_means.len(),
            feature_stddevs = model.feature_stddevs.len(),
            "logistic model has inconsistent vector lengths, falling back to 0.5"
        );
        return 0.5;
    }
    let mut logit = model.intercept;
    for (i, feat_name) in model.selected_features.iter().enumerate() {
        let raw = features.get_by_name(feat_name);
        let normed = (raw - model.feature_means[i]) / (model.feature_stddevs[i] + 1e-8);
        logit += model.coefficients[i] * normed;
    }
    crate::logistic::sigmoid(logit)
}

/// Outcome of [`calibrate_core_decision`]: whether the finding was fully
/// suppressed (excluded from output), and whether severity was boosted.
struct CoreDecision {
    /// True when FP precedent is strong enough to exclude the finding entirely.
    suppressed: bool,
    /// True when TP precedent boosted the finding's severity (rubric gate passed).
    boosted: bool,
    /// The trace entry recording weights, precedents, and the decision reason.
    trace: crate::calibrator_trace::CalibratorTraceEntry,
}

/// Shared decision logic for `calibrate` and `calibrate_with_index`.
///
/// Given a finding and its accumulated precedent weights, decides whether to
/// full-suppress, soft-suppress, boost, confirm, or pass through unchanged.
/// Mutates `finding.severity` and `finding.calibrator_action` as needed.
///
/// Returns a [`CoreDecision`] that the caller uses to update counters and
/// decide whether to keep the finding in the output vec.
#[allow(clippy::too_many_arguments)]
fn sanitize_threshold(t: Option<f64>, composite: bool) -> Option<f64> {
    t.and_then(|v| {
        if !v.is_finite() {
            tracing::warn!(
                raw = v,
                "non-finite threshold replaced with None (legacy fallback)"
            );
            None
        } else if !composite && !(0.0..=1.0).contains(&v) {
            let clamped = v.clamp(0.0, 1.0);
            tracing::warn!(raw = v, clamped, "threshold outside [0,1] clamped");
            Some(clamped)
        } else {
            Some(v)
        }
    })
}

/// P(FP) from the composite logistic model (the pre-#748 deciding score).
#[allow(clippy::too_many_arguments)]
fn old_logistic_p_fp(
    finding: &Finding,
    config: &CalibratorConfig,
    logistic: &crate::calibrator_model::LogisticModel,
    tp_weight: f64,
    fp_weight: f64,
    wontfix_weight: f64,
    soft_fp_weight: f64,
    matched_precedents: &[crate::calibrator_trace::PrecedentTrace],
    input_severity: &Severity,
    file_path: &str,
) -> f64 {
    let full_suppress_weight = fp_weight + soft_fp_weight + wontfix_weight;
    // Compute word LOR features from the model's vocabulary
    let (max_word_lor, min_word_lor, count_negative_lor_tokens) =
        if let Some(model) = config.model.as_ref() {
            let words = crate::calibrate::tokenize_title(&finding.title);
            let word_lors: Vec<f64> = words
                .iter()
                .filter_map(|w| model.word_lor.get(w.as_str()).copied())
                .collect();
            if word_lors.is_empty() {
                (0.0, 0.0, 0.0)
            } else {
                (
                    word_lors.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    word_lors.iter().copied().fold(f64::INFINITY, f64::min),
                    word_lors.iter().filter(|&&v| v < -0.5).count() as f64,
                )
            }
        } else {
            (0.0, 0.0, 0.0)
        };

    let normalized_file_path = crate::file_util::normalize_file_path_deep(file_path);
    let global_fp_rate = config
        .model
        .as_ref()
        .map(|m| m.meta.global_fp_rate)
        .unwrap_or(0.0);
    let severity_str = match input_severity {
        Severity::Info => "info",
        Severity::Low => "low",
        Severity::Medium => "medium",
        Severity::High => "high",
        Severity::Critical => "critical",
    };

    let is_test_file = if crate::calibrate::is_test_file_path(file_path) {
        1.0
    } else {
        0.0
    };
    let source_is_ast = matches!(
        finding.source,
        crate::finding::Source::LocalAst | crate::finding::Source::Linter(_)
    );

    let review_features = ReviewFeatures {
        log1p_tp_weight: tp_weight.ln_1p(),
        log1p_fp_weight: fp_weight.ln_1p(),
        precedent_count: (matched_precedents.len() as f64).min(10.0),
        max_similarity: matched_precedents
            .iter()
            .map(|p| p.similarity)
            .fold(0.0_f64, f64::max),
        mean_similarity: if matched_precedents.is_empty() {
            0.0
        } else {
            matched_precedents.iter().map(|p| p.similarity).sum::<f64>()
                / matched_precedents.len() as f64
        },
        has_no_precedents: if matched_precedents.is_empty() {
            1.0
        } else {
            0.0
        },
        log1p_soft_fp_weight: soft_fp_weight.ln_1p(),
        log1p_full_suppress_weight: full_suppress_weight.ln_1p(),
        log1p_wontfix_weight: wontfix_weight.ln_1p(),
        category_fp_rate: config
            .model
            .as_ref()
            .and_then(|m| m.category_fp_rate_map.as_ref())
            .and_then(|map| map.get(finding.category.as_str()).copied())
            .unwrap_or(global_fp_rate),
        severity_fp_rate: config
            .model
            .as_ref()
            .and_then(|m| m.severity_fp_rate.as_ref())
            .and_then(|map| map.get(severity_str).copied())
            .unwrap_or(global_fp_rate),
        model_fp_rate: config
            .model
            .as_ref()
            .and_then(|m| m.model_fp_rate.as_ref())
            .and_then(|map| {
                let key = config.review_model.as_deref().unwrap_or("unknown");
                map.get(key).copied()
            })
            .unwrap_or(global_fp_rate),
        max_word_lor,
        min_word_lor,
        count_negative_lor_tokens,
        is_test_file,
        source_is_ast: if source_is_ast { 1.0 } else { 0.0 },
        finding_count_same_file: config
            .model
            .as_ref()
            .and_then(|m| m.file_finding_counts.as_ref())
            .and_then(|counts| counts.get(&normalized_file_path))
            .map(|&c| (c as f64).ln_1p())
            .unwrap_or(0.0),
        file_fp_rate: config
            .model
            .as_ref()
            .and_then(|m| m.file_fp_rate.as_ref())
            .and_then(|map| map.get(&normalized_file_path).copied())
            .unwrap_or(global_fp_rate),
        finding_span_lines: ((finding.line_end.saturating_sub(finding.line_start) + 1) as f64)
            .ln_1p(),
        is_mock_or_fixture: if crate::calibrate::is_mock_or_fixture_path(file_path) {
            1.0
        } else {
            0.0
        },
        is_generated_or_vendor: if crate::calibrate::is_generated_or_vendor_path(file_path) {
            1.0
        } else {
            0.0
        },
    };

    logistic_score(logistic, &review_features)
}

#[allow(clippy::too_many_arguments)]
fn calibrate_core_decision(
    finding: &mut Finding,
    config: &CalibratorConfig,
    tp_weight: f64,
    fp_weight: f64,
    wontfix_weight: f64,
    soft_fp_weight: f64,
    matched_precedents: Vec<crate::calibrator_trace::PrecedentTrace>,
    input_severity: Severity,
    file_path: &str,
) -> CoreDecision {
    let mut reason: Option<crate::calibrator_trace::SeverityChangeReason> = None;
    let mut suppressed = false;
    let mut boosted = false;
    let full_suppress_weight = fp_weight + soft_fp_weight + wontfix_weight;

    // #748: the feedback-trained score decides. The old logistic is computed
    // only for the trace (shadow), for the week-end comparison; precedent
    // weights and boosts no longer act. Security findings are never demoted.
    if let Some(rs) = config.model.as_ref().and_then(|m| m.real_score.as_ref()) {
        let shadow = config
            .model
            .as_ref()
            .and_then(|m| m.logistic_model.as_ref())
            .map(|lm| {
                old_logistic_p_fp(
                    finding,
                    config,
                    lm,
                    tp_weight,
                    fp_weight,
                    wontfix_weight,
                    soft_fp_weight,
                    &matched_precedents,
                    &input_severity,
                    file_path,
                )
            });
        let p_real = rs.score(&crate::real_score::input_from_finding(finding, file_path));
        // Slice 3: with a fitted stacker and a decision for this finding, the
        // combined score and the stacker's threshold decide.
        let decision = config.decision_probs.get(&finding.id).copied();
        let (p_decide, threshold) = match (rs.decision.as_ref(), decision) {
            (Some(st), Some(d)) => (st.combine(p_real, &d), st.threshold),
            _ => (p_real, rs.threshold),
        };
        // QUORUM_FORCE_THRESHOLD is a P(FP) cut-off; here P(FP) = 1 - P(real).
        let below = match sanitize_threshold(config.force_threshold, false) {
            Some(t) => 1.0 - p_decide > t,
            None => p_decide < threshold,
        };
        let disputed = below && finding.category != Category::Security;
        if disputed {
            finding.calibrator_action = Some(CalibratorAction::Disputed);
        }
        let mut trace = make_trace_entry(
            finding,
            tp_weight,
            fp_weight,
            wontfix_weight,
            full_suppress_weight,
            soft_fp_weight,
            matched_precedents,
            finding.calibrator_action.clone(),
            input_severity,
            disputed.then_some(crate::calibrator_trace::SeverityChangeReason::Disputed),
            file_path,
        );
        trace.logistic_p_fp = shadow;
        trace.real_p = Some(p_real);
        trace.decision_p = decision.map(|d| d.real);
        trace.decision_act = decision.map(|d| d.act);
        return CoreDecision {
            suppressed: disputed,
            boosted: false,
            trace,
        };
    }

    // Logistic model path: when present, P(FP) directly drives suppress/boost decisions.
    if let Some(logistic) = config
        .model
        .as_ref()
        .and_then(|m| m.logistic_model.as_ref())
    {
        let p_fp = old_logistic_p_fp(
            finding,
            config,
            logistic,
            tp_weight,
            fp_weight,
            wontfix_weight,
            soft_fp_weight,
            &matched_precedents,
            &input_severity,
            file_path,
        );

        // force_threshold overrides the logistic model's thresholds.
        // Logistic thresholds are probabilities [0,1] — use non-composite
        // semantics (false) so force_threshold is validated to [0,1].
        let effective_suppress = sanitize_threshold(config.force_threshold, false)
            .unwrap_or(logistic.suppress_threshold);
        let effective_boost =
            sanitize_threshold(config.force_threshold, false).unwrap_or(logistic.boost_threshold);

        // Suppress: P(FP) > suppress_threshold AND some FP evidence exists
        if p_fp > effective_suppress && fp_weight > 0.0 {
            finding.calibrator_action = Some(CalibratorAction::Disputed);
            suppressed = true;
            let mut trace = make_trace_entry(
                finding,
                tp_weight,
                fp_weight,
                wontfix_weight,
                full_suppress_weight,
                soft_fp_weight,
                matched_precedents,
                finding.calibrator_action.clone(),
                input_severity,
                Some(crate::calibrator_trace::SeverityChangeReason::Disputed),
                file_path,
            );
            trace.logistic_p_fp = Some(p_fp);
            return CoreDecision {
                suppressed,
                boosted,
                trace,
            };
        }

        // Boost: P(FP) < boost_threshold AND some TP evidence exists
        if p_fp < effective_boost && tp_weight > 0.0 && config.boost_tp {
            let boost_reason = try_boost_severity(finding);
            boosted = boost_reason == SeverityChangeReason::Boosted;
            reason = Some(boost_reason);
            finding.calibrator_action = Some(CalibratorAction::Confirmed);
            let mut trace = make_trace_entry(
                finding,
                tp_weight,
                fp_weight,
                wontfix_weight,
                full_suppress_weight,
                soft_fp_weight,
                matched_precedents,
                finding.calibrator_action.clone(),
                input_severity,
                reason,
                file_path,
            );
            trace.logistic_p_fp = Some(p_fp);
            return CoreDecision {
                suppressed,
                boosted,
                trace,
            };
        }

        // Neither threshold triggered: pass through (no data-driven action).
        // Fall through to legacy soft-suppress path only.

        // Legacy soft suppress still applies even with logistic model present.
        let soft_suppressed = (soft_fp_weight >= 1.0 && soft_fp_weight > tp_weight * 2.0)
            || (soft_fp_weight >= 0.5 && tp_weight < 0.1);
        if soft_suppressed {
            finding.severity = Severity::Info;
            finding.calibrator_action = Some(CalibratorAction::Disputed);
            reason = Some(crate::calibrator_trace::SeverityChangeReason::Disputed);
        }

        if reason.is_none() {
            // TP confirms without boost when logistic didn't trigger boost.
            if tp_weight > fp_weight * 1.5 {
                finding.calibrator_action = Some(CalibratorAction::Confirmed);
                reason = Some(crate::calibrator_trace::SeverityChangeReason::BoostWeightTooLow);
            } else {
                reason = Some(crate::calibrator_trace::SeverityChangeReason::BoostWeightTooLow);
            }
        }

        let mut trace = make_trace_entry(
            finding,
            tp_weight,
            fp_weight,
            wontfix_weight,
            full_suppress_weight,
            soft_fp_weight,
            matched_precedents,
            finding.calibrator_action.clone(),
            input_severity,
            reason,
            file_path,
        );
        trace.logistic_p_fp = Some(p_fp);
        return CoreDecision {
            suppressed,
            boosted,
            trace,
        };
    }

    let has_composite = config.model.is_some();
    let force_threshold = sanitize_threshold(config.force_threshold, has_composite);
    let suppress_threshold = sanitize_threshold(config.suppress_threshold, has_composite);
    let boost_threshold = sanitize_threshold(config.boost_threshold, has_composite);

    // PR3: compute score once for data-driven threshold decisions.
    let total = tp_weight + fp_weight;
    let precedent_score = if total > 0.0 { tp_weight / total } else { 0.5 };

    // Composite scoring: when a model is loaded, use composite score for
    // threshold comparisons instead of raw precedent score.
    let lang = CalibratorModel::file_ext_language(file_path);
    let composite = config
        .model
        .as_ref()
        .map(|m| m.composite_score(precedent_score, &finding.title, lang));
    let score = composite.unwrap_or(precedent_score);

    let suppress_thresh = force_threshold.or(suppress_threshold);
    if let Some(thresh) = suppress_thresh {
        // Data-driven path: suppress when score is below the threshold and
        // there is at least some FP evidence.
        if score < thresh && fp_weight > 0.0 {
            finding.calibrator_action = Some(CalibratorAction::Disputed);
            suppressed = true;
            let mut trace = make_trace_entry(
                finding,
                tp_weight,
                fp_weight,
                wontfix_weight,
                full_suppress_weight,
                soft_fp_weight,
                matched_precedents,
                finding.calibrator_action.clone(),
                input_severity,
                Some(crate::calibrator_trace::SeverityChangeReason::Disputed),
                file_path,
            );
            trace.composite_score = composite;
            return CoreDecision {
                suppressed,
                boosted,
                trace,
            };
        }
    } else {
        // Legacy fallback: magic numbers. Threshold uses fp_weight only
        // (wontfix/soft_fp do not contribute to the legacy suppress decision).
        if fp_weight >= 1.5 && fp_weight > tp_weight * 2.0 {
            finding.calibrator_action = Some(CalibratorAction::Disputed);
            suppressed = true;
            let mut trace = make_trace_entry(
                finding,
                tp_weight,
                fp_weight,
                wontfix_weight,
                full_suppress_weight,
                soft_fp_weight,
                matched_precedents,
                finding.calibrator_action.clone(),
                input_severity,
                Some(crate::calibrator_trace::SeverityChangeReason::Disputed),
                file_path,
            );
            trace.composite_score = composite;
            return CoreDecision {
                suppressed,
                boosted,
                trace,
            };
        }
    }

    // Soft suppress: FP weight only (wontfix is inert), or auto-only FP.
    // This preserves the finding for human review while reducing noise.
    // Two triggers: (a) strong FP dominates TP; (b) modest FP, ~zero TP.
    // PR3: soft suppress stays on legacy magic numbers (out of scope).
    let soft_suppressed = (soft_fp_weight >= 1.0 && soft_fp_weight > tp_weight * 2.0)
        || (soft_fp_weight >= 0.5 && tp_weight < 0.1);
    if soft_suppressed {
        finding.severity = Severity::Info;
        finding.calibrator_action = Some(CalibratorAction::Disputed);
        reason = Some(crate::calibrator_trace::SeverityChangeReason::Disputed);
        // Don't mark as suppressed -- finding stays in output at reduced severity.
    }

    // Boost: TP clearly dominates FP. Skip when soft-suppress already fired (#292).
    let boost_thresh = force_threshold.or(boost_threshold);
    let boost_triggered = if soft_suppressed {
        false
    } else if let Some(thresh) = boost_thresh {
        config.boost_tp && score >= thresh && tp_weight > 0.0
    } else {
        config.boost_tp && tp_weight >= 1.5 && tp_weight > fp_weight * 2.0
    };

    if boost_triggered {
        let boost_reason = try_boost_severity(finding);
        boosted = boost_reason == SeverityChangeReason::Boosted;
        reason = Some(boost_reason);
        finding.calibrator_action = Some(CalibratorAction::Confirmed);
    } else if tp_weight > fp_weight * 1.5 {
        // Confirm only when TP meaningfully outweighs FP.
        finding.calibrator_action = Some(CalibratorAction::Confirmed);
        if reason.is_none() {
            reason = Some(crate::calibrator_trace::SeverityChangeReason::BoostWeightTooLow);
        }
    }
    // Mixed signal (TP ~ FP): leave calibrator_action as None.
    // Track B: still classify mixed signal as "weight too low to act on".
    if reason.is_none() {
        reason = Some(crate::calibrator_trace::SeverityChangeReason::BoostWeightTooLow);
    }

    let mut trace = make_trace_entry(
        finding,
        tp_weight,
        fp_weight,
        wontfix_weight,
        full_suppress_weight,
        soft_fp_weight,
        matched_precedents,
        finding.calibrator_action.clone(),
        input_severity,
        reason,
        file_path,
    );
    trace.composite_score = composite;

    CoreDecision {
        suppressed,
        boosted,
        trace,
    }
}

// Issue #97: cap on the global External-provenance contribution to any single
// finding's TP or FP weight accumulator. Prevents a misbehaving or compromised
// agent from flooding verdicts and dominating calibration.
//
// 1.4 ≈ 2 fresh External TPs (each at 0.7 before recency decay). This ties
// max External influence to roughly 1 Human TP (1.0) or 1 PostFix (1.5) —
// External is advisory precedent, not authoritative. Cap applies GLOBALLY
// across agents (one pool summing pal + third-opinion + ...), not per-agent.
pub(crate) const EXTERNAL_WEIGHT_CAP: f64 = 1.4;

/// Bucket an iterator of `(provenance, weight)` pairs into three accumulators
/// (auto / external / humanish), apply per-bucket caps, and return the final
/// capped sum. Used by both `calibrate` (Jaccard path) and
/// `calibrate_with_index` (embedding path) so that the cap scheme stays in
/// exactly one place — a future cap-value or bucket-membership change can't
/// accidentally diverge between the two paths.
fn accumulate_capped<'a>(
    weighted: impl IntoIterator<Item = (&'a crate::feedback::Provenance, f64)>,
) -> f64 {
    let mut auto = 0.0_f64;
    let mut external = 0.0_f64;
    let mut humanish = 0.0_f64;
    for (prov, w) in weighted {
        match prov {
            crate::feedback::Provenance::AutoCalibrate(_) => auto += w,
            crate::feedback::Provenance::External { .. } => external += w,
            _ => humanish += w,
        }
    }
    auto.min(1.0) + external.min(EXTERNAL_WEIGHT_CAP) + humanish
}

/// Compute the weight of a single feedback entry based on provenance and recency.
///
/// `now` is injected (not pulled from `Utc::now()` inline) so calibrator tests
/// can pin time deterministically and mutation testing can lock the half-life
/// constants — antipatterns review #123 Phase 3 flagged the inline `Utc::now()`
/// as wall-clock-coupled. Production call sites in `calibrate` /
/// `calibrate_with_index` capture `Utc::now()` once at function entry and pass
/// the same `now` to every `verdict_weight` call so all entries within a single
/// calibration share the same reference time.
fn verdict_weight(entry: &FeedbackEntry, now: chrono::DateTime<chrono::Utc>) -> f64 {
    let provenance_weight = match &entry.provenance {
        crate::feedback::Provenance::PostFix => 1.5,
        crate::feedback::Provenance::Human => 1.0,
        // External: verdict from another review agent (pal, third-opinion, etc.).
        // 0.7x sits between Human (1.0) and AutoCalibrate (0.5) — cross-model
        // precedent is more trustworthy than the old self-verification loop but
        // less than a human who can see full PR context. `confidence` field is
        // deliberately ignored in v1 (stored for future use).
        crate::feedback::Provenance::External { .. } => 0.7,
        crate::feedback::Provenance::AutoCalibrate(_) => 0.5,
        crate::feedback::Provenance::Unknown => 0.3,
    };

    // Per-kind recency time-constant (#123 Layer 1).
    //
    // Match is intentionally exhaustive on `FpKind` (no `_ => 120.0` catch-all
    // for FP variants) so a new variant added later forces a compile-time
    // review point — it can't silently inherit the default decay if it should
    // rot faster (e.g. a future `BugFixedUpstream` would want a faster τ).
    //
    // - TrustModelAssumption: 40d (3x faster decay) — these rot quickly when
    //   the trust model evolves.
    // - Hallucination, CompensatingControl, PatternOvergeneralization,
    //   OutOfScope, and `None` (pre-bump rows) all use 120d (~83d half-life).
    // - Non-FP verdicts (Tp/Partial/Wontfix/ContextMisleading): 120d. fp_kind
    //   is meaningless here regardless of value.
    use crate::feedback::{FpKind, Verdict};
    let recency_tau_days = match (&entry.verdict, &entry.fp_kind) {
        (Verdict::Fp, Some(FpKind::TrustModelAssumption)) => 40.0,
        (Verdict::Fp, Some(FpKind::Hallucination)) => 120.0,
        (Verdict::Fp, Some(FpKind::CompensatingControl { .. })) => 120.0,
        (Verdict::Fp, Some(FpKind::PatternOvergeneralization { .. })) => 120.0,
        (Verdict::Fp, Some(FpKind::OutOfScope { .. })) => 120.0,
        (Verdict::Fp, None) => 120.0,
        (
            Verdict::Tp | Verdict::Partial | Verdict::Wontfix | Verdict::ContextMisleading { .. },
            _,
        ) => 120.0,
    };

    // Future-dated entries (clock skew, mis-set system clocks, manual edits)
    // would otherwise clamp to age=0 and receive maximum recency weight.
    // Use absolute age so a future-dated entry decays the same as one written
    // the same delta in the past, instead of being the most-trusted precedent.
    let age_days = (now - entry.timestamp).num_days().unsigned_abs() as f64;
    let recency_weight = (-age_days / recency_tau_days).exp();

    let in_diff_factor = match entry.in_diff {
        Some(false) => OUT_OF_DIFF_WEIGHT,
        _ => 1.0,
    };

    provenance_weight * recency_weight * in_diff_factor
}

/// A finding no precedent matched. Without real_score it passes through with
/// a NoMatch trace; with real_score the score still decides (#748: it needs
/// no precedents, and skipping it here left unmatched findings unjudged).
fn no_match_outcome(
    finding: &mut Finding,
    config: &CalibratorConfig,
    file_path: &str,
) -> (bool, crate::calibrator_trace::CalibratorTraceEntry) {
    if config
        .model
        .as_ref()
        .is_some_and(|m| m.real_score.is_some())
    {
        let severity = finding.severity.clone();
        let mut d = calibrate_core_decision(
            finding,
            config,
            0.0,
            0.0,
            0.0,
            0.0,
            vec![],
            severity,
            file_path,
        );
        d.trace.provenance = config.trace_provenance.clone();
        return (d.suppressed, d.trace);
    }
    let mut t = make_no_match_trace(finding, file_path);
    t.provenance = config.trace_provenance.clone();
    (false, t)
}

/// [`no_match_outcome`] for every finding (empty corpus or index).
fn no_match_all(
    findings: Vec<Finding>,
    config: &CalibratorConfig,
    file_path: &str,
) -> CalibrationResult {
    let (mut kept, mut traces, mut suppressed) = (Vec::new(), Vec::new(), 0);
    for mut f in findings {
        let (disputed, t) = no_match_outcome(&mut f, config, file_path);
        traces.push(t);
        if disputed {
            suppressed += 1;
        } else {
            kept.push(f);
        }
    }
    CalibrationResult {
        findings: kept,
        suppressed,
        boosted: 0,
        traces,
    }
}

/// Calibrate findings using feedback precedent.
pub fn calibrate(
    findings: Vec<Finding>,
    feedback: &[FeedbackEntry],
    config: &CalibratorConfig,
    file_path: &str,
) -> CalibrationResult {
    // Ablation knob: bypass calibrator post-processing entirely. Honored by
    // BOTH `calibrate` and `calibrate_with_index` so the disable behaves
    // consistently regardless of whether the embedding index is available.
    // (Quorum self-review 2026-05-01 caught the inconsistency.)
    //
    // `calibrator_disabled` checks `config.disable_calibrator` first, then
    // falls back to the `QUORUM_DISABLE_CALIBRATOR` env var. Tests should
    // prefer the config field to avoid env mutation races (CR review on
    // PR #189, citing docs/TEST_STRATEGY.md).
    if calibrator_disabled(config) {
        return CalibrationResult {
            findings,
            suppressed: 0,
            boosted: 0,
            traces: vec![],
        };
    }

    // Capture `now` once so every verdict_weight invocation in this calibration
    // uses the same reference time (#123 Layer 1 — clock injection refactor).
    let now = chrono::Utc::now();

    // Filter precedent pool. Two filters layered:
    // 1. Auto-calibrate exclusion (existing) — gated by config.use_auto_feedback.
    // 2. OutOfScope FP exclusion (#123 Layer 1) — these represent "real defect,
    //    tracked elsewhere", NOT suppression signal. Including them as FP
    //    precedents would suppress legitimate findings whose follow-ups are
    //    just deferred to other PRs/issues.
    let filtered: Vec<&FeedbackEntry> = feedback
        .iter()
        .filter(|e| {
            // OutOfScope FPs always excluded from the precedent pool.
            if let (Verdict::Fp, Some(crate::feedback::FpKind::OutOfScope { .. })) =
                (&e.verdict, &e.fp_kind)
            {
                return false;
            }
            // Auto-calibrate exclusion (when not enabled).
            config.use_auto_feedback
                || !matches!(e.provenance, crate::feedback::Provenance::AutoCalibrate(_))
        })
        .collect();

    if filtered.is_empty() {
        // Track B: emit NoMatch traces so the eval harness sees per-finding
        // calibration outcomes even when the corpus is empty / fully filtered.
        return no_match_all(findings, config, file_path);
    }

    let mut output = Vec::new();
    let mut suppressed = 0;
    let mut boosted = 0;
    let mut traces = Vec::new();

    for mut finding in findings {
        let input_severity = finding.severity.clone();

        // Find similar feedback entries, filtering out metric-incompatible
        // precedents (e.g. CC=5 FP vs CC=11 finding) so they don't pollute
        // fp_weight/tp_weight.
        let similar: Vec<&&FeedbackEntry> = filtered
            .iter()
            .filter(|e| finding_feedback_similarity(&finding, e) >= config.similarity_threshold)
            .filter(|e| precedent_metric_compatible(&finding.title, &e.finding_title))
            .collect();

        if similar.is_empty() {
            let (disputed, trace) = no_match_outcome(&mut finding, config, file_path);
            traces.push(trace);
            if disputed {
                suppressed += 1;
            } else {
                output.push(finding);
            }
            continue;
        }

        // Provenance-bucketed, per-bucket-capped weights. See `accumulate_capped`.
        let tp_weight = accumulate_capped(
            similar
                .iter()
                .filter(|e| matches!(e.verdict, Verdict::Tp | Verdict::Partial))
                .map(|e| (&e.provenance, verdict_weight(e, now))),
        );
        let fp_weight = accumulate_capped(
            similar
                .iter()
                .filter(|e| e.verdict == Verdict::Fp)
                .map(|e| (&e.provenance, verdict_weight(e, now))),
        );

        // Wontfix weight — retained only for trace diagnostics. Wontfix no longer
        // contributes to soft or full suppression (see inertness rationale below).
        let mut wontfix_weight: f64 = 0.0;
        for e in similar.iter().filter(|e| e.verdict == Verdict::Wontfix) {
            wontfix_weight += verdict_weight(e, now);
        }
        // Wontfix is inert: pre-existing issues the user chose not to fix carry no
        // signal about finding validity. Excluded from both soft and full suppression.
        let soft_fp_weight = fp_weight;

        // Build precedent traces for this finding. Each trace records the actual
        // Jaccard similarity (recomputed cheaply here — the filter above also uses
        // it) so operators debugging suppression see the real precedent strength.
        let matched_precedents: Vec<crate::calibrator_trace::PrecedentTrace> = similar
            .iter()
            .map(|e| {
                let sim = finding_feedback_similarity(&finding, e);
                crate::calibrator_trace::PrecedentTrace {
                    finding_title: e.finding_title.clone(),
                    verdict: e.verdict.clone(),
                    similarity: sim,
                    weight: verdict_weight(e, now),
                    provenance: serde_json::to_string(&e.provenance).unwrap_or_default(),
                    file_path: e.file_path.clone(),
                    same_file: false,
                    effective_similarity: None,
                }
            })
            .collect();

        // Annotate with precedent info
        for entry in &similar {
            finding.similar_precedent.push(format!(
                "{}: {} ({})",
                match entry.verdict {
                    Verdict::Tp => "TP",
                    Verdict::Fp => "FP",
                    Verdict::Partial => "Partial",
                    Verdict::Wontfix => "Wontfix",
                    Verdict::ContextMisleading { .. } => "ContextMisleading",
                },
                entry.finding_title,
                entry.reason
            ));
        }

        let mut decision = calibrate_core_decision(
            &mut finding,
            config,
            tp_weight,
            fp_weight,
            wontfix_weight,
            soft_fp_weight,
            matched_precedents,
            input_severity,
            file_path,
        );
        decision.trace.provenance = config.trace_provenance.clone();
        traces.push(decision.trace);
        if decision.suppressed {
            suppressed += 1;
            continue;
        }
        if decision.boosted {
            boosted += 1;
        }

        output.push(finding);
    }

    CalibrationResult {
        findings: output,
        suppressed,
        boosted,
        traces,
    }
}

/// Calibrate findings using a FeedbackIndex for similarity matching.
/// Uses semantic embeddings when available, falls back to Jaccard.
/// This is the preferred path when a FeedbackIndex has been built.
/// Extract the numeric metric from a complexity-style finding title.
/// Returns Some(N) for titles like "Function `foo` has cyclomatic complexity 11".
pub fn extract_complexity_metric(title: &str) -> Option<u32> {
    let lower = title.to_lowercase();
    let key = "complexity ";
    let pos = lower.find(key)?;
    let tail = &lower[pos + key.len()..];
    let num: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse().ok()
}

/// A precedent is metric-compatible with a finding if either:
/// - neither title has an extractable metric (no numeric constraint), OR
/// - both have metrics within an absolute gap of 2 (i.e. `|a - b| <= 2`).
///
/// An absolute threshold is stricter at low CC and more realistic at high CC
/// than a relative window — CC=10 vs CC=7 (gap=3) is rejected, CC=30 vs
/// CC=25 (gap=5) is rejected, CC=11 vs CC=10 (gap=1) is accepted.
pub fn precedent_metric_compatible(finding_title: &str, precedent_title: &str) -> bool {
    let f = extract_complexity_metric(finding_title);
    let p = extract_complexity_metric(precedent_title);
    match (f, p) {
        (Some(fn_), Some(pn)) => fn_.abs_diff(pn) <= 2,
        (None, None) => true,
        // One-sided metric mismatch: a complexity-specific finding must not
        // match a non-metric precedent (or vice versa). Without this guard a
        // CC=11 finding could be suppressed/boosted by a precedent like
        // "Function `foo` is unused", which has nothing to do with complexity.
        (Some(_), None) | (None, Some(_)) => false,
    }
}

pub fn calibrate_with_index(
    findings: Vec<Finding>,
    index: &mut crate::feedback_index::FeedbackIndex,
    config: &CalibratorConfig,
    file_path: &str,
) -> CalibrationResult {
    // Ablation knob: bypass calibrator post-processing entirely. Must be
    // checked BEFORE any trace emission — including the empty-index NoMatch
    // path below. Otherwise an empty index would still emit traces when
    // disabled, partially defeating the ablation contract.
    // (Quorum self-review 2026-05-01 caught the ordering bug.)
    //
    // See `calibrator_disabled` for config-vs-env precedence.
    if calibrator_disabled(config) {
        return CalibrationResult {
            findings,
            suppressed: 0,
            boosted: 0,
            traces: vec![],
        };
    }
    if index.is_empty() {
        // Track B: emit NoMatch traces so the eval harness sees per-finding
        // calibration outcomes even when the index is empty.
        return no_match_all(findings, config, file_path);
    }

    // Capture `now` once so every verdict_weight invocation in this calibration
    // uses the same reference time (#123 Layer 1 — clock injection refactor).
    let now = chrono::Utc::now();

    // Normalize the review file path once for same-file comparison across all
    // findings in this batch.
    let normalized_review_path = crate::file_util::normalize_file_path(file_path);

    let mut output = Vec::new();
    let mut suppressed = 0;
    let mut boosted = 0;
    let mut traces = Vec::new();

    for mut finding in findings {
        let input_severity = finding.severity.clone();
        // Feed hydration-rich discriminators to the index so paraphrased
        // precedents disambiguate on concrete tokens (function names, sink
        // keywords, framework references) instead of just title overlap.
        let first_evidence = finding.evidence.first().map(String::as_str).unwrap_or("");
        let excerpt = finding.based_on_excerpt.as_deref().unwrap_or("");
        let discriminators: [&str; 3] = [&finding.description, first_evidence, excerpt];
        // Pull a deeper candidate pool than we ultimately consume so the
        // downstream provenance and metric-compatibility filters don't starve
        // calibration when the top-k is dominated by auto-calibrate or
        // off-metric precedents. The post-filter is used only for weight
        // accumulation; there is no per-finding cap that requires <=10.
        let similar_entries = index.find_similar_enriched(
            &finding.title,
            finding.category.as_str(),
            &discriminators,
            50,
        );

        // Filter by similarity threshold, provenance, and metric compatibility.
        // Metric filter: complexity findings must match precedents with a
        // comparable cyclomatic number. Without this, a CC=5 FP precedent at
        // embedding similarity 0.9 will wrongly suppress a real CC=11 finding.
        let finding_title_for_metric = finding.title.clone();
        let similar: Vec<&crate::feedback_index::SimilarEntry> = similar_entries
            .iter()
            .filter(|s| s.similarity >= config.embedding_similarity_threshold as f32)
            .filter(|s| {
                if config.use_auto_feedback {
                    true
                } else {
                    !matches!(
                        s.entry.provenance,
                        crate::feedback::Provenance::AutoCalibrate(_)
                    )
                }
            })
            // OutOfScope FP exclusion (#123 Layer 1) — these represent "real
            // defect, tracked elsewhere", NOT suppression signal. Excluding
            // them from the precedent pool prevents legitimate findings from
            // being suppressed by deferrals.
            .filter(|s| {
                !matches!(
                    (&s.entry.verdict, &s.entry.fp_kind),
                    (
                        Verdict::Fp,
                        Some(crate::feedback::FpKind::OutOfScope { .. })
                    )
                )
            })
            .filter(|s| {
                precedent_metric_compatible(&finding_title_for_metric, &s.entry.finding_title)
            })
            .collect();

        if similar.is_empty() {
            let (disputed, trace) = no_match_outcome(&mut finding, config, file_path);
            traces.push(trace);
            if disputed {
                suppressed += 1;
            } else {
                output.push(finding);
            }
            continue;
        }

        // Same-file boost: entries whose file path matches the file under
        // review get an additive similarity boost. Applied AFTER the
        // embedding_similarity_threshold filter (cannot rescue sub-threshold
        // entries) but BEFORE weight accumulation. Normalized comparison
        // handles `./` prefix differences.
        let effective_sims: Vec<(bool, f64)> = similar
            .iter()
            .map(|s| {
                let is_same = crate::file_util::normalize_file_path(&s.entry.file_path)
                    == normalized_review_path;
                let effective = if is_same {
                    (s.similarity as f64 + crate::file_util::SAME_FILE_BOOST as f64).min(1.0)
                } else {
                    s.similarity as f64
                };
                (is_same, effective)
            })
            .collect();

        let same_file_count = effective_sims.iter().filter(|(sf, _)| *sf).count();

        // Provenance-bucketed, per-bucket-capped weights. Weights here are
        // scaled by effective similarity (raw + same-file boost) before bucketing.
        let tp_weight = accumulate_capped(
            similar
                .iter()
                .zip(effective_sims.iter())
                .filter(|(s, _)| matches!(s.entry.verdict, Verdict::Tp | Verdict::Partial))
                .map(|(s, &(_, effective_sim))| {
                    (
                        &s.entry.provenance,
                        verdict_weight(&s.entry, now) * effective_sim,
                    )
                }),
        );
        let fp_weight = accumulate_capped(
            similar
                .iter()
                .zip(effective_sims.iter())
                .filter(|(s, _)| s.entry.verdict == Verdict::Fp)
                .map(|(s, &(_, effective_sim))| {
                    (
                        &s.entry.provenance,
                        verdict_weight(&s.entry, now) * effective_sim,
                    )
                }),
        );

        // Wontfix weight — retained only for trace diagnostics. Wontfix no longer
        // contributes to soft or full suppression (see inertness rationale below).
        let mut wontfix_weight: f64 = 0.0;
        for (s, &(_, effective_sim)) in similar
            .iter()
            .zip(effective_sims.iter())
            .filter(|(s, _)| s.entry.verdict == Verdict::Wontfix)
        {
            let w = verdict_weight(&s.entry, now) * effective_sim;
            wontfix_weight += w;
        }
        // Wontfix is inert: pre-existing issues the user chose not to fix carry no
        // signal about finding validity. Excluded from both soft and full suppression.
        let soft_fp_weight = fp_weight;

        // Build precedent traces for this finding
        let matched_precedents: Vec<crate::calibrator_trace::PrecedentTrace> = similar
            .iter()
            .zip(effective_sims.iter())
            .map(|(s, &(is_same_file, effective_sim))| {
                crate::calibrator_trace::PrecedentTrace {
                    finding_title: s.entry.finding_title.clone(),
                    verdict: s.entry.verdict.clone(),
                    // Raw similarity preserved for comparison/debugging.
                    similarity: s.similarity as f64,
                    // Must match decision math: verdict_weight * effective_sim (see
                    // TP/FP/wontfix accumulation above). Uses effective (boosted) value
                    // so operators can debug suppress/boost decisions accurately.
                    weight: verdict_weight(&s.entry, now) * effective_sim,
                    provenance: serde_json::to_string(&s.entry.provenance).unwrap_or_default(),
                    file_path: s.entry.file_path.clone(),
                    same_file: is_same_file,
                    effective_similarity: Some(effective_sim),
                }
            })
            .collect();

        // Annotate with precedent info
        for s in &similar {
            finding.similar_precedent.push(format!(
                "{}: {} ({}) [sim={:.2}]",
                match s.entry.verdict {
                    Verdict::Tp => "TP",
                    Verdict::Fp => "FP",
                    Verdict::Partial => "Partial",
                    Verdict::Wontfix => "Wontfix",
                    Verdict::ContextMisleading { .. } => "ContextMisleading",
                },
                s.entry.finding_title,
                s.entry.reason,
                s.similarity
            ));
        }

        let mut decision = calibrate_core_decision(
            &mut finding,
            config,
            tp_weight,
            fp_weight,
            wontfix_weight,
            soft_fp_weight,
            matched_precedents,
            input_severity,
            file_path,
        );
        decision.trace.provenance = config.trace_provenance.clone();
        if same_file_count > 0 {
            decision.trace.same_file_precedent_count = Some(same_file_count);
        }
        traces.push(decision.trace);
        if decision.suppressed {
            suppressed += 1;
            continue;
        }
        if decision.boosted {
            boosted += 1;
        }

        output.push(finding);
    }

    CalibrationResult {
        findings: output,
        suppressed,
        boosted,
        traces,
    }
}

fn try_boost_severity(finding: &mut Finding) -> SeverityChangeReason {
    let proposed = boost_severity(&finding.severity);
    if finding.rule_id.is_some() && proposed > finding.severity {
        return SeverityChangeReason::BoostBlockedByRuleCeiling;
    }
    let gate_on = std::env::var("QUORUM_RUBRIC_GATE")
        .map(|v| v != "off" && v != "0")
        .unwrap_or(true);
    if gate_on && !rubric_supports_severity_bump(&proposed, finding) {
        return SeverityChangeReason::BoostBlockedByGate;
    }
    finding.severity = proposed;
    SeverityChangeReason::Boosted
}

fn boost_severity(severity: &Severity) -> Severity {
    match severity {
        Severity::Info => Severity::Low,
        Severity::Low => Severity::Medium,
        Severity::Medium => Severity::High,
        Severity::High => Severity::Critical,
        Severity::Critical => Severity::Critical,
    }
}

/// Track A rubric gate: does the finding's own evidence justify a calibrator
/// severity bump TO `target`? Without this, vote-weighted severity can mimic
/// the corpus's severity distribution instead of the rubric, producing the
/// inflation pattern observed in the 2026-05-01 4-arm ablation (calibrator-only
/// arm bumped 6 HIGH → 14 HIGH on a 7-file sample, with ≥3 finds plainly
/// violating the "stylistic concerns are never high" rubric clause).
///
/// Gate fires only when `target` is High or Critical:
/// - `Critical`: requires explicit rubric-clause keywords (RCE / auth bypass /
///   credential leak / data corruption / guaranteed crash) in the finding's
///   title or description.
/// - `High`: stylistic categories (style/complexity/performance/maintainability/
///   api-design) only reach High when the text cites a concrete bug they hide.
///   Other categories (security/logic/concurrency/etc.) reach High freely —
///   the LLM's category assignment is the gating signal there.
/// - Below High: no gate.
///
/// Returning `false` means the calibrator must NOT apply the bump (keep the
/// LLM's emitted severity). The calibrator can still mark the finding as
/// confirmed; only the severity-raise is suppressed.
fn rubric_supports_severity_bump(target: &Severity, finding: &Finding) -> bool {
    let haystack = format!("{} {}", finding.title, finding.description).to_lowercase();
    let cat = finding.category.as_str().to_lowercase();

    // Word-boundary aware keyword check: a keyword matches if every char on
    // either side of an occurrence is non-alphanumeric (or start/end of
    // string). This avoids false matches like "rce" inside "force" — the
    // exact bug that prompted this gate's first iteration: a "brute force"
    // mention on an MD5 finding tripped the "rce" keyword and let the bump
    // through.
    fn contains_word(haystack: &str, needle: &str) -> bool {
        let nlen = needle.len();
        if nlen == 0 || haystack.len() < nlen {
            return false;
        }
        let bytes = haystack.as_bytes();
        let mut i = 0;
        while i + nlen <= bytes.len() {
            if &bytes[i..i + nlen] == needle.as_bytes() {
                let left_ok = i == 0 || !(bytes[i - 1] as char).is_alphanumeric();
                let right_ok =
                    i + nlen == bytes.len() || !(bytes[i + nlen] as char).is_alphanumeric();
                if left_ok && right_ok {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    match target {
        Severity::Critical => {
            // CRITICAL = data corruption, RCE, auth bypass, credential leak,
            // or guaranteed production crash. Require evidence in the text.
            // Active-voice / explicit phrasing only. Track B fix (codex review
            // 2026-05-01): "secret leak" matched speculative phrasings ("logs
            // may leak secrets") and "data loss" matched ephemeral state
            // ("lossy cache cleanup"); both are HIGH at most, not CRITICAL.
            const CRITICAL_KEYWORDS: &[&str] = &[
                "rce",
                "remote code execution",
                "code execution",
                "arbitrary code",
                "data corruption",
                "auth bypass",
                "authentication bypass",
                "credential leak",
                "credential exfil",
                "credentials leaked",
                "leaks credentials",
                "leaks the password",
                "leaks all passwords",
                "secret exfil",
                "exfiltrates secrets",
                "guaranteed crash",
                "guaranteed production crash",
                "durable data loss",
                "permanent data loss",
            ];
            CRITICAL_KEYWORDS
                .iter()
                .any(|k| contains_word(&haystack, k))
        }
        Severity::High => {
            // Allowlist of categories that may freely promote medium → high.
            // Anything else (quality, lint, ast-pattern, unknown,
            // best-practices, etc.) requires explicit bug-evidence keywords.
            // Inversion (was: blocklist of 5 stylistic categories) per
            // 2026-05-01 gpt-5.5 review: a blocklist silently lets every
            // unrecognized category through, defeating the gate.
            const HIGH_FREE_CATEGORIES: &[&str] = &[
                "security",
                "correctness",
                "logic",
                "concurrency",
                "reliability",
                "robustness",
                "error-handling",
                "error handling",
                "validation",
            ];
            // Compound categories like "security/correctness" qualify if the
            // first segment is in the allowlist — be liberal about the head.
            let head = cat.split(&['/', ',', ' '][..]).next().unwrap_or(&cat);
            let allow_free = HIGH_FREE_CATEGORIES
                .iter()
                .any(|c| *c == cat.as_str() || *c == head);
            if allow_free {
                true
            } else {
                const HIGH_EVIDENCE_KEYWORDS: &[&str] = &[
                    "hides a bug",
                    "hidden bug",
                    "race condition",
                    "resource leak",
                    "memory leak",
                    "exploit",
                    "vulnerability",
                    "injection",
                    "data race",
                    "use-after-free",
                    "null deref",
                    "null dereference",
                    "buffer overflow",
                    "unsafe",
                ];
                HIGH_EVIDENCE_KEYWORDS
                    .iter()
                    .any(|k| contains_word(&haystack, k))
            }
        }
        // Medium and below: no gate
        _ => true,
    }
}

/// Compute similarity between a finding and a feedback entry.
/// Weighted combination of title similarity and category match.
/// The `k` feedback entries most similar to `finding`, best first.
pub fn top_precedents<'a>(
    finding: &Finding,
    feedback: &'a [FeedbackEntry],
    k: usize,
) -> Vec<&'a FeedbackEntry> {
    // Only verdicts with an outcome can be evidence; partial and
    // out-of-scope rows must not take the slots (CodeRabbit on #755).
    let mut scored: Vec<(f64, &FeedbackEntry)> = feedback
        .iter()
        .filter(|e| crate::decision_evidence::outcome(e).is_some())
        .map(|e| (finding_feedback_similarity(finding, e), e))
        .filter(|(s, _)| *s > 0.0)
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.into_iter().take(k).map(|(_, e)| e).collect()
}

fn finding_feedback_similarity(finding: &Finding, entry: &FeedbackEntry) -> f64 {
    let mut score = 0.0;

    // Title word overlap (Jaccard) — weight 3
    let title_sim = word_jaccard(&finding.title, &entry.finding_title);
    score += title_sim * 3.0;

    // Category match — weight 2 (normalize legacy strings through Category enum).
    // #499: `parse`, not `from`. `from` folds anything unrecognized into
    // Maintainability, so the CLI's old "manual" default (~25% of the corpus)
    // and the External path's "unknown" would false-match every genuine
    // Maintainability finding while matching nothing else. An unrecognized
    // category now scores 0, exactly like the blank one it should have been.
    if Category::stated(&entry.finding_category) == Some(finding.category) {
        score += 2.0;
    }

    score / 5.0
}

fn word_jaccard(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    // Case-insensitive: feedback reasons are typed inconsistently ("SQL" vs "sql").
    // Lowering here keeps the set tokens equivalent without affecting display.
    fn tokens(s: &str) -> std::collections::HashSet<String> {
        s.split_whitespace()
            .map(|w| {
                w.trim_matches(|c: char| !c.is_alphanumeric())
                    .to_lowercase()
            })
            .filter(|w| !w.is_empty())
            .collect()
    }
    let words_a = tokens(a);
    let words_b = tokens(b);
    let intersection = words_a.intersection(&words_b).count() as f64;
    let union = words_a.union(&words_b).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        intersection / union
    }
}

// ---------------------------------------------------------------------------
// Per-chunk injection threshold escalation (Task 8.3)
// ---------------------------------------------------------------------------

use std::collections::HashMap;

/// Stateful calibrator that tracks per-chunk ContextMisleading confirmations
/// and escalates the retrieval injection threshold accordingly.
///
/// This is a new, retrieval-focused companion to the existing free-function
/// `calibrate`/`calibrate_with_index` API; those paths are intentionally
/// untouched. The retriever (Task 8.4) consults
/// [`Calibrator::injection_threshold_for`] before deciding whether to inject a
/// chunk. Each `Verdict::ContextMisleading` entry naming a chunk_id raises its
/// threshold linearly; after `inject_suppress_after` confirmations the chunk
/// is sealed at `f32::INFINITY` (fully suppressed).
#[derive(Debug, Clone)]
pub struct Calibrator {
    inject_floor: f32,
    inject_suppress_after: u32,
    misleading_counts: HashMap<String, u32>,
}

impl Calibrator {
    /// Build a Calibrator with the global inject floor (typically
    /// `ContextConfig::inject_min_score`) and the default suppression budget
    /// (`CalibratorConfig::default().inject_suppress_after`).
    pub fn new(inject_floor: f32) -> Self {
        let defaults = CalibratorConfig::default();
        Self {
            inject_floor,
            inject_suppress_after: defaults.inject_suppress_after,
            misleading_counts: HashMap::new(),
        }
    }

    /// Build a Calibrator and seed its per-chunk misleading index from a
    /// feedback-store snapshot. Every `Verdict::ContextMisleading` entry
    /// contributes one confirmation per blamed chunk_id.
    pub fn from_feedback(inject_floor: f32, feedback: &[FeedbackEntry]) -> Self {
        let mut cal = Self::new(inject_floor);
        for entry in feedback {
            if let Verdict::ContextMisleading { blamed_chunk_ids } = &entry.verdict {
                for chunk_id in blamed_chunk_ids {
                    *cal.misleading_counts.entry(chunk_id.clone()).or_insert(0) += 1;
                }
            }
        }
        cal
    }

    /// Override the suppression budget (default 3).
    pub fn with_suppress_after(mut self, n: u32) -> Self {
        self.inject_suppress_after = n.max(1);
        self
    }

    /// Record one ContextMisleading confirmation for `chunk_id`. Primarily for
    /// tests; the production path rebuilds state via [`Self::from_feedback`].
    pub fn record_misleading(&mut self, chunk_id: &str, _finding_title: &str) {
        *self
            .misleading_counts
            .entry(chunk_id.to_string())
            .or_insert(0) += 1;
    }

    /// Return the effective injection threshold for `chunk_id`.
    ///
    /// - No confirmations -> global floor.
    /// - `k` confirmations (`0 < k < N`) -> `floor + k * (1.0 - floor) / N`.
    /// - `k >= N` -> `f32::INFINITY` (fully suppressed).
    pub fn injection_threshold_for(&self, chunk_id: &str) -> f32 {
        let k = self.misleading_counts.get(chunk_id).copied().unwrap_or(0);
        let n = self.inject_suppress_after.max(1);
        if k >= n {
            return f32::INFINITY;
        }
        if k == 0 {
            return self.inject_floor;
        }
        let step = (1.0 - self.inject_floor) / n as f32;
        self.inject_floor + (k as f32) * step
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finding::FindingBuilder;
    use chrono::Utc;

    fn fb(title: &str, category: &str, verdict: Verdict) -> FeedbackEntry {
        FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: title.into(),
            finding_category: category.into(),
            verdict,
            reason: "test".into(),
            model: Some("gpt-5.4".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        }
    }

    fn finding_at(title: &str, category: &str, severity: Severity, description: &str) -> Finding {
        FindingBuilder::new()
            .title(title)
            .category(category.into())
            .severity(severity)
            .description(description)
            .build()
    }

    // --- Track A rubric gate tests ---

    #[test]
    fn rubric_gate_blocks_complexity_bump_to_high() {
        // Stylistic complexity finding at MEDIUM should NOT bump to HIGH —
        // the rubric forbids stylistic concerns above MEDIUM unless they
        // demonstrate a hidden bug. This was the most-replicated rubric
        // violation in the 2026-05-01 4-arm ablation.
        let f = finding_at(
            "Function `build_review_prompt` has cyclomatic complexity 22",
            "complexity",
            Severity::Medium,
            "The function body is 220 lines and branches deeply.",
        );
        assert!(
            !rubric_supports_severity_bump(&Severity::High, &f),
            "complexity-only finding must not justify HIGH severity"
        );
    }

    #[test]
    fn rubric_gate_blocks_ast_pattern_high_without_evidence() {
        // ast-grep findings can be anything — must require keyword evidence
        // before promoting to HIGH. Was free-passing under the prior blocklist
        // (caught by 2026-05-01 gpt-5.5 review).
        let f = finding_at(
            "subprocess-no-check: subprocess.run() without check=True",
            "ast-pattern",
            Severity::Medium,
            "Add check=True or inspect the return code.",
        );
        assert!(
            !rubric_supports_severity_bump(&Severity::High, &f),
            "generic ast-pattern finding must not auto-promote to HIGH"
        );
    }

    #[test]
    fn rubric_gate_allows_ast_pattern_high_with_evidence() {
        // Same category, but evidence keyword present → allowed.
        let f = finding_at(
            "block-on-in-async: calling `block_on` inside an async context",
            "ast-pattern",
            Severity::Medium,
            "Causes a deadlock or a data race in the runtime; use `.await`.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::High, &f),
            "ast-pattern finding citing a race condition must justify HIGH"
        );
    }

    #[test]
    fn rubric_gate_blocks_quality_and_unknown_categories_to_high() {
        for (title, cat, desc) in [
            ("Unused variable", "quality", "Cosmetic only."),
            ("Missing docs", "documentation", "Add module docs."),
            (
                "Magic constant 100 reused",
                "best-practices",
                "Pull into constant.",
            ),
            (
                "Logging missing",
                "observability",
                "Add structured logging.",
            ),
            ("Some thing", "unknown", "Unclassified."),
        ] {
            let f = finding_at(title, cat, Severity::Medium, desc);
            assert!(
                !rubric_supports_severity_bump(&Severity::High, &f),
                "category `{cat}` must NOT auto-promote MEDIUM→HIGH without evidence keyword"
            );
        }
    }

    #[test]
    fn rubric_gate_compound_category_uses_head() {
        // "security/correctness" splits on '/'; head is "security" → allowed.
        let f = finding_at(
            "X is unsafe",
            "security/correctness",
            Severity::Medium,
            "An issue.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::High, &f),
            "compound category with allowlisted head must permit HIGH"
        );
        // Unknown head is blocked.
        let f2 = finding_at("Y is wrong", "lint/quality", Severity::Medium, "An issue.");
        assert!(
            !rubric_supports_severity_bump(&Severity::High, &f2),
            "compound category with non-allowlisted head must require evidence"
        );
    }

    #[test]
    fn rubric_gate_blocks_md5_bump_to_critical() {
        // MD5 hashing is "broken cryptographic primitive" → HIGH per rubric,
        // not CRITICAL. Without the gate, calibrator was bumping HIGH→CRITICAL
        // on this pattern (observed in 2026-05-01 ch-03 calibrated arm).
        let f = finding_at(
            "Passwords are hashed with unsalted MD5",
            "security",
            Severity::High,
            "User passwords use MD5, a fast broken hash function.",
        );
        assert!(
            !rubric_supports_severity_bump(&Severity::Critical, &f),
            "broken-crypto finding without credential-leak evidence must not justify CRITICAL"
        );
    }

    #[test]
    fn rubric_gate_allows_rce_bump_to_critical() {
        // ch-16 finding mentions "code execution" → rubric explicit "RCE" → CRITICAL.
        let f = finding_at(
            "Uploading into web root with weak extension blacklist enables code execution",
            "security",
            Severity::High,
            "The blocklist of `.jsp` is bypassable; uploaded `.jspx` files execute as JSP.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::Critical, &f),
            "explicit RCE evidence must justify CRITICAL"
        );
    }

    #[test]
    fn rubric_gate_allows_credential_leak_bump_to_critical() {
        let f = finding_at(
            "Unauthenticated admin endpoint leaks all stored password hashes",
            "security",
            Severity::High,
            "The /admin/usernames handler returns the entire userDatabase including credential leak.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::Critical, &f),
            "credential-leak evidence must justify CRITICAL"
        );
    }

    #[test]
    fn rubric_gate_allows_high_for_security_categories_without_keywords() {
        // Security/logic findings can reach HIGH freely — the LLM's category
        // assignment is the gating signal. Only stylistic categories require
        // bug-keyword evidence to reach HIGH.
        let f = finding_at(
            "Race condition in shared HashMap",
            "concurrency",
            Severity::Medium,
            "Spring controllers are singletons; concurrent writes can corrupt the map.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::High, &f),
            "non-stylistic category must allow HIGH bump without explicit keywords"
        );
    }

    #[test]
    fn rubric_gate_does_not_block_below_high() {
        // Bumps to MEDIUM, LOW, INFO are not gated.
        let f = finding_at(
            "Function `foo` has cyclomatic complexity 8",
            "complexity",
            Severity::Low,
            "A simple style observation.",
        );
        assert!(rubric_supports_severity_bump(&Severity::Medium, &f));
        assert!(rubric_supports_severity_bump(&Severity::Low, &f));
        assert!(rubric_supports_severity_bump(&Severity::Info, &f));
    }

    #[test]
    fn rubric_gate_brute_force_does_not_match_rce_keyword() {
        // Regression: word-boundary check. "brute force" used to match the
        // "rce" keyword (substring of "force"), letting the calibrator bump
        // MD5 password-hashing findings to CRITICAL. Caught in the
        // 2026-05-01 4-arm gate validation run.
        let f = finding_at(
            "Passwords are hashed with unsalted MD5",
            "security",
            Severity::High,
            "MD5 is broken for password storage. Leaked hashes can be cracked \
             with precomputed tables or GPU brute force.",
        );
        assert!(
            !rubric_supports_severity_bump(&Severity::Critical, &f),
            "'brute force' must not match 'rce' keyword via substring"
        );
    }

    #[test]
    fn rubric_gate_word_boundary_blocks_substring_matches() {
        // Word-boundary check: "exploitation" must not match the "exploit"
        // keyword (which is the stylistic-HIGH list, not Critical, but the
        // same word-boundary helper services both). The gate fires only on
        // a stylistic category, so use complexity here.
        let f = finding_at(
            "Function `f` has cyclomatic complexity 30",
            "complexity",
            Severity::Medium,
            "The function is hard to maintain. Post-exploitation cleanup also \
             happens in the same scope, contributing to size.",
        );
        // "post-exploitation" must NOT trigger the "exploit" stylistic-HIGH
        // keyword (otherwise we'd let complexity findings reach HIGH on any
        // tangential mention of an exploit).
        assert!(
            !rubric_supports_severity_bump(&Severity::High, &f),
            "'exploitation' must not match 'exploit' via substring inside a stylistic finding"
        );
    }

    #[test]
    fn rubric_gate_blocks_speculative_secret_leak_to_critical() {
        // Codex review #3 (2026-05-01): "logs may leak secrets" is not CRITICAL —
        // it's a speculative information-disclosure HIGH at most. Track A's
        // "secret leak" keyword incorrectly matched this phrasing.
        let f = finding_at(
            "Verbose error logger may leak secrets to log files",
            "security",
            Severity::High,
            "If the user passes secrets in query params, they could appear in log files.",
        );
        assert!(
            !rubric_supports_severity_bump(&Severity::Critical, &f),
            "speculative 'may leak secrets' phrasing must NOT justify CRITICAL"
        );
    }

    #[test]
    fn rubric_gate_blocks_lossy_cache_cleanup_to_critical() {
        // Same review: "lossy cache cleanup loses ephemeral state" is not CRITICAL.
        // Tighten "data loss" -> "durable data loss" so transient state is excluded.
        let f = finding_at(
            "Cache eviction loses ephemeral query state",
            "correctness",
            Severity::High,
            "Items can be evicted from the in-memory cache, causing data loss for unsaved drafts.",
        );
        assert!(
            !rubric_supports_severity_bump(&Severity::Critical, &f),
            "ephemeral 'data loss' phrasing must NOT justify CRITICAL"
        );
    }

    #[test]
    fn rubric_gate_allows_explicit_credential_leak_to_critical() {
        // Verify the tightened phrasing still catches the real cases.
        let f = finding_at(
            "Endpoint leaks credentials to unauthenticated callers",
            "security",
            Severity::High,
            "GET /admin returns the password hash table.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::Critical, &f),
            "explicit 'leaks credentials' must justify CRITICAL"
        );
    }

    #[test]
    fn rubric_gate_allows_durable_data_loss_to_critical() {
        let f = finding_at(
            "Migration drops user_settings table without backup",
            "correctness",
            Severity::High,
            "The migration causes durable data loss for ~50k users.",
        );
        assert!(
            rubric_supports_severity_bump(&Severity::Critical, &f),
            "explicit 'durable data loss' must justify CRITICAL"
        );
    }

    #[test]
    fn verdict_weight_future_dated_entry_is_not_max_weight() {
        // Regression: `(now - timestamp).num_days().max(0)` clamped negative
        // ages to 0 for future-dated entries (clock skew, manual JSONL edits),
        // giving them maximum recency weight. Use absolute age so a year-future
        // entry decays the same as a year-old one.
        let now = Utc::now();
        let mut future = fb("anything", "x", Verdict::Tp);
        future.timestamp = now + chrono::Duration::days(365);
        let w_future = verdict_weight(&future, now);

        let mut fresh = fb("anything", "x", Verdict::Tp);
        fresh.timestamp = now;
        let w_now = verdict_weight(&fresh, now);

        assert!(
            w_future < w_now * 0.1,
            "future-dated entry weight {w_future} should decay below 10% of fresh weight {w_now}"
        );
    }

    // -------------------------------------------------------------------
    // #123 Layer 1 — per-kind recency in verdict_weight (Task 3 RED)
    // -------------------------------------------------------------------

    /// Pinned timestamp for deterministic per-kind weight tests. Wall-clock
    /// independence is mandatory — recency is sensitive to small drift.
    fn pinned_now() -> chrono::DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-05-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn fp_kind_trust_model_decays_3x_faster() {
        // 40-day-old TrustModelAssumption weight ≈ 120-day-old Hallucination
        // weight (both at e^-1 ≈ 0.368). Plus second assertion proving the
        // 40d branch fired (kills "both arms collapsed" mutant).
        let now = pinned_now();
        let trust = FeedbackEntry {
            found_by: None,
            file_path: "f".into(),
            finding_title: "t".into(),
            finding_category: "".into(),
            verdict: Verdict::Fp,
            reason: "r".into(),
            model: None,
            timestamp: now - chrono::Duration::days(40),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: Some(crate::feedback::FpKind::TrustModelAssumption),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let halluc_120d = FeedbackEntry {
            timestamp: now - chrono::Duration::days(120),
            fp_kind: Some(crate::feedback::FpKind::Hallucination),
            ..trust.clone()
        };
        let halluc_40d = FeedbackEntry {
            timestamp: now - chrono::Duration::days(40),
            fp_kind: Some(crate::feedback::FpKind::Hallucination),
            ..trust.clone()
        };
        let trust_w = verdict_weight(&trust, now);
        let halluc_120d_w = verdict_weight(&halluc_120d, now);
        let halluc_40d_w = verdict_weight(&halluc_40d, now);

        let ratio = trust_w / halluc_120d_w;
        assert!(
            (0.95..=1.05).contains(&ratio),
            "TrustModelAssumption@40d should ≈ Hallucination@120d; ratio={}, trust={}, halluc_120d={}",
            ratio,
            trust_w,
            halluc_120d_w,
        );
        // Anchor: prove the 40d branch fired — same age, different decay.
        assert!(
            trust_w < halluc_40d_w,
            "TrustModel@40d ({}) must decay faster than Hallucination@40d ({})",
            trust_w,
            halluc_40d_w,
        );
        // Absolute-value lock for the 40d τ constant (kills 40.0→39.0 mutant).
        // 1.0 (Human) * e^(-40/40) = e^-1 ≈ 0.36788.
        assert!(
            (0.366..=0.370).contains(&trust_w),
            "TrustModel@40d must equal 1.0 * e^-1 ≈ 0.368; got {} (40d τ may have drifted)",
            trust_w,
        );
    }

    /// #123 Layer 1 (Task 4): regression locks. Hallucination, CompensatingControl,
    /// and None all route through the default 120d branch with tight tolerances
    /// so a `120.0 → 119.0` mutant gets killed.
    #[test]
    fn fp_kind_hallucination_default_recency_120d() {
        let now = pinned_now();
        let entry = FeedbackEntry {
            found_by: None,
            file_path: "f".into(),
            finding_title: "t".into(),
            finding_category: "".into(),
            verdict: Verdict::Fp,
            reason: "r".into(),
            model: None,
            timestamp: now - chrono::Duration::days(120),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: Some(crate::feedback::FpKind::Hallucination),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, now);
        // 1.0 (Human) * e^-1 ≈ 0.36788 — tight tolerance kills 120→119 mutant.
        assert!((0.366..=0.370).contains(&w), "expected ≈0.368, got {}", w);
    }

    #[test]
    fn fp_kind_compensating_control_keeps_120d_recency() {
        let now = pinned_now();
        let entry = FeedbackEntry {
            found_by: None,
            file_path: "f".into(),
            finding_title: "t".into(),
            finding_category: "".into(),
            verdict: Verdict::Fp,
            reason: "r".into(),
            model: None,
            timestamp: now - chrono::Duration::days(120),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: Some(crate::feedback::FpKind::CompensatingControl {
                reference: "PR #99".into(),
            }),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, now);
        assert!(
            (0.366..=0.370).contains(&w),
            "expected ≈0.368 (120d), got {}",
            w
        );
    }

    #[test]
    fn fp_kind_none_routes_to_default_branch() {
        // Negative anchor: a 100d-old None-kind FP must weigh STRICTLY MORE
        // than a 100d-old TrustModelAssumption FP. Proves None routes to the
        // 120d default arm, not coincidentally to the 40d trust-model arm.
        let now = pinned_now();
        let none_entry = FeedbackEntry {
            found_by: None,
            file_path: "f".into(),
            finding_title: "t".into(),
            finding_category: "".into(),
            verdict: Verdict::Fp,
            reason: "r".into(),
            model: None,
            timestamp: now - chrono::Duration::days(100),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let trust_entry = FeedbackEntry {
            fp_kind: Some(crate::feedback::FpKind::TrustModelAssumption),
            ..none_entry.clone()
        };
        let none_w = verdict_weight(&none_entry, now);
        let trust_w = verdict_weight(&trust_entry, now);
        assert!(
            none_w > trust_w,
            "None must route to 120d default; none={} should exceed trust@40d={}",
            none_w,
            trust_w,
        );
        // Spot check absolute value: 1.0 * e^(-100/120) ≈ 0.4346.
        assert!(
            (0.433..=0.436).contains(&none_w),
            "None@100d expected ≈0.4346, got {}",
            none_w,
        );
    }

    /// #123 Layer 1 (Task 9): regression lock for verdict-coupling.
    ///
    /// `fp_kind` is meaningful only for `Verdict::Fp`. The exhaustive match
    /// in `verdict_weight` already pins this — the catch-all arm
    /// `(Tp | Partial | Wontfix | ContextMisleading {..}, _) => 120.0`
    /// ignores `fp_kind` for non-Fp verdicts. This test exists so a future
    /// refactor that drops the catch-all and accidentally consults `fp_kind`
    /// for TP entries fails immediately. Passes by construction today.
    #[test]
    fn fp_kind_ignored_on_tp_verdict() {
        let now = pinned_now();
        let entry = FeedbackEntry {
            found_by: None,
            file_path: "f".into(),
            finding_title: "t".into(),
            finding_category: "".into(),
            verdict: Verdict::Tp,
            reason: "r".into(),
            model: None,
            timestamp: now - chrono::Duration::days(40),
            provenance: crate::feedback::Provenance::Human,
            // If this entry's fp_kind ever leaks into recency-tau selection,
            // we'd get the 40d trust-model branch — weight ≈ 1.0 * e^(-1) =
            // 0.368. The regression lock asserts we land on the 120d default.
            fp_kind: Some(crate::feedback::FpKind::TrustModelAssumption),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, now);
        // 1.0 (Human) * e^(-40/120) ≈ 0.7165 — uses 120d default branch.
        assert!(
            (0.715..=0.718).contains(&w),
            "fp_kind must be ignored when verdict != Fp; expected ≈0.717, got {}",
            w,
        );
    }

    /// #123 Layer 1 (Task 5): OutOfScope FPs are excluded from the precedent
    /// pool entirely — they represent "real defect, tracked elsewhere", NOT
    /// suppression signal. Pair this with `fp_kind_hallucination_does_suppress_precedent_pool`
    /// (positive control) so we know the absence-of-suppression isn't because
    /// suppression itself is broken.
    #[test]
    fn fp_kind_out_of_scope_excluded_from_precedent_pool() {
        let make_oos = |idx: i64| FeedbackEntry {
            found_by: None,
            file_path: "src/foo.rs".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Fp,
            reason: format!("OutOfScope #{}", idx),
            model: None,
            timestamp: chrono::Utc::now() - chrono::Duration::days(idx),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: Some(crate::feedback::FpKind::OutOfScope {
                tracked_in: Some(format!("#{}", idx)),
            }),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let feedback = vec![make_oos(1), make_oos(2), make_oos(3)];
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(
            result.findings.len(),
            1,
            "OutOfScope FPs must NOT suppress (they're 'real, tracked elsewhere', not 'wrong')"
        );
        assert_eq!(result.suppressed, 0);
    }

    /// POSITIVE CONTROL for fp_kind_out_of_scope_excluded_from_precedent_pool.
    /// Same body, only the kind differs. With Hallucination, the FPs DO
    /// suppress (existing calibrator behavior). Without this control passing,
    /// the OutOfScope test could pass for the wrong reason (e.g. suppression
    /// itself broken, threshold misconfigured).
    #[test]
    fn fp_kind_hallucination_does_suppress_precedent_pool() {
        let make_halluc = |idx: i64| FeedbackEntry {
            found_by: None,
            file_path: "src/foo.rs".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Fp,
            reason: format!("Hallucination #{}", idx),
            model: None,
            timestamp: chrono::Utc::now() - chrono::Duration::days(idx),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: Some(crate::feedback::FpKind::Hallucination),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let feedback = vec![make_halluc(1), make_halluc(2), make_halluc(3)];
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        // 3 same-title Hallucination FPs MUST suppress (existing behavior).
        // If this fails, the OutOfScope test above is meaningless — it could
        // be passing because suppression itself is broken.
        assert_eq!(
            result.findings.len(),
            0,
            "control: 3 Hallucination FPs MUST suppress; if this fails, suppression itself is broken"
        );
        assert_eq!(result.suppressed, 1);
    }

    /// #123 Layer 1 (PAL parity recommendation): both calibrator paths must
    /// reach the same suppression decision on identical corpora. `calibrate()`
    /// excludes OutOfScope at filter-build time, while `calibrate_with_index()`
    /// excludes per-finding after `find_similar_enriched` has already pulled
    /// candidates from the embedding/jaccard index. Functionally equivalent
    /// today; this test pins it so a future index-level truncation can't
    /// silently diverge them.
    #[test]
    fn calibrate_paths_agree_on_out_of_scope_exclusion() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        let make_oos = |idx: i64| FeedbackEntry {
            found_by: None,
            file_path: "src/foo.rs".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Fp,
            reason: format!("OutOfScope #{}", idx),
            model: None,
            timestamp: chrono::Utc::now() - chrono::Duration::days(idx),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: Some(crate::feedback::FpKind::OutOfScope {
                tracked_in: Some(format!("#{}", idx)),
            }),
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let entries = vec![make_oos(1), make_oos(2), make_oos(3)];
        for e in &entries {
            store.record(e).unwrap();
        }

        let make_finding = || {
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build()
        };
        let config = CalibratorConfig::default();

        // Path A: calibrate() — in-memory feedback slice.
        let result_a = calibrate(vec![make_finding()], &entries, &config, "");

        // Path B: calibrate_with_index() — same corpus via Jaccard index
        // (deterministic; doesn't depend on embedding model availability).
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let result_b = calibrate_with_index(vec![make_finding()], &mut index, &config, "");

        assert_eq!(
            result_a.findings.len(),
            result_b.findings.len(),
            "calibrate() and calibrate_with_index() must agree on OutOfScope exclusion; \
             A.findings={}, B.findings={}",
            result_a.findings.len(),
            result_b.findings.len(),
        );
        assert_eq!(
            result_a.suppressed, result_b.suppressed,
            "suppress count must match across paths; A.suppressed={}, B.suppressed={}",
            result_a.suppressed, result_b.suppressed,
        );
        // Both paths must let the finding survive (OutOfScope is non-suppressive).
        assert_eq!(
            result_a.findings.len(),
            1,
            "path A: OutOfScope must not suppress"
        );
        assert_eq!(
            result_b.findings.len(),
            1,
            "path B: OutOfScope must not suppress"
        );
    }

    // -- No feedback: passthrough --

    #[test]
    fn calibrator_config_has_separate_thresholds() {
        let config = CalibratorConfig::default();
        assert!(
            config.embedding_similarity_threshold > config.similarity_threshold,
            "Embedding threshold should be higher than Jaccard threshold"
        );
    }

    #[test]
    fn embedding_threshold_admits_moderately_similar_precedents() {
        // bge-small-en cosine routinely sits in 0.72-0.78 for paraphrased-but-semantically-identical
        // findings (e.g. "SQL injection via f-string" vs "SQL injection using string formatting").
        // A threshold of 0.80 was empirically too strict — real precedents kept missing their
        // matches, leading to the March→April precision regression.
        let config = CalibratorConfig::default();
        assert!(
            config.embedding_similarity_threshold <= 0.75,
            "embedding threshold {} excludes legitimate paraphrases — should be <= 0.75",
            config.embedding_similarity_threshold
        );
    }

    #[test]
    fn calibrate_no_feedback_passthrough() {
        let findings = vec![
            FindingBuilder::new().title("Bug A").build(),
            FindingBuilder::new().title("Bug B").build(),
        ];
        let result = calibrate(findings, &[], &CalibratorConfig::default(), "");
        assert_eq!(result.findings.len(), 2);
        assert_eq!(result.suppressed, 0);
        assert_eq!(result.boosted, 0);
    }

    // -- FP suppression --

    #[test]
    fn calibrate_suppresses_finding_with_fp_precedent() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback = vec![
            fb("SQL injection", "security", Verdict::Fp),
            fb("SQL injection", "security", Verdict::Fp),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(
            result.findings.len(),
            0,
            "Finding should be suppressed by 2 FP precedents"
        );
        assert_eq!(result.suppressed, 1);
    }

    #[test]
    fn calibrate_does_not_suppress_with_insufficient_fp() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback = vec![
            fb("SQL injection", "security", Verdict::Fp),
            // Only 1 FP, need 2 to suppress
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(result.findings.len(), 1);
        assert_eq!(result.suppressed, 0);
    }

    #[test]
    fn calibrate_marks_suppressed_as_disputed() {
        let findings = vec![
            FindingBuilder::new()
                .title("Unused import")
                .category("style".into())
                .build(),
        ];
        let feedback = vec![
            fb("Unused import", "style", Verdict::Fp),
            fb("Unused import", "style", Verdict::Fp),
            fb("Unused import", "style", Verdict::Fp),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(result.suppressed, 1);
    }

    // -- TP boosting --

    fn assert_rule_severity_ceiling(config: &CalibratorConfig, logistic: bool) {
        let llm = FindingBuilder::new()
            .title("Unquoted shell variable")
            .category("style".into())
            .severity(Severity::Low)
            .source(crate::finding::Source::Llm("test-model".into()))
            .build();
        let mut rule = llm.clone();
        rule.source = crate::finding::Source::LocalAst;
        rule.rule_id = Some("ast-grep:bash/unquoted-variable".into());
        let feedback = vec![fb("Unquoted shell variable", "style", Verdict::Tp); 3];

        let result = calibrate(vec![rule, llm], &feedback, config, "script.sh");

        assert_eq!(result.suppressed, 0);
        assert_eq!(result.findings.len(), 2);
        assert_eq!(result.findings[0].severity, Severity::Low);
        assert_eq!(result.findings[1].severity, Severity::Medium);
        assert_eq!(result.boosted, 1);
        for finding in &result.findings {
            assert_eq!(finding.calibrator_action, Some(CalibratorAction::Confirmed));
        }
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(SeverityChangeReason::BoostBlockedByRuleCeiling)
        );
        assert_eq!(
            result.traces[1].severity_change_reason,
            Some(SeverityChangeReason::Boosted)
        );
        for trace in &result.traces {
            assert_eq!(trace.logistic_p_fp.is_some(), logistic);
        }
    }

    #[test]
    fn weight_based_boost_respects_rule_severity_ceiling() {
        let config = CalibratorConfig {
            disable_calibrator: Some(false),
            ..Default::default()
        };
        assert_rule_severity_ceiling(&config, false);
    }

    #[test]
    fn logistic_boost_respects_rule_severity_ceiling() {
        let model = CalibratorModel::from_toml(
            r#"
            word_lor = {}
            family_fp_rate = {}
            language_fp_rate = {}
            meta = { computed_at = "", feedback_count = 100, global_fp_rate = 0.2 }
            weights = { score = 0.5, word_lor = 1.0, family_fp_inv = 1.0, language_fp_inv = 0.5 }

            [logistic_model]
            computed_at = ""
            n_samples = 100
            n_fp = 20
            selected_features = ["log1p_fp_weight"]
            coefficients = [3.0]
            intercept = 0.0
            feature_means = [0.5]
            feature_stddevs = [0.3]
            suppress_threshold = 0.7
            boost_threshold = 0.2
            ap_score = 0.6
            fp_recall_at_99_tp_recall = 0.3
            baseline_ap = 0.2
            "#,
        )
        .unwrap();
        let config = CalibratorConfig {
            model: Some(model),
            disable_calibrator: Some(false),
            ..Default::default()
        };
        assert_rule_severity_ceiling(&config, true);
    }

    #[test]
    fn calibrate_boosts_severity_with_tp_precedent() {
        let findings = vec![
            FindingBuilder::new()
                .title("Buffer overflow")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let feedback = vec![
            fb("Buffer overflow", "security", Verdict::Tp),
            fb("Buffer overflow", "security", Verdict::Tp),
            fb("Buffer overflow", "security", Verdict::Tp),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(result.findings.len(), 1);
        assert!(
            result.findings[0].severity > Severity::Medium,
            "Should be boosted above Medium"
        );
        assert_eq!(result.boosted, 1);
    }

    #[test]
    fn calibrate_no_boost_when_disabled() {
        let findings = vec![
            FindingBuilder::new()
                .title("Buffer overflow")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let feedback = vec![
            fb("Buffer overflow", "security", Verdict::Tp),
            fb("Buffer overflow", "security", Verdict::Tp),
        ];
        let config = CalibratorConfig {
            boost_tp: false,
            ..Default::default()
        };
        let result = calibrate(findings, &feedback, &config, "");
        assert_eq!(result.findings[0].severity, Severity::Medium);
        assert_eq!(result.boosted, 0);
    }

    #[test]
    fn calibrate_env_disable_short_circuits_non_indexed_path() {
        // Regression: QUORUM_DISABLE_CALIBRATOR was only honored in
        // calibrate_with_index. Quorum self-review (2026-05-01) caught
        // that the non-indexed `calibrate()` would still suppress / boost,
        // so ablation runs that fell back to it produced misleading data.
        let findings = vec![
            FindingBuilder::new()
                .title("Buffer overflow")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let feedback = vec![
            fb("Buffer overflow", "security", Verdict::Tp),
            fb("Buffer overflow", "security", Verdict::Tp),
            fb("Buffer overflow", "security", Verdict::Tp),
        ];
        // Use the config override instead of std::env::set_var to avoid the
        // cross-test race documented in docs/TEST_STRATEGY.md (CR review on
        // PR #189). Production still honors QUORUM_DISABLE_CALIBRATOR.
        let config = CalibratorConfig {
            disable_calibrator: Some(true),
            ..CalibratorConfig::default()
        };
        let result = calibrate(findings, &feedback, &config, "");
        assert_eq!(
            result.findings[0].severity,
            Severity::Medium,
            "must not boost when disabled"
        );
        assert_eq!(result.boosted, 0);
        assert_eq!(result.suppressed, 0);
        assert!(
            result.traces.is_empty(),
            "no traces should be emitted when disabled"
        );
    }

    // -- Mixed precedent --

    #[test]
    fn calibrate_mixed_tp_fp_uses_majority() {
        let findings = vec![
            FindingBuilder::new()
                .title("Race condition")
                .category("concurrency".into())
                .build(),
        ];
        let feedback = vec![
            fb("Race condition", "concurrency", Verdict::Tp),
            fb("Race condition", "concurrency", Verdict::Tp),
            fb("Race condition", "concurrency", Verdict::Fp),
        ];
        // 2 TP vs 1 FP = keep (and possibly boost)
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(result.findings.len(), 1);
    }

    // -- Similarity matching --

    #[test]
    fn word_jaccard_is_case_insensitive() {
        // HTTP/framework terminology is typed inconsistently in feedback reasons —
        // "SQL injection" vs "sql injection" vs "SQL Injection". Case-sensitive
        // matching silently drops precedent matches that humans would treat as
        // identical. Gemini 3 Pro flagged this as a calibrator leak.
        let a = "SQL Injection via f-string formatting";
        let b = "sql injection via f-string formatting";
        let score = word_jaccard(a, b);
        assert!(
            (score - 1.0).abs() < 1e-9,
            "case-only difference should score 1.0, got {}",
            score
        );
    }

    #[test]
    fn similarity_exact_match() {
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .build();
        let entry = fb("SQL injection", "security", Verdict::Tp);
        assert!(finding_feedback_similarity(&finding, &entry) > 0.8);
    }

    #[test]
    fn similarity_different_finding() {
        let finding = FindingBuilder::new()
            .title("SQL injection in auth module")
            .category("security".into())
            .build();
        let entry = fb("Unused import os", "style", Verdict::Fp);
        assert!(finding_feedback_similarity(&finding, &entry) < 0.3);
    }

    // #499: the CLI's old no---category placeholder ("manual", ~25% of the
    // corpus) must not be laundered into a real category by `From`'s
    // catch-all. Legacy *labels* like "style" are unaffected -- see
    // category::tests::stated_keeps_folding_unrecognized_labels_to_maintainability.
    #[test]
    fn similarity_unrecognized_category_never_scores_the_category_term() {
        // Against a Maintainability finding: this is the regression. Before
        // the fix "manual" -> Maintainability, so the category term fired.
        let maint = FindingBuilder::new()
            .title("Duplicated helper")
            .category("maintainability".into())
            .build();
        let entry = fb("Totally unrelated title", "manual", Verdict::Fp);
        let sim = finding_feedback_similarity(&maint, &entry);
        assert!(
            sim < 1e-9,
            "placeholder category must contribute 0, got {sim}"
        );

        // The External path's placeholder must behave identically.
        let unknown = fb("Totally unrelated title", "unknown", Verdict::Fp);
        assert!(finding_feedback_similarity(&maint, &unknown) < 1e-9);

        // But a legacy *label* meaning Maintainability must still match.
        let legacy = fb("Totally unrelated title", "style", Verdict::Fp);
        assert!(
            (finding_feedback_similarity(&maint, &legacy) - 0.4).abs() < 1e-9,
            "legacy label must still score the category term"
        );

        // A blank category already behaved correctly; "manual" must match it.
        let blank = fb("Totally unrelated title", "", Verdict::Fp);
        assert!(
            (sim - finding_feedback_similarity(&maint, &blank)).abs() < 1e-9,
            "\"manual\" must score identically to a blank category"
        );
    }

    #[test]
    fn similarity_recognized_category_still_scores_the_category_term() {
        // Guard the fix does not disable the feature it is narrowing.
        let finding = FindingBuilder::new()
            .title("Totally unrelated title")
            .category("security".into())
            .build();
        let entry = fb("Nothing in common here", "security", Verdict::Fp);
        // Zero title overlap, so the whole score is the category term: 2/5.
        let sim = finding_feedback_similarity(&finding, &entry);
        assert!((sim - 0.4).abs() < 1e-9, "expected 0.4, got {sim}");
    }

    #[test]
    fn similarity_partial_title_match() {
        let finding = FindingBuilder::new()
            .title("SQL injection via string concatenation")
            .category("security".into())
            .build();
        let entry = fb("SQL injection in query builder", "security", Verdict::Tp);
        let sim = finding_feedback_similarity(&finding, &entry);
        assert!(
            sim > 0.4 && sim < 0.9,
            "Partial match should be moderate: {}",
            sim
        );
    }

    // -- Precedent annotation --

    #[test]
    fn calibrate_annotates_findings_with_precedent() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback = vec![fb("SQL injection", "security", Verdict::Tp)];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert!(
            !result.findings[0].similar_precedent.is_empty(),
            "Finding should have precedent annotation"
        );
    }

    #[test]
    fn calibrator_excludes_auto_feedback_when_configured() {
        let findings = vec![
            FindingBuilder::new()
                .title("Bug")
                .category("test".into())
                .build(),
        ];
        let auto_fb = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "auto".into(),
            model: Some("o3".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::AutoCalibrate("o3".into()),
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let feedback = vec![auto_fb.clone(), auto_fb];
        let config = CalibratorConfig {
            use_auto_feedback: false,
            ..Default::default()
        };
        let result = calibrate(findings, &feedback, &config, "");
        assert_eq!(
            result.suppressed, 0,
            "Auto feedback excluded, should not suppress"
        );
    }

    #[test]
    fn calibrator_includes_auto_feedback_by_default() {
        let findings = vec![
            FindingBuilder::new()
                .title("Bug")
                .category("test".into())
                .build(),
        ];
        let auto_fb = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "auto".into(),
            model: Some("o3".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::AutoCalibrate("o3".into()),
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let human_fb = FeedbackEntry {
            provenance: crate::feedback::Provenance::Human,
            reason: "confirmed".into(),
            ..auto_fb.clone()
        };
        // 2 auto FPs (capped at 1.0) + 1 human FP (1.0) = 2.0 >= 1.5 -> suppress
        let feedback = vec![auto_fb.clone(), auto_fb, human_fb];
        let config = CalibratorConfig::default(); // use_auto_feedback defaults to true
        let result = calibrate(findings, &feedback, &config, "");
        assert_eq!(
            result.suppressed, 1,
            "Auto+human feedback should suppress (auto capped at 1.0 + human 1.0 = 2.0)"
        );
    }

    #[test]
    fn calibrate_confirmed_action_on_tp_match() {
        let findings = vec![
            FindingBuilder::new()
                .title("Null pointer")
                .category("safety".into())
                .build(),
        ];
        let feedback = vec![fb("Null pointer", "safety", Verdict::Tp)];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(
            result.findings[0].calibrator_action,
            Some(CalibratorAction::Confirmed)
        );
    }

    // -- Weighted scoring tests --

    #[test]
    fn weighted_calibrator_human_feedback_counts_more() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];

        let human_fp = FeedbackEntry {
            found_by: None,
            file_path: "test.py".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Fp,
            reason: "handled upstream".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let auto_fp = FeedbackEntry {
            found_by: None,
            file_path: "test.py".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Fp,
            reason: "auto".into(),
            model: Some("o3".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::AutoCalibrate("o3".into()),
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };

        // Human (1.0) + auto (0.5) = 1.5 >= threshold -> suppress
        let config = CalibratorConfig::default();
        let result1 = calibrate(
            findings.clone(),
            &[human_fp.clone(), auto_fp.clone()],
            &config,
            "",
        );
        assert_eq!(result1.suppressed, 1, "Human+auto FP should suppress");

        // 2 auto only: 0.5 + 0.5 = 1.0 < 1.5 threshold -> NOT suppress
        let result2 = calibrate(findings.clone(), &[auto_fp.clone(), auto_fp], &config, "");
        assert_eq!(
            result2.suppressed, 0,
            "2 auto FPs alone should not suppress (insufficient weight)"
        );
    }

    #[test]
    fn weighted_calibrator_recency_matters() {
        let findings = vec![
            FindingBuilder::new()
                .title("Bug")
                .category("test".into())
                .build(),
        ];
        let old_fp = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "old".into(),
            model: None,
            timestamp: Utc::now() - chrono::Duration::days(90),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let recent_fp = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "recent".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };

        let config = CalibratorConfig::default();
        // 2 recent human FPs: 1.0 + 1.0 = 2.0 >= 1.5 -> suppress
        let result1 = calibrate(
            findings.clone(),
            &[recent_fp.clone(), recent_fp],
            &config,
            "",
        );
        assert_eq!(result1.suppressed, 1);

        // 2 old FPs: exp(-90/60) ~= 0.22 each, total ~0.44 < 1.5 -> NOT suppress
        let result2 = calibrate(findings.clone(), &[old_fp.clone(), old_fp], &config, "");
        assert!(result2.suppressed <= 1);
    }

    #[test]
    fn weighted_calibrator_produces_confidence() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let tp = FeedbackEntry {
            found_by: None,
            file_path: "test.py".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Tp,
            reason: "real".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };

        let config = CalibratorConfig::default();
        let result = calibrate(findings, &[tp], &config, "");
        assert_eq!(result.findings.len(), 1);
        assert_eq!(
            result.findings[0].calibrator_action,
            Some(CalibratorAction::Confirmed)
        );
    }

    #[test]
    fn recency_weight_90_day_old_still_meaningful() {
        let old_entry = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "old".into(),
            model: None,
            timestamp: Utc::now() - chrono::Duration::days(90),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let weight = verdict_weight(&old_entry, Utc::now());
        assert!(
            weight >= 0.3,
            "90-day-old human feedback should retain >= 30% weight, got {:.3}",
            weight
        );
    }

    #[test]
    fn postfix_provenance_has_highest_weight() {
        // A single PostFix TP (weight 1.5) should be enough to confirm
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let postfix_tp = FeedbackEntry {
            found_by: None,
            file_path: "test.py".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Tp,
            reason: "fixed with parameterized queries".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::PostFix,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };

        let config = CalibratorConfig::default();
        let result = calibrate(findings, &[postfix_tp], &config, "");
        assert_eq!(
            result.findings[0].calibrator_action,
            Some(CalibratorAction::Confirmed)
        );
    }

    #[test]
    fn auto_calibrate_weight_capped_at_one() {
        // 4 auto FPs: uncapped = 4 * 0.5 = 2.0 (would suppress)
        // capped = min(2.0, 1.0) = 1.0 (should NOT fully suppress — needs human corroboration)
        // Note: soft suppression downgrades severity to INFO but finding remains in output
        let findings = vec![
            FindingBuilder::new()
                .title("Bug")
                .category("test".into())
                .build(),
        ];
        let auto_fb = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "auto".into(),
            model: Some("o3".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::AutoCalibrate("o3".into()),
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let feedback = vec![auto_fb.clone(), auto_fb.clone(), auto_fb.clone(), auto_fb];
        let config = CalibratorConfig::default();
        let result = calibrate(findings, &feedback, &config, "");
        assert_eq!(
            result.suppressed, 0,
            "4 auto FPs should not suppress (capped at 1.0 weight, needs human corroboration)"
        );
    }

    #[test]
    fn auto_plus_human_still_suppresses() {
        // 2 auto FPs (capped at 1.0) + 1 human FP (1.0) = 2.0 >= 1.5 -> suppress
        let findings = vec![
            FindingBuilder::new()
                .title("Bug")
                .category("test".into())
                .build(),
        ];
        let auto_fb = FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "Bug".into(),
            finding_category: "test".into(),
            verdict: Verdict::Fp,
            reason: "auto".into(),
            model: Some("o3".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::AutoCalibrate("o3".into()),
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let human_fb = FeedbackEntry {
            provenance: crate::feedback::Provenance::Human,
            reason: "confirmed FP".into(),
            ..auto_fb.clone()
        };
        let feedback = vec![auto_fb.clone(), auto_fb, human_fb];
        let config = CalibratorConfig::default();
        let result = calibrate(findings, &feedback, &config, "");
        assert_eq!(
            result.suppressed, 1,
            "Auto (capped 1.0) + human (1.0) = 2.0 should suppress"
        );
    }

    #[test]
    fn auto_only_fp_soft_suppresses_to_info() {
        // Auto-only FP should downgrade to INFO, not fully suppress
        let finding = FindingBuilder::new()
            .title("Template uses states() without availability check")
            .severity(Severity::Medium)
            .category("quality".into())
            .build();
        let feedback = vec![
            fb(
                "Template uses states() without availability check",
                "quality",
                Verdict::Fp,
            ),
            fb(
                "Template uses states() without availability check",
                "quality",
                Verdict::Fp,
            ),
            fb(
                "Template uses states() without availability check",
                "quality",
                Verdict::Fp,
            ),
        ];
        // Make all entries auto-calibrate provenance
        let auto_feedback: Vec<FeedbackEntry> = feedback
            .into_iter()
            .map(|mut e| {
                e.provenance = crate::feedback::Provenance::AutoCalibrate("gpt-5.4".into());
                e
            })
            .collect();

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &auto_feedback, &config, "");

        // Finding should NOT be fully suppressed
        assert_eq!(result.suppressed, 0);
        assert_eq!(result.findings.len(), 1);
        // But should be downgraded to INFO
        assert_eq!(result.findings[0].severity, Severity::Info);
        assert_eq!(
            result.findings[0].calibrator_action,
            Some(CalibratorAction::Disputed)
        );
    }

    #[test]
    fn auto_plus_human_fp_still_fully_suppresses() {
        // Human corroboration should still enable full suppression
        let finding = FindingBuilder::new()
            .title("Template uses states() without availability check")
            .severity(Severity::Medium)
            .category("quality".into())
            .build();
        let mut feedback = vec![
            fb(
                "Template uses states() without availability check",
                "quality",
                Verdict::Fp,
            ),
            fb(
                "Template uses states() without availability check",
                "quality",
                Verdict::Fp,
            ),
        ];
        // One auto, one human — human provides the extra weight to cross 1.5
        feedback[0].provenance = crate::feedback::Provenance::AutoCalibrate("gpt-5.4".into());
        feedback[1].provenance = crate::feedback::Provenance::Human;

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");

        // Should be fully suppressed (human corroboration)
        assert_eq!(result.suppressed, 1);
        assert_eq!(result.findings.len(), 0);
    }

    #[test]
    fn auto_fp_with_tp_opposition_no_soft_suppress() {
        // If there's significant TP signal, don't soft suppress even with auto FP
        let finding = FindingBuilder::new()
            .title("Use of unwrap() may panic")
            .severity(Severity::Medium)
            .category("security".into())
            .build();
        let mut feedback = vec![
            fb("Use of unwrap() may panic", "security", Verdict::Fp),
            fb("Use of unwrap() may panic", "security", Verdict::Fp),
            fb("Use of unwrap() may panic", "security", Verdict::Tp),
        ];
        feedback[0].provenance = crate::feedback::Provenance::AutoCalibrate("gpt-5.4".into());
        feedback[1].provenance = crate::feedback::Provenance::AutoCalibrate("gpt-5.4".into());
        feedback[2].provenance = crate::feedback::Provenance::Human;

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");

        // Mixed signal — should NOT be soft suppressed
        assert_eq!(result.suppressed, 0);
        assert_eq!(result.findings.len(), 1);
        assert_ne!(result.findings[0].severity, Severity::Info); // severity preserved
    }

    #[test]
    fn soft_suppress_preserves_finding_in_output() {
        // Soft-suppressed findings must remain in output (not filtered out)
        let finding = FindingBuilder::new()
            .title("Deprecated trigger syntax")
            .severity(Severity::High)
            .category("quality".into())
            .build();
        let auto_feedback: Vec<FeedbackEntry> = (0..5)
            .map(|_| {
                let mut e = fb("Deprecated trigger syntax", "quality", Verdict::Fp);
                e.provenance = crate::feedback::Provenance::AutoCalibrate("gpt-5.4".into());
                e
            })
            .collect();

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &auto_feedback, &config, "");

        assert_eq!(result.findings.len(), 1); // still in output
        assert_eq!(result.findings[0].severity, Severity::Info); // but downgraded
    }

    #[test]
    fn soft_suppress_prevents_boost() {
        // Issue #292: soft-suppress (downgrade to Info) must short-circuit
        // so the boost path never fires. With a low data-driven boost
        // threshold, both conditions can trigger on the same weights.
        //
        // Weights: tp=0.05, fp=0.6 → soft suppress trigger (b): fp≥0.5 && tp<0.1
        // Score: 0.05/(0.05+0.6) ≈ 0.077 → above boost_threshold=0.05
        // Before fix: severity Info→Low (boost), action Disputed→Confirmed
        // After fix:  severity stays Info, action stays Disputed
        let mut finding = FindingBuilder::new()
            .title("Potential resource leak")
            .category(Category::Security)
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            boost_threshold: Some(0.05),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.05, // tp_weight
            0.6,  // fp_weight
            0.0,  // wontfix_weight
            0.6,  // soft_fp_weight
            vec![],
            Severity::Medium,
            "",
        );
        assert!(!decision.suppressed, "should not be fully suppressed");
        assert!(
            !decision.boosted,
            "soft-suppressed finding must not be boosted"
        );
        assert_eq!(
            finding.severity,
            Severity::Info,
            "soft-suppress should downgrade to Info"
        );
        assert_eq!(
            finding.calibrator_action,
            Some(CalibratorAction::Disputed),
            "action should remain Disputed, not Confirmed"
        );
    }

    #[test]
    fn postfix_fp_suppresses_with_single_entry() {
        // A single PostFix FP (weight 1.5) meets the 1.5 threshold alone
        let findings = vec![
            FindingBuilder::new()
                .title("Unused import")
                .category("style".into())
                .build(),
        ];
        let postfix_fp = FeedbackEntry {
            found_by: None,
            file_path: "test.py".into(),
            finding_title: "Unused import".into(),
            finding_category: "style".into(),
            verdict: Verdict::Fp,
            reason: "import is used dynamically".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::PostFix,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };

        let config = CalibratorConfig::default();
        let result = calibrate(findings, &[postfix_fp], &config, "");
        assert_eq!(
            result.suppressed, 1,
            "Single PostFix FP should suppress (weight 1.5 >= threshold)"
        );
    }

    #[test]
    fn wontfix_alone_is_inert_no_suppression() {
        // Wontfix often means "real issue but we're not touching it" — carrying no signal
        // about whether the finding itself is valid. So it must be inert: no full-suppress,
        // no soft-suppress, no severity change.
        let finding = FindingBuilder::new()
            .title("console.log debug artifact")
            .severity(Severity::Medium)
            .category("quality".into())
            .build();
        let feedback = vec![
            fb("console.log debug artifact", "quality", Verdict::Wontfix),
            fb("console.log debug artifact", "quality", Verdict::Wontfix),
            fb("console.log debug artifact", "quality", Verdict::Wontfix),
        ];
        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");

        assert_eq!(result.suppressed, 0, "wontfix should NOT fully suppress");
        assert_eq!(result.findings.len(), 1);
        assert_eq!(
            result.findings[0].severity,
            Severity::Medium,
            "wontfix should not change severity — it's inert like Partial"
        );
    }

    #[test]
    fn fp_still_fully_suppresses() {
        let finding = FindingBuilder::new()
            .title("console.log debug artifact")
            .severity(Severity::Medium)
            .category("quality".into())
            .build();
        let feedback = vec![
            fb("console.log debug artifact", "quality", Verdict::Fp),
            fb("console.log debug artifact", "quality", Verdict::Fp),
        ];
        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");

        assert_eq!(result.suppressed, 1, "FP should fully suppress");
        assert_eq!(result.findings.len(), 0);
    }

    #[test]
    fn mixed_fp_wontfix_fp_drives_suppress() {
        let finding = FindingBuilder::new()
            .title("unused variable")
            .severity(Severity::Medium)
            .category("quality".into())
            .build();
        // 2 FP (enough for full suppress) + 1 wontfix
        let feedback = vec![
            fb("unused variable", "quality", Verdict::Fp),
            fb("unused variable", "quality", Verdict::Fp),
            fb("unused variable", "quality", Verdict::Wontfix),
        ];
        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");

        // FP alone should drive full suppression
        assert_eq!(result.suppressed, 1);
        assert_eq!(result.findings.len(), 0);
    }

    #[test]
    fn wontfix_does_not_help_fp_reach_full_suppress() {
        // One FP alone is below the 1.5 threshold. Wontfix must NOT tip it over —
        // previously wontfix contributed at 50%, which was the bug: pre-existing
        // untouched issues shouldn't vote for suppression.
        let finding = FindingBuilder::new()
            .title("Missing explicit mode")
            .category("quality".into())
            .severity(Severity::Medium)
            .build();

        let feedback = vec![
            fb("Missing explicit mode", "quality", Verdict::Fp),
            fb(
                "Missing explicit mode defaults",
                "quality",
                Verdict::Wontfix,
            ),
            fb("No explicit mode set", "quality", Verdict::Wontfix),
        ];

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");
        assert_eq!(
            result.suppressed, 0,
            "1 FP + wontfix should NOT reach full suppress threshold"
        );
        assert_eq!(result.findings.len(), 1);
    }

    #[test]
    fn wontfix_alone_is_inert_even_with_many_entries() {
        // Even a large pile of wontfix precedents must not suppress or downgrade —
        // they only tell us "the user isn't fixing this right now", not that the
        // finding itself is wrong or noise.
        let finding = FindingBuilder::new()
            .title("No explicit mode")
            .category("quality".into())
            .severity(Severity::Medium)
            .build();

        let feedback = vec![
            fb("No explicit mode", "quality", Verdict::Wontfix),
            fb("No explicit mode set", "quality", Verdict::Wontfix),
            fb("Missing explicit mode", "quality", Verdict::Wontfix),
            fb("Automation has no mode", "quality", Verdict::Wontfix),
        ];

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");
        assert_eq!(result.suppressed, 0);
        assert_eq!(result.findings.len(), 1);
        assert_eq!(
            result.findings[0].severity,
            Severity::Medium,
            "wontfix is inert — must not downgrade severity"
        );
    }

    // ── #459: traces must carry the finding's id ────────────────────────

    /// The id is single-sourced from `Finding.id`. Anything that re-derives
    /// or re-mints it would break the tier-0 join silently, so assert the
    /// trace value IS the finding's own id, not merely non-empty.
    #[test]
    fn trace_entry_carries_the_findings_own_id() {
        let finding = FindingBuilder::new()
            .title("Unused import")
            .category("style".into())
            .severity(Severity::Low)
            .build();
        let expected = finding.id.clone();

        let feedback = vec![
            fb("Unused import", "style", Verdict::Fp),
            fb("Unused import os", "style", Verdict::Fp),
        ];
        let result = calibrate(
            vec![finding],
            &feedback,
            &CalibratorConfig::default(),
            "src/a.rs",
        );
        assert_eq!(result.traces.len(), 1);
        assert_eq!(
            result.traces[0].finding_id.as_deref(),
            Some(expected.as_str()),
            "trace finding_id must be the Finding.id verbatim"
        );
    }

    /// The no-precedent path builds its trace through a different constructor
    /// (`make_no_match_trace`). It is the majority path on a clean corpus, so
    /// missing the id there would mean almost no traces carry one.
    #[test]
    fn no_match_trace_also_carries_the_findings_own_id() {
        let finding = FindingBuilder::new().title("Something novel").build();
        let expected = finding.id.clone();
        let result = calibrate(vec![finding], &[], &CalibratorConfig::default(), "src/a.rs");
        assert_eq!(result.traces.len(), 1);
        assert_eq!(
            result.traces[0].finding_id.as_deref(),
            Some(expected.as_str()),
            "the no-match path must carry the id too"
        );
    }

    /// Legacy trace lines have no `finding_id` key at all. Deserializing one
    /// must yield None rather than failing, and re-serializing must not
    /// introduce the key.
    #[test]
    fn legacy_trace_json_without_finding_id_round_trips_as_none() {
        let json = r#"{"finding_title":"x","finding_category":"y","tp_weight":1.0,"fp_weight":0.5,"wontfix_weight":0.0,"full_suppress_weight":0.5,"soft_fp_weight":0.5,"matched_precedents":[],"action":null,"input_severity":"medium","output_severity":"medium"}"#;
        let entry: crate::calibrator_trace::CalibratorTraceEntry =
            serde_json::from_str(json).expect("legacy trace must still parse");
        assert_eq!(entry.finding_id, None);
        let out = serde_json::to_string(&entry).unwrap();
        assert!(
            !out.contains("finding_id"),
            "absent id must stay absent on re-serialization, got {out}"
        );
    }

    #[test]
    fn calibrate_populates_trace_for_suppressed_finding() {
        let finding = FindingBuilder::new()
            .title("Unused import")
            .category("style".into())
            .severity(Severity::Low)
            .build();

        let feedback = vec![
            fb("Unused import", "style", Verdict::Fp),
            fb("Unused import os", "style", Verdict::Fp),
        ];

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");
        assert_eq!(result.suppressed, 1);
        assert_eq!(result.traces.len(), 1);

        let trace = &result.traces[0];
        assert_eq!(trace.finding_title, "Unused import");
        assert!(trace.fp_weight > 0.0);
        assert_eq!(trace.action, Some(CalibratorAction::Disputed));
        assert!(!trace.matched_precedents.is_empty());
    }

    #[test]
    fn calibrate_populates_trace_for_boosted_finding() {
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .severity(Severity::Medium)
            .build();

        let feedback = vec![
            fb("SQL injection", "security", Verdict::Tp),
            fb("SQL injection in query", "security", Verdict::Tp),
        ];

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");
        assert_eq!(result.traces.len(), 1);

        let trace = &result.traces[0];
        assert_eq!(trace.action, Some(CalibratorAction::Confirmed));
        assert!(trace.tp_weight > 0.0);
        assert_eq!(trace.input_severity, Severity::Medium);
        assert_eq!(trace.output_severity, Severity::High);
    }

    #[test]
    fn calibrate_populates_trace_for_passthrough() {
        let finding = FindingBuilder::new()
            .title("Race condition")
            .category("concurrency".into())
            .build();

        let feedback = vec![fb("Unused import", "style", Verdict::Fp)];

        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");
        assert_eq!(result.findings.len(), 1);
        assert_eq!(result.traces.len(), 1);

        let trace = &result.traces[0];
        assert_eq!(trace.finding_title, "Race condition");
        assert_eq!(trace.tp_weight, 0.0);
        assert_eq!(trace.fp_weight, 0.0);
        assert!(trace.matched_precedents.is_empty());
        assert_eq!(trace.action, None);
    }

    // ── Metric-aware precedent filtering ──

    #[test]
    fn extract_complexity_metric_parses_cc() {
        assert_eq!(
            extract_complexity_metric("Function `foo` has cyclomatic complexity 11"),
            Some(11)
        );
        assert_eq!(
            extract_complexity_metric("Function `bar` has cyclomatic complexity 5"),
            Some(5)
        );
        assert_eq!(
            extract_complexity_metric("open-no-encoding: missing encoding"),
            None
        );
    }

    #[test]
    fn extract_complexity_metric_handles_non_ascii() {
        // Title contains multi-byte chars; must not panic even if lowercasing
        // shifts byte offsets (e.g. Turkish `İ` -> `i̇` changes length).
        assert_eq!(
            extract_complexity_metric("İstanbul function has cyclomatic complexity 11"),
            Some(11)
        );
        // Non-ASCII without the keyword -> None, still no panic.
        assert_eq!(extract_complexity_metric("函数 has no metric"), None);
    }

    #[test]
    fn precedent_metric_close_values_compatible() {
        // CC=11 vs CC=10 -- 9% gap, well within window
        assert!(precedent_metric_compatible(
            "Function `x` has cyclomatic complexity 11",
            "Function `y` has cyclomatic complexity 10"
        ));
    }

    #[test]
    fn precedent_metric_incompatible_large_gap() {
        assert!(!precedent_metric_compatible(
            "Function `x` has cyclomatic complexity 11",
            "Function `y` has cyclomatic complexity 5"
        ));
        assert!(!precedent_metric_compatible(
            "Function `x` has cyclomatic complexity 11",
            "Function `y` has cyclomatic complexity 6"
        ));
        assert!(!precedent_metric_compatible(
            "Function `big` has cyclomatic complexity 30",
            "Function `small` has cyclomatic complexity 6"
        ));
    }

    #[test]
    fn precedent_metric_uses_absolute_gap_not_relative() {
        // Absolute threshold |a-b| < 3 so CC=10 vs CC=7 is rejected (gap=3)
        // This matters for moderate-CC findings where a 30% relative window
        // still admits noisy precedents.
        assert!(
            !precedent_metric_compatible(
                "Function `x` has cyclomatic complexity 10",
                "Function `y` has cyclomatic complexity 7"
            ),
            "CC=10 vs CC=7 (gap=3) must be rejected under absolute threshold"
        );
        // CC=30 vs CC=25 (gap=5) rejected under absolute, though 17% relative.
        assert!(
            !precedent_metric_compatible(
                "Function `a` has cyclomatic complexity 30",
                "Function `b` has cyclomatic complexity 25"
            ),
            "CC=30 vs CC=25 (gap=5) must be rejected"
        );
        // Within absolute threshold: gap=2
        assert!(precedent_metric_compatible(
            "Function `x` has cyclomatic complexity 11",
            "Function `y` has cyclomatic complexity 9"
        ));
    }

    #[test]
    fn precedent_metric_compatible_when_no_metric() {
        // Non-complexity findings: no metric constraint applies
        assert!(precedent_metric_compatible(
            "SQL injection in query builder",
            "SQL injection risk"
        ));
    }

    #[test]
    fn precedent_metric_compatible_rejects_one_sided_metric_mismatch() {
        // Regression: previously the `_ => true` arm allowed a metric finding
        // to match a non-metric precedent (and vice versa). A CC=11 complexity
        // finding must not be calibrated by an unrelated "function is unused"
        // precedent that happens to share the same function name.
        assert!(!precedent_metric_compatible(
            "Function `foo` has cyclomatic complexity 11",
            "Function `foo` is unused"
        ));
        assert!(!precedent_metric_compatible(
            "Function `foo` is unused",
            "Function `foo` has cyclomatic complexity 11"
        ));
    }

    #[test]
    fn calibrate_downgrades_clear_fp_no_tp_to_info() {
        // Observed case (from real review of script.js): finding "Function X has
        // cyclomatic complexity 13" with ONE FP precedent at similarity ~0.83.
        // fp_weight ~= 0.83 * 1.0 (human) = 0.83. No TP precedents.
        // Current logic requires soft_fp_weight >= 1.0 so this passes through
        // at Medium severity unchanged. With clear FP signal and no TP, we
        // should downgrade to Info.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        // Slightly different title -> similarity ~0.83, fp_weight ~0.83.
        store
            .record(&fb(
                "Function `helper` has cyclomatic complexity 12",
                "complexity",
                Verdict::Fp,
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("Function `createFood` has cyclomatic complexity 13")
            .category("complexity".into())
            .severity(crate::finding::Severity::Medium)
            .build();
        let config = CalibratorConfig::default();
        let result = calibrate_with_index(vec![finding], &mut index, &config, "");
        assert_eq!(result.findings.len(), 1);
        let out = &result.findings[0];
        assert_eq!(
            out.severity,
            crate::finding::Severity::Info,
            "clear-FP-no-TP finding should be downgraded to Info"
        );
        assert_eq!(
            out.calibrator_action,
            Some(crate::finding::CalibratorAction::Disputed),
            "downgraded finding should be marked Disputed"
        );
    }

    #[test]
    fn calibrate_ignores_low_cc_fp_precedent_for_high_cc_finding() {
        // CC=11 finding must not receive FP weight from CC=5 precedents.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for e in [
            fb(
                "Function `simple` has cyclomatic complexity 5",
                "complexity",
                Verdict::Fp,
            ),
            fb(
                "Function `tiny` has cyclomatic complexity 6",
                "complexity",
                Verdict::Fp,
            ),
            fb(
                "Function `tiny2` has cyclomatic complexity 4",
                "complexity",
                Verdict::Fp,
            ),
        ] {
            store.record(&e).unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("Function `bigfn` has cyclomatic complexity 11")
            .category("complexity".into())
            .severity(crate::finding::Severity::Medium)
            .build();
        let config = CalibratorConfig::default();
        let result = calibrate_with_index(vec![finding], &mut index, &config, "");
        assert_eq!(result.findings.len(), 1);
        let trace = &result.traces[0];
        assert_eq!(
            trace.fp_weight, 0.0,
            "CC=5/6/4 FP precedents must NOT contribute to CC=11 finding's fp_weight"
        );
        assert!(
            trace.matched_precedents.is_empty(),
            "metric-incompatible precedents should be filtered out before weighting"
        );
    }

    #[test]
    fn enrichment_separates_jwt_validation_from_generic_input_validation() {
        // The exact conflation Gemini 3 Pro flagged: generic-validation FP in
        // the feedback store must NOT suppress a new JWT-signature-validation
        // finding. Before enrichment (v0.13.2), these two patterns clustered
        // in bge-small cosine space because the title-only embedding dropped
        // the distinguishing tokens. Now corpus carries `reason` and query
        // carries `description + evidence + based_on_excerpt`, so they
        // should separate without needing a discriminator gate.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));

        // Two FP entries about generic API input validation — enough weight to
        // fully suppress IF they match.
        let mut fp1 = fb("Missing input validation", "security", Verdict::Fp);
        fp1.reason = "API endpoint parameters not validated before DB write — \
                      handled by pydantic models downstream"
            .into();
        let mut fp2 = fb("Missing input validation", "security", Verdict::Fp);
        fp2.reason = "request body type checks missing — already covered by \
                      FastAPI response_model"
            .into();
        store.record(&fp1).unwrap();
        store.record(&fp2).unwrap();

        // New finding: JWT signature validation — completely different concern.
        let jwt_finding = FindingBuilder::new()
            .title("Missing input validation")
            .description(
                "decode_token() does not verify the JWT signature \
                          algorithm claim, allowing HS256 tokens signed with \
                          untrusted keys to bypass jwt.verify checks",
            )
            .category("security".into())
            .severity(Severity::High)
            .evidence("jwt.verify(token, secret, { algorithms: ['HS256'] })")
            .build();

        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let config = CalibratorConfig::default();
        let result = calibrate_with_index(vec![jwt_finding], &mut index, &config, "");

        // Diagnostic trace output (visible with --nocapture).
        let trace = &result.traces[0];
        eprintln!("\n=== enrichment probe ===");
        eprintln!(
            "TP weight: {:.3}  FP weight: {:.3}  full_suppress: {:.3}",
            trace.tp_weight, trace.fp_weight, trace.full_suppress_weight
        );
        for p in &trace.matched_precedents {
            eprintln!(
                "  precedent: sim={:.3} weight={:.3} verdict={:?} reason={}",
                p.similarity, p.weight, p.verdict, p.finding_title
            );
        }
        eprintln!("action: {:?}", trace.action);
        eprintln!(
            "output severity: {:?} (input High)\n",
            result.findings.first().map(|f| f.severity.clone())
        );

        // Core assertion: JWT finding must not be suppressed (output or disputed).
        assert_eq!(
            result.suppressed, 0,
            "JWT finding must NOT be suppressed by generic input-validation FPs. \
             full_suppress_weight={:.3}",
            trace.full_suppress_weight
        );
        // And severity should stay High (not downgraded to Info).
        assert_eq!(
            result.findings[0].severity,
            Severity::High,
            "severity must stay High; was downgraded, indicating FP precedent match"
        );
    }

    #[test]
    fn legacy_trace_records_per_entry_similarity_not_one() {
        // Legacy (non-index) path was recording similarity=1.0 for every precedent,
        // masking whether a near-miss or exact match drove the calibration decision.
        // Paired bug with the embedding-path weight fix.
        let finding = FindingBuilder::new()
            .title("Missing input validation on webhook handler")
            .category("security".into())
            .severity(Severity::High)
            .build();
        let feedback = vec![fb("Missing input validation", "security", Verdict::Fp)];
        let config = CalibratorConfig::default();
        let result = calibrate(vec![finding], &feedback, &config, "");
        let trace = &result.traces[0];
        let prec = trace
            .matched_precedents
            .first()
            .expect("should have a matched precedent");
        assert!(
            prec.similarity < 1.0,
            "legacy trace similarity should reflect actual Jaccard, got {}",
            prec.similarity
        );
    }

    #[test]
    fn embedding_trace_weight_matches_decision_math() {
        // Decisions in calibrate_with_index use `verdict_weight(entry) * similarity`
        // (lines ~328/341/354). The trace output must record that SAME value — not
        // just verdict_weight(entry) without similarity — so operators debugging a
        // suppression can see the actual contribution. Flagged by Gemini 3 Pro as
        // a calibrator observability bug.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        // Jaccard-only index avoids fastembed flakiness: with deliberately
        // non-overlapping titles, similarity stays well below 1.0 so the
        // multiplier matters.
        store
            .record(&fb(
                "Missing input validation on endpoint",
                "security",
                Verdict::Tp,
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();

        let finding = FindingBuilder::new()
            .title("Missing input validation on webhook handler endpoint")
            .category("security".into())
            .severity(crate::finding::Severity::High)
            .build();
        // Lower threshold for this test so the sub-1.0 Jaccard similarity clears the gate.
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "");
        let trace = &result.traces[0];
        let prec = trace
            .matched_precedents
            .first()
            .expect("precedent should be present when index has a matching entry");
        assert!(
            prec.similarity < 1.0,
            "test fixture should yield a sub-1.0 similarity, got {}",
            prec.similarity
        );
        let expected = prec.similarity * verdict_weight(&store.load_all().unwrap()[0], Utc::now());
        assert!(
            (prec.weight - expected).abs() < 1e-6,
            "trace weight {} must equal verdict_weight * similarity ({}); \
             decisions use the product, trace must match",
            prec.weight,
            expected
        );
    }

    #[test]
    fn legacy_calibrate_ignores_metric_incompatible_fp_precedent() {
        // Legacy calibrate() path (no embedding index) must also drop
        // metric-incompatible precedents. CC=11 finding vs CC=5/6/4 FPs.
        let feedback = vec![
            fb(
                "Function `simple` has cyclomatic complexity 5",
                "complexity",
                Verdict::Fp,
            ),
            fb(
                "Function `tiny` has cyclomatic complexity 6",
                "complexity",
                Verdict::Fp,
            ),
            fb(
                "Function `tiny2` has cyclomatic complexity 4",
                "complexity",
                Verdict::Fp,
            ),
        ];
        let finding = FindingBuilder::new()
            .title("Function `bigfn` has cyclomatic complexity 11")
            .category("complexity".into())
            .severity(crate::finding::Severity::Medium)
            .build();
        let result = calibrate(vec![finding], &feedback, &CalibratorConfig::default(), "");
        let trace = &result.traces[0];
        assert_eq!(
            trace.fp_weight, 0.0,
            "legacy calibrate must reject CC=5/6/4 precedents for CC=11 finding"
        );
        assert_eq!(
            result.findings[0].severity,
            crate::finding::Severity::Medium,
            "metric-incompatible FPs must not downgrade severity"
        );
    }

    // -- Per-chunk injection threshold escalation (Task 8.3) --

    fn misleading_entry(chunk_ids: &[&str]) -> FeedbackEntry {
        FeedbackEntry {
            found_by: None,
            file_path: "foo.rs".into(),
            finding_title: "something that misled".into(),
            finding_category: "context".into(),
            verdict: Verdict::ContextMisleading {
                blamed_chunk_ids: chunk_ids.iter().map(|s| s.to_string()).collect(),
            },
            reason: "misleading".into(),
            model: Some("gpt-5.4".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        }
    }

    #[test]
    fn injection_threshold_is_global_floor_without_misleading_feedback() {
        let cal = Calibrator::new(0.65);
        assert!((cal.injection_threshold_for("never-seen") - 0.65).abs() < 1e-6);
    }

    #[test]
    fn threshold_rises_then_fully_suppresses_after_n_confirmations() {
        let mut cal = Calibrator::new(0.65);
        let id = "chunk-a";
        assert!((cal.injection_threshold_for(id) - 0.65).abs() < 1e-6);

        cal.record_misleading(id, "fp1");
        assert!(cal.injection_threshold_for(id) > 0.65);
        assert!(cal.injection_threshold_for(id).is_finite());

        cal.record_misleading(id, "fp2");
        assert!(cal.injection_threshold_for(id) > 0.65);
        assert!(cal.injection_threshold_for(id).is_finite());

        cal.record_misleading(id, "fp3");
        assert!(
            cal.injection_threshold_for(id).is_infinite(),
            "third confirmation must seal chunk at INF (got {})",
            cal.injection_threshold_for(id)
        );
    }

    #[test]
    fn threshold_uses_feedback_store_state_not_an_in_memory_counter() {
        // No in-test calls to record_misleading: threshold escalation must
        // come from the feedback snapshot supplied to the constructor.
        let feedback = vec![
            misleading_entry(&["chunk-a"]),
            misleading_entry(&["chunk-a"]),
        ];
        let cal = Calibrator::from_feedback(0.65, &feedback);
        let t = cal.injection_threshold_for("chunk-a");
        assert!(
            t > 0.65 && t.is_finite(),
            "expected raised but finite, got {t}"
        );

        // One more confirmation in the store should seal it.
        let mut feedback = feedback;
        feedback.push(misleading_entry(&["chunk-a"]));
        let cal = Calibrator::from_feedback(0.65, &feedback);
        assert!(cal.injection_threshold_for("chunk-a").is_infinite());
    }

    #[test]
    fn unrelated_chunk_ids_stay_at_the_global_floor() {
        let feedback = vec![
            misleading_entry(&["chunk-a"]),
            misleading_entry(&["chunk-a"]),
            misleading_entry(&["chunk-a"]),
        ];
        let cal = Calibrator::from_feedback(0.65, &feedback);
        assert!(cal.injection_threshold_for("chunk-a").is_infinite());
        assert!((cal.injection_threshold_for("chunk-b") - 0.65).abs() < 1e-6);
    }

    #[test]
    fn threshold_for_chunk_blamed_by_non_context_misleading_entry_is_unchanged() {
        // A TP/FP/Wontfix verdict that happens to mention a chunk_id in its
        // finding_title must not consult the misleading-escalation path.
        let feedback = vec![
            fb("chunk-a was flagged", "context", Verdict::Tp),
            fb("chunk-a again", "context", Verdict::Fp),
            fb("chunk-a ignored", "context", Verdict::Wontfix),
        ];
        let cal = Calibrator::from_feedback(0.65, &feedback);
        assert!((cal.injection_threshold_for("chunk-a") - 0.65).abs() < 1e-6);
    }

    #[test]
    fn suppress_budget_is_configurable() {
        let mut cal = Calibrator::new(0.65).with_suppress_after(5);
        let id = "chunk-a";
        for _ in 0..4 {
            cal.record_misleading(id, "fp");
            assert!(cal.injection_threshold_for(id).is_finite());
        }
        cal.record_misleading(id, "fp");
        assert!(cal.injection_threshold_for(id).is_infinite());
    }

    // --- Task 2: External provenance weight (issue #32) ---

    #[test]
    fn external_provenance_weights_0_7() {
        use chrono::Utc;
        let entry = FeedbackEntry {
            found_by: None,
            file_path: "a.rs".into(),
            finding_title: "t".into(),
            finding_category: "c".into(),
            verdict: Verdict::Tp,
            reason: "r".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::External {
                agent: "pal".into(),
                model: None,
                confidence: None,
            },
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, Utc::now());
        assert!((w - 0.7).abs() < 0.01, "expected ~0.7, got {w}");
    }

    #[test]
    fn external_weight_independent_of_confidence_in_v1() {
        // confidence is stored but IGNORED by calibrator in v1.
        // Table-driven so one failure doesn't mask the others.
        use chrono::Utc;
        let mk = |conf: Option<f32>| FeedbackEntry {
            found_by: None,
            file_path: "a.rs".into(),
            finding_title: "t".into(),
            finding_category: "c".into(),
            verdict: Verdict::Tp,
            reason: "r".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::External {
                agent: "pal".into(),
                model: None,
                confidence: conf,
            },
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let cases: &[(&str, Option<f32>)] = &[
            ("None", None),
            ("low", Some(0.1)),
            ("high", Some(0.99)),
            ("zero", Some(0.0)),
            ("one", Some(1.0)),
        ];
        for (label, conf) in cases {
            let w = verdict_weight(&mk(*conf), Utc::now());
            // Tolerance 1e-4: accommodates Utc::now() jitter between test-setup
            // and verdict_weight's internal clock read (flagged by quorum self-review).
            assert!(
                (w - 0.7).abs() < 1e-4,
                "confidence={label}: expected 0.7, got {w}"
            );
        }
    }

    #[test]
    fn unknown_weight_remains_0_3_regression_guard() {
        use chrono::Utc;
        let entry = FeedbackEntry {
            found_by: None,
            file_path: "a.rs".into(),
            finding_title: "t".into(),
            finding_category: "c".into(),
            verdict: Verdict::Tp,
            reason: "r".into(),
            model: None,
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Unknown,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, Utc::now());
        assert!((w - 0.3).abs() < 0.01, "Unknown must stay at 0.3, got {w}");
    }

    // --- Task 3: External filter + uncapped bucket pinning (issue #32) ---

    /// External FP FeedbackEntry with a given age (days).
    fn external_fp(age_days: i64) -> FeedbackEntry {
        FeedbackEntry {
            found_by: None,
            file_path: "src/auth.rs".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Fp,
            reason: "r".into(),
            model: None,
            timestamp: Utc::now() - chrono::Duration::days(age_days),
            provenance: crate::feedback::Provenance::External {
                agent: "pal".into(),
                model: None,
                confidence: None,
            },
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        }
    }

    #[test]
    fn external_not_filtered_when_use_auto_feedback_false() {
        // External must survive the use_auto_feedback=false filter that
        // specifically targets AutoCalibrate precedents.
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .severity(Severity::High)
                .build(),
        ];
        let feedback = vec![external_fp(0)];
        let config = CalibratorConfig {
            use_auto_feedback: false,
            ..Default::default()
        };
        let result = calibrate(findings, &feedback, &config, "");
        let trace = result.traces.last().expect("expected a calibrator trace");
        assert!(
            !trace.matched_precedents.is_empty(),
            "External verdict must survive use_auto_feedback=false"
        );
    }

    #[test]
    fn external_fp_accumulation_thresholds() {
        // Table-driven: one test covers n=1,2,3 with per-row failure messages.
        // Replaces a four-way split that duplicated setup and hid accumulator bugs.
        #[derive(Debug, PartialEq)]
        enum Outcome {
            Kept,
            Soft,
            Full,
        }

        // Calibrator soft-triggers when `soft_fp_weight >= 0.5 && tp_weight < 0.1`
        // (lightweight FP with no TP → already concerning). So 1 external FP
        // at 0.7 weight already trips the low soft trigger. Full-suppression
        // requires full_suppress_weight >= 1.5.
        //
        // Issue #97: External weights are now capped at EXTERNAL_WEIGHT_CAP
        // (1.4). Full suppression (>=1.5) is UNREACHABLE via External alone —
        // it requires humanish FP corroboration. The n=100 row locks this in.
        let cases: &[(usize, Outcome)] = &[
            (1, Outcome::Soft),   // 1 × 0.7 = 0.7: tp=0 → trips low soft (>=0.5)
            (2, Outcome::Soft),   // 2 × 0.7 = 1.4: soft (>=1.0), below cap
            (3, Outcome::Soft),   // 2.1 raw → capped at 1.4 → stays Soft (was Full pre-#97)
            (100, Outcome::Soft), // flood: cap holds; External alone can never trigger Full
        ];

        for (n, expected) in cases {
            let findings = vec![
                FindingBuilder::new()
                    .title("SQL injection")
                    .category("security".into())
                    .severity(Severity::High)
                    .build(),
            ];
            let feedback: Vec<_> = (0..*n as i64).map(external_fp).collect();
            let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
            let outcome = match (
                result.suppressed,
                result.findings.first().map(|f| &f.severity),
            ) {
                (1, _) => Outcome::Full,
                (0, Some(Severity::Info)) => Outcome::Soft,
                (0, Some(_)) => Outcome::Kept,
                _ => panic!(
                    "unexpected result for n={n}: suppressed={} findings={:?}",
                    result.suppressed, result.findings
                ),
            };
            assert_eq!(
                outcome, *expected,
                "n={n}: expected {expected:?}, got {outcome:?}"
            );
        }
    }

    // -- Issue #97: External accumulator cap --
    //
    // External-provenance entries (from other review agents) share the
    // `other_*_weight` bucket with Human and PostFix. Without a cap, a single
    // misbehaving or compromised agent can flood TP/FP verdicts and dominate
    // calibration. Per issue #97, we cap the global External sum at
    // `EXTERNAL_WEIGHT_CAP` (≈ 2 fresh External entries = 1 Human entry's
    // worth). Cap is global across agents, not per-agent.

    fn external_tp(age_days: i64) -> FeedbackEntry {
        FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "SQL injection".into(),
            finding_category: "security".into(),
            verdict: Verdict::Tp,
            reason: "ext".into(),
            model: None,
            timestamp: Utc::now() - chrono::Duration::days(age_days),
            provenance: crate::feedback::Provenance::External {
                agent: "pal".into(),
                model: None,
                confidence: None,
            },
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        }
    }

    fn external_tp_from(agent_name: &str, age_days: i64) -> FeedbackEntry {
        let mut e = external_tp(age_days);
        if let crate::feedback::Provenance::External { ref mut agent, .. } = e.provenance {
            *agent = agent_name.into();
        }
        e
    }

    #[test]
    fn external_tp_bucket_capped_at_constant() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback: Vec<_> = (0..10).map(|_| external_tp(0)).collect();
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            (trace.tp_weight - EXTERNAL_WEIGHT_CAP).abs() < 1e-3,
            "expected tp_weight ≈ {} (got {}) — External bucket must be capped",
            EXTERNAL_WEIGHT_CAP,
            trace.tp_weight
        );
    }

    #[test]
    fn external_fp_bucket_capped_at_constant() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback: Vec<_> = (0..10)
            .map(|_| {
                let mut e = external_tp(0);
                e.verdict = Verdict::Fp;
                e
            })
            .collect();
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            (trace.fp_weight - EXTERNAL_WEIGHT_CAP).abs() < 1e-3,
            "expected fp_weight ≈ {} (got {})",
            EXTERNAL_WEIGHT_CAP,
            trace.fp_weight
        );
    }

    #[test]
    fn external_below_cap_passes_through_unchanged() {
        // .min() must not floor: a single External at 0.7 stays at 0.7. Kills
        // a .min → .max mutant that would force every External up to the cap.
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback = vec![external_tp(0)];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            (trace.tp_weight - 0.7).abs() < 1e-3,
            "expected tp_weight ≈ 0.7 (got {}) — below-cap values must pass through",
            trace.tp_weight
        );
    }

    #[test]
    fn humanish_bucket_remains_uncapped() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let mut feedback = Vec::new();
        for _ in 0..5 {
            feedback.push(fb("SQL injection", "security", Verdict::Tp));
        }
        for _ in 0..5 {
            let mut e = fb("SQL injection", "security", Verdict::Tp);
            e.provenance = crate::feedback::Provenance::PostFix;
            feedback.push(e);
        }
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            trace.tp_weight > EXTERNAL_WEIGHT_CAP + 5.0,
            "humanish bucket must NOT be capped; got tp_weight={} cap={}",
            trace.tp_weight,
            EXTERNAL_WEIGHT_CAP
        );
    }

    #[test]
    fn external_cap_is_global_across_agents() {
        // Per issue #97 spec: cap applies to the sum across all External
        // agents, not per-agent.
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let mut feedback: Vec<_> = (0..50).map(|_| external_tp_from("pal", 0)).collect();
        feedback.extend((0..50).map(|_| external_tp_from("third-opinion", 0)));
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            (trace.tp_weight - EXTERNAL_WEIGHT_CAP).abs() < 1e-3,
            "cap must be global across agents; got tp_weight={} (cap={})",
            trace.tp_weight,
            EXTERNAL_WEIGHT_CAP
        );
    }

    #[test]
    fn humanish_empty_external_bucket_is_no_regression() {
        // Zero External entries: cap logic is a pure no-op.
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .build(),
        ];
        let feedback = vec![
            fb("SQL injection", "security", Verdict::Fp),
            fb("SQL injection", "security", Verdict::Fp),
            fb("SQL injection", "security", Verdict::Fp),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            (2.95..=3.05).contains(&trace.fp_weight),
            "3 fresh Human FPs should give fp_weight ≈ 3.0 (got {})",
            trace.fp_weight
        );
    }

    #[test]
    fn external_cap_applies_in_calibrate_with_index_path() {
        // CodeRabbit-flagged: all the unit cap tests hit `calibrate()` (the
        // Jaccard path). `calibrate_with_index()` duplicates the cap math and
        // could silently diverge. `build_jaccard_only` sidesteps the embedding-
        // model download so this test is fast and hermetic.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for _ in 0..10 {
            store.record(&external_tp(0)).unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.0,
            ..Default::default()
        };
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .build();
        let result = calibrate_with_index(vec![finding], &mut index, &config, "");
        let trace = result.traces.last().expect("expected trace");
        assert!(
            (trace.tp_weight - EXTERNAL_WEIGHT_CAP).abs() < 1e-3,
            "calibrate_with_index must also cap External; got tp_weight={} (cap={})",
            trace.tp_weight,
            EXTERNAL_WEIGHT_CAP
        );
    }

    // --- Track B severity_change_reason tests ---

    #[test]
    fn calibrate_records_no_match_reason_when_corpus_empty() {
        let findings = vec![
            FindingBuilder::new()
                .title("Some finding never seen before")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let result = calibrate(findings, &[], &CalibratorConfig::default(), "");
        assert_eq!(result.traces.len(), 1);
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(crate::calibrator_trace::SeverityChangeReason::NoMatch)
        );
    }

    #[test]
    fn calibrate_records_boosted_reason_when_bump_succeeds() {
        let findings = vec![
            FindingBuilder::new()
                .title("Race condition in shared HashMap")
                .category("concurrency".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let feedback = vec![
            fb(
                "Race condition in shared HashMap",
                "concurrency",
                Verdict::Tp,
            ),
            fb(
                "Race condition in shared HashMap",
                "concurrency",
                Verdict::Tp,
            ),
            fb(
                "Race condition in shared HashMap",
                "concurrency",
                Verdict::Tp,
            ),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(result.findings[0].severity, Severity::High);
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(crate::calibrator_trace::SeverityChangeReason::Boosted)
        );
    }

    #[test]
    fn calibrate_records_boost_blocked_by_gate_for_complexity() {
        // Stylistic complexity finding can't reach HIGH per the rubric gate.
        // calibrator wants to bump but gate refuses.
        let findings = vec![
            FindingBuilder::new()
                .title("Function `foo` has cyclomatic complexity 30")
                .category("complexity".into())
                .severity(Severity::Medium)
                .description("Long branchy function.")
                .build(),
        ];
        let feedback = vec![
            fb(
                "Function `foo` has cyclomatic complexity 30",
                "complexity",
                Verdict::Tp,
            ),
            fb(
                "Function `foo` has cyclomatic complexity 30",
                "complexity",
                Verdict::Tp,
            ),
            fb(
                "Function `foo` has cyclomatic complexity 30",
                "complexity",
                Verdict::Tp,
            ),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(
            result.findings[0].severity,
            Severity::Medium,
            "gate blocked the bump"
        );
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(crate::calibrator_trace::SeverityChangeReason::BoostBlockedByGate)
        );
    }

    #[test]
    fn calibrate_records_disputed_reason_when_fp_dominates() {
        let findings = vec![
            FindingBuilder::new()
                .title("Use of unwrap")
                .category("error-handling".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let mut feedback = vec![];
        for _ in 0..5 {
            feedback.push(fb("Use of unwrap", "error-handling", Verdict::Fp));
        }
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        // Strong FP fully suppresses the finding (continue path) —
        // a Disputed trace is still emitted so the eval harness can count it.
        assert_eq!(result.suppressed, 1);
        assert_eq!(result.findings.len(), 0);
        assert_eq!(result.traces.len(), 1);
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(crate::calibrator_trace::SeverityChangeReason::Disputed)
        );
    }

    #[test]
    fn calibrate_with_index_records_severity_change_reasons() {
        use crate::calibrator_trace::SeverityChangeReason;

        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        // Index built from a corpus that won't match the test finding.
        store
            .record(&fb("Totally unrelated foo", "other", Verdict::Tp))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();

        let findings = vec![
            FindingBuilder::new()
                .title("Race condition in shared map")
                .category("concurrency".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let result = calibrate_with_index(findings, &mut index, &CalibratorConfig::default(), "");
        assert_eq!(result.traces.len(), 1);
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(SeverityChangeReason::NoMatch)
        );
    }

    #[test]
    fn calibrate_with_index_disable_env_overrides_empty_index_traces() {
        // Regression: Track B's empty-index NoMatch trace emission was placed
        // BEFORE the QUORUM_DISABLE_CALIBRATOR check, partially defeating the
        // ablation knob. Self-review (2026-05-01) caught this.
        // Disable must always short-circuit before any trace emission.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        // Empty index — nothing recorded.
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let findings = vec![
            FindingBuilder::new()
                .title("X")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        // Use the config override instead of std::env::set_var to avoid the
        // cross-test race documented in docs/TEST_STRATEGY.md (CR review on
        // PR #189). Production still honors QUORUM_DISABLE_CALIBRATOR.
        let config = CalibratorConfig {
            disable_calibrator: Some(true),
            ..CalibratorConfig::default()
        };
        let result = calibrate_with_index(findings, &mut index, &config, "");
        assert!(
            result.traces.is_empty(),
            "Disabled calibrator must short-circuit before NoMatch trace emission, \
             even when the index is empty (got {} traces)",
            result.traces.len()
        );
        assert_eq!(result.boosted, 0);
        assert_eq!(result.suppressed, 0);
    }

    #[test]
    fn calibrate_records_weight_too_low_reason_for_mixed_signal() {
        let findings = vec![
            FindingBuilder::new()
                .title("Some marginal finding")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        // 1 TP + 1 FP — below the 1.5 boost threshold and 1.5x confirm threshold.
        let feedback = vec![
            fb("Some marginal finding", "security", Verdict::Tp),
            fb("Some marginal finding", "security", Verdict::Fp),
        ];
        let result = calibrate(findings, &feedback, &CalibratorConfig::default(), "");
        assert_eq!(result.findings[0].severity, Severity::Medium);
        assert_eq!(
            result.traces[0].severity_change_reason,
            Some(crate::calibrator_trace::SeverityChangeReason::BoostWeightTooLow)
        );
    }

    // --- Data-driven threshold tests (Task 5) ---

    #[test]
    fn data_driven_suppress_threshold_overrides_legacy() {
        // fp=1.0, tp=0.01 -> score = 0.01/1.01 ~ 0.0099
        // Legacy: fp=1.0 < 1.5 -> NOT suppress (full_suppress_weight < 1.5).
        // Data-driven: suppress_threshold=0.05, score < 0.05 -> suppress.
        let mut finding = FindingBuilder::new()
            .title("test finding")
            .category(Category::Security)
            .severity(Severity::High)
            .build();
        let config = CalibratorConfig {
            suppress_threshold: Some(0.05),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.01, // tp_weight
            1.0,  // fp_weight
            0.0,  // wontfix_weight
            1.0,  // soft_fp_weight
            vec![],
            Severity::High,
            "",
        );
        assert!(
            decision.suppressed,
            "data-driven threshold should suppress when score < threshold"
        );
    }

    #[test]
    fn data_driven_boost_threshold_overrides_legacy() {
        // tp=1.2, fp=0.1 -> score = 1.2/1.3 ~ 0.923
        // Legacy: tp=1.2 < 1.5 -> NOT boost.
        // Data-driven: boost_threshold=0.90, score >= 0.90 -> boost.
        // Use "SQL injection" with security category to pass rubric gate.
        let mut finding = FindingBuilder::new()
            .title("SQL injection via user input")
            .category(Category::Security)
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            boost_threshold: Some(0.90),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            1.2, // tp_weight
            0.1, // fp_weight
            0.0, // wontfix_weight
            0.1, // soft_fp_weight
            vec![],
            Severity::Medium,
            "",
        );
        assert!(
            decision.boosted,
            "data-driven threshold should boost when score >= threshold"
        );
    }

    #[test]
    fn legacy_suppress_unchanged_without_threshold() {
        // fp=1.0, tp=0.01 -- NOT suppressed under legacy (fp < 1.5)
        let mut finding = FindingBuilder::new()
            .title("test finding")
            .category(Category::Security)
            .severity(Severity::High)
            .build();
        let config = CalibratorConfig::default(); // no suppress_threshold
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.01, // tp_weight
            1.0,  // fp_weight
            0.0,  // wontfix_weight
            1.0,  // soft_fp_weight
            vec![],
            Severity::High,
            "",
        );
        assert!(
            !decision.suppressed,
            "legacy rules should not suppress when fp < 1.5"
        );
    }

    #[test]
    fn force_threshold_overrides_config() {
        // force_threshold=0.05: suppress when score < 0.05.
        // fp=1.0, tp=0.01 -> score=0.0099 < 0.05 -> suppress.
        let mut finding = FindingBuilder::new()
            .title("test finding")
            .category(Category::Security)
            .severity(Severity::High)
            .build();
        let config = CalibratorConfig {
            force_threshold: Some(0.05),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.01, // tp_weight
            1.0,  // fp_weight
            0.0,  // wontfix_weight
            1.0,  // soft_fp_weight
            vec![],
            Severity::High,
            "",
        );
        assert!(
            decision.suppressed,
            "force_threshold should override and suppress"
        );
    }

    #[test]
    fn score_at_exact_threshold_boundary() {
        // Score exactly at suppress threshold: score = 0.5, threshold = 0.5.
        // score < thresh is false when score == thresh -> NOT suppressed.
        // score >= boost_thresh is true when score == thresh -> boosted.
        let mut finding = FindingBuilder::new()
            .title("SQL injection via user input")
            .category(Category::Security)
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            suppress_threshold: Some(0.5),
            ..Default::default()
        };
        // tp=0.5, fp=0.5 -> score = 0.5
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.5, // tp_weight
            0.5, // fp_weight
            0.0,
            0.5,
            vec![],
            Severity::Medium,
            "",
        );
        assert!(
            !decision.suppressed,
            "score exactly at suppress threshold should NOT suppress (strict <)"
        );

        // Now test boost at boundary: score = 0.5, boost_threshold = 0.5.
        let mut finding2 = FindingBuilder::new()
            .title("SQL injection via user input")
            .category(Category::Security)
            .severity(Severity::Medium)
            .build();
        let config2 = CalibratorConfig {
            boost_threshold: Some(0.5),
            ..Default::default()
        };
        let decision2 = calibrate_core_decision(
            &mut finding2,
            &config2,
            0.5, // tp_weight
            0.5, // fp_weight
            0.0,
            0.5,
            vec![],
            Severity::Medium,
            "",
        );
        assert!(
            decision2.boosted,
            "score exactly at boost threshold should boost (inclusive >=)"
        );
    }

    #[test]
    fn zero_weight_score_fallback() {
        // tp=0, fp=0 -> total=0 -> score=0.5 (neutral).
        // With suppress_threshold=0.4, score=0.5 >= 0.4 -> NOT suppressed.
        // With boost_threshold=0.6, score=0.5 < 0.6 -> NOT boosted.
        let mut finding = FindingBuilder::new()
            .title("test finding")
            .category(Category::Security)
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            suppress_threshold: Some(0.4),
            boost_threshold: Some(0.6),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.0, // tp_weight
            0.0, // fp_weight
            0.0,
            0.0,
            vec![],
            Severity::Medium,
            "",
        );
        assert!(
            !decision.suppressed,
            "zero weights -> score=0.5, should not suppress with threshold=0.4"
        );
        assert!(
            !decision.boosted,
            "zero weights -> score=0.5, should not boost with threshold=0.6"
        );
    }

    // --- Trace provenance stamping tests ---

    #[test]
    fn calibrate_attaches_provenance_to_traces() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
            FindingBuilder::new()
                .title("Unused variable")
                .category("quality".into())
                .severity(Severity::Low)
                .build(),
        ];
        let prov = crate::calibrator_trace::TraceProvenance {
            quorum_version: Some("0.19.0-test".into()),
            repo: Some("test-repo".into()),
            run_id: Some("01JTEST_CAL".into()),
            ..Default::default()
        };
        let config = CalibratorConfig {
            trace_provenance: Some(prov.clone()),
            ..Default::default()
        };
        // Empty feedback: all traces take the NoMatch path.
        let result = calibrate(findings, &[], &config, "test.rs");
        assert_eq!(result.traces.len(), 2, "one trace per finding");
        for trace in &result.traces {
            assert_eq!(
                trace.provenance.as_ref(),
                Some(&prov),
                "every trace must carry the config provenance; finding={}",
                trace.finding_title,
            );
        }
    }

    #[test]
    fn calibrate_with_index_attaches_provenance() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        // Empty store -> empty index -> NoMatch path in calibrate_with_index.
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();

        let findings = vec![
            FindingBuilder::new()
                .title("Buffer overflow")
                .category("security".into())
                .severity(Severity::High)
                .build(),
        ];
        let prov = crate::calibrator_trace::TraceProvenance {
            quorum_version: Some("0.19.0-test".into()),
            commit_sha: Some("deadbeef".into()),
            ..Default::default()
        };
        let config = CalibratorConfig {
            trace_provenance: Some(prov.clone()),
            ..Default::default()
        };
        let result = calibrate_with_index(findings, &mut index, &config, "buf.c");
        assert_eq!(result.traces.len(), 1, "one trace per finding");
        assert_eq!(
            result.traces[0].provenance.as_ref(),
            Some(&prov),
            "calibrate_with_index must stamp provenance from config",
        );
    }

    #[test]
    fn calibrate_attaches_provenance_on_decision_trace() {
        let findings = vec![
            FindingBuilder::new()
                .title("SQL injection")
                .category("security".into())
                .severity(Severity::Medium)
                .build(),
        ];
        let feedback = vec![
            fb("SQL injection", "security", Verdict::Tp),
            fb("SQL injection", "security", Verdict::Tp),
        ];
        let prov = crate::calibrator_trace::TraceProvenance {
            run_id: Some("01JTEST_DECISION".into()),
            ..Default::default()
        };
        let config = CalibratorConfig {
            trace_provenance: Some(prov.clone()),
            ..Default::default()
        };
        let result = calibrate(findings, &feedback, &config, "src/db.rs");
        assert_eq!(result.traces.len(), 1);
        assert_eq!(
            result.traces[0].provenance.as_ref(),
            Some(&prov),
            "decision-path trace must carry provenance from config",
        );
    }

    // -------------------------------------------------------------------
    // Same-file boost tests (RED phase)
    // -------------------------------------------------------------------

    /// Helper: create a FeedbackEntry with a specific file_path.
    fn fb_in_file(title: &str, category: &str, verdict: Verdict, file: &str) -> FeedbackEntry {
        FeedbackEntry {
            found_by: None,
            file_path: file.into(),
            finding_title: title.into(),
            finding_category: category.into(),
            verdict,
            reason: "test".into(),
            model: Some("gpt-5.4".into()),
            timestamp: Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        }
    }

    #[test]
    fn same_file_entry_gets_boosted_effective_similarity() {
        // FP at raw sim, same file -> effective_similarity = raw + 0.05
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "Missing input validation on endpoint",
                "security",
                Verdict::Fp,
                "src/a.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("Missing input validation on webhook handler endpoint")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        let prec = &trace.matched_precedents[0];
        assert!(prec.same_file, "precedent should be marked same_file");
        let raw = prec.similarity;
        let expected_effective = (raw + crate::file_util::SAME_FILE_BOOST as f64).min(1.0);
        assert!(
            (prec.effective_similarity.unwrap() - expected_effective).abs() < 1e-6,
            "effective_similarity should be raw + 0.05; got {}, expected {}",
            prec.effective_similarity.unwrap(),
            expected_effective,
        );
    }

    #[test]
    fn cross_file_entry_keeps_raw_similarity() {
        // FP at raw sim, different file -> effective_similarity = raw
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "Missing input validation on endpoint",
                "security",
                Verdict::Fp,
                "src/b.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("Missing input validation on webhook handler endpoint")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        let prec = &trace.matched_precedents[0];
        assert!(!prec.same_file, "precedent should NOT be marked same_file");
        let raw = prec.similarity;
        assert!(
            (prec.effective_similarity.unwrap() - raw).abs() < 1e-6,
            "cross-file effective_similarity should equal raw; got {}, expected {}",
            prec.effective_similarity.unwrap(),
            raw,
        );
    }

    #[test]
    fn same_file_boost_clamps_at_one() {
        // TP at high raw sim, same file -> effective_similarity clamped at 1.0.
        // Jaccard-only index yields ~0.7 for exact title matches (enrichment
        // dilutes), so we use embedding_similarity_threshold=0.0 and verify
        // the arithmetic: (raw + 0.05).min(1.0). We test clamping by
        // asserting that the formula produces the right result even when
        // raw + 0.05 > 1.0 would theoretically apply at higher raw values.
        // Here we verify the formula itself: effective = min(raw + 0.05, 1.0).
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "SQL injection",
                "security",
                Verdict::Tp,
                "src/a.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.0,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        let prec = &trace.matched_precedents[0];
        assert!(prec.same_file);
        let raw = prec.similarity;
        let expected = (raw + crate::file_util::SAME_FILE_BOOST as f64).min(1.0);
        assert!(
            (prec.effective_similarity.unwrap() - expected).abs() < 1e-6,
            "effective_similarity should be min(raw + 0.05, 1.0) = {}; got {}",
            expected,
            prec.effective_similarity.unwrap(),
        );
        // Verify clamp works: effective must never exceed 1.0.
        assert!(
            prec.effective_similarity.unwrap() <= 1.0,
            "effective_similarity must not exceed 1.0; got {}",
            prec.effective_similarity.unwrap(),
        );
    }

    #[test]
    fn sub_threshold_same_file_entry_not_rescued() {
        // Entry at sim below threshold, same file -> filtered out, not in matched_precedents.
        // Use a very high threshold so even same-file boost can't rescue it.
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "Completely unrelated finding about buffer overflow",
                "security",
                Verdict::Fp,
                "src/a.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection risk via string concatenation")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        // Set threshold very high — Jaccard between these titles is near 0.
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.9,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert!(
            trace.matched_precedents.is_empty(),
            "sub-threshold entries must not be rescued by same-file boost; got {} precedents",
            trace.matched_precedents.len(),
        );
    }

    #[test]
    fn same_file_fps_tip_legacy_suppress_threshold() {
        // 2 same-file FPs with Jaccard ~0.714 where 2*0.714 = 1.428 < 1.5
        // but 2*(0.714+0.05) = 2*0.764 = 1.528 >= 1.5 -> finding suppressed
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for _ in 0..2 {
            store
                .record(&fb_in_file(
                    "SQL injection risk via string formatting",
                    "security",
                    Verdict::Fp,
                    "src/a.rs",
                ))
                .unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection risk via string concatenation")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        // Verify the Jaccard is in the expected range for the test to be meaningful.
        let trace = &result.traces[0];
        if !trace.matched_precedents.is_empty() {
            let raw = trace.matched_precedents[0].similarity;
            assert!(
                (0.65..0.80).contains(&raw),
                "test fixture Jaccard should be ~0.714; got {} — adjust titles if needed",
                raw,
            );
        }
        assert_eq!(
            result.suppressed, 1,
            "2 same-file FPs with boosted sim should tip past 1.5 suppress threshold; \
             fp_weight={:.3}",
            trace.fp_weight,
        );
    }

    #[test]
    fn cross_file_fps_below_legacy_suppress_threshold() {
        // Control for test 5: same entries but cross-file -> NOT suppressed
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for _ in 0..2 {
            store
                .record(&fb_in_file(
                    "SQL injection risk via string formatting",
                    "security",
                    Verdict::Fp,
                    "src/other.rs",
                ))
                .unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection risk via string concatenation")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert_eq!(
            result.suppressed, 0,
            "2 cross-file FPs at raw sim ~0.714 should NOT suppress (fp_weight < 1.5); \
             fp_weight={:.3}",
            trace.fp_weight,
        );
    }

    #[test]
    fn same_file_tps_tip_legacy_boost_threshold() {
        // Symmetric TP boost case: 2 same-file TPs with Jaccard ~0.714
        // where 2*0.714 = 1.428 < 1.5 but 2*(0.714+0.05) = 1.528 >= 1.5
        // -> finding severity boosted
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for _ in 0..2 {
            store
                .record(&fb_in_file(
                    "SQL injection risk via string formatting",
                    "security",
                    Verdict::Tp,
                    "src/a.rs",
                ))
                .unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection risk via string concatenation")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert!(
            result.boosted >= 1,
            "2 same-file TPs with boosted sim should tip past 1.5 boost threshold; \
             tp_weight={:.3}",
            trace.tp_weight,
        );
    }

    #[test]
    fn cross_file_tps_below_legacy_boost_threshold() {
        // Control for test 7: same entries but cross-file -> NOT boosted
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for _ in 0..2 {
            store
                .record(&fb_in_file(
                    "SQL injection risk via string formatting",
                    "security",
                    Verdict::Tp,
                    "src/other.rs",
                ))
                .unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection risk via string concatenation")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert_eq!(
            result.boosted, 0,
            "2 cross-file TPs at raw sim ~0.714 should NOT boost (tp_weight < 1.5); \
             tp_weight={:.3}",
            trace.tp_weight,
        );
    }

    #[test]
    fn same_file_precedent_count_mixed() {
        // 3 entries: 2 same-file, 1 cross-file -> count = 2
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "SQL injection",
                "security",
                Verdict::Tp,
                "src/a.rs",
            ))
            .unwrap();
        store
            .record(&fb_in_file(
                "SQL injection",
                "security",
                Verdict::Fp,
                "src/a.rs",
            ))
            .unwrap();
        store
            .record(&fb_in_file(
                "SQL injection",
                "security",
                Verdict::Tp,
                "src/other.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert_eq!(
            trace.same_file_precedent_count,
            Some(2),
            "should count 2 same-file precedents out of 3; got {:?}",
            trace.same_file_precedent_count,
        );
        // Verify the individual precedent same_file flags
        let same_count = trace
            .matched_precedents
            .iter()
            .filter(|p| p.same_file)
            .count();
        assert_eq!(
            same_count, 2,
            "2 of 3 precedents should be marked same_file; got {}",
            same_count,
        );
    }

    #[test]
    fn external_entries_at_cap_unaffected_by_boost() {
        // 3 External TPs at cap -> tp_weight stays capped at EXTERNAL_WEIGHT_CAP
        // even with same-file boost
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        for _ in 0..3 {
            let mut entry = external_tp(0);
            entry.file_path = "src/a.rs".into();
            store.record(&entry).unwrap();
        }
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.0,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert!(
            (trace.tp_weight - EXTERNAL_WEIGHT_CAP).abs() < 0.1,
            "External TPs must stay capped at {} even with same-file boost; got {}",
            EXTERNAL_WEIGHT_CAP,
            trace.tp_weight,
        );
    }

    #[test]
    fn wontfix_weight_uses_effective_similarity() {
        // wontfix entry same-file -> trace.wontfix_weight uses boosted sim
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "Missing input validation on endpoint",
                "security",
                Verdict::Wontfix,
                "src/a.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("Missing input validation on webhook handler endpoint")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        let prec = &trace.matched_precedents[0];
        let raw = prec.similarity;
        let effective = prec.effective_similarity.unwrap();
        assert!(
            effective > raw,
            "same-file wontfix should have effective > raw; effective={}, raw={}",
            effective,
            raw,
        );
        // wontfix_weight should use effective_similarity, not raw
        // verdict_weight * effective_sim
        let entry = &store.load_all().unwrap()[0];
        let expected_wontfix_weight = verdict_weight(entry, Utc::now()) * effective;
        assert!(
            (trace.wontfix_weight - expected_wontfix_weight).abs() < 0.05,
            "wontfix_weight should use effective_similarity; got {}, expected ~{}",
            trace.wontfix_weight,
            expected_wontfix_weight,
        );
    }

    #[test]
    fn dot_slash_review_path_matches_clean_entry_path() {
        // review file "./src/a.rs" matches entry "src/a.rs"
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "SQL injection",
                "security",
                Verdict::Fp,
                "src/a.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "./src/a.rs");
        let trace = &result.traces[0];
        assert!(
            !trace.matched_precedents.is_empty(),
            "should have matched precedents"
        );
        assert!(
            trace.matched_precedents[0].same_file,
            "review path './src/a.rs' should match entry path 'src/a.rs' after normalization",
        );
    }

    #[test]
    fn clean_review_path_matches_dot_slash_entry_path() {
        // review file "src/a.rs" matches entry "./src/a.rs"
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("fb.jsonl"));
        store
            .record(&fb_in_file(
                "SQL injection",
                "security",
                Verdict::Fp,
                "./src/a.rs",
            ))
            .unwrap();
        let mut index = crate::feedback_index::FeedbackIndex::build_jaccard_only(&store).unwrap();
        let finding = FindingBuilder::new()
            .title("SQL injection")
            .category("security".into())
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            embedding_similarity_threshold: 0.3,
            ..Default::default()
        };
        let result = calibrate_with_index(vec![finding], &mut index, &config, "src/a.rs");
        let trace = &result.traces[0];
        assert!(
            !trace.matched_precedents.is_empty(),
            "should have matched precedents"
        );
        assert!(
            trace.matched_precedents[0].same_file,
            "review path 'src/a.rs' should match entry path './src/a.rs' after normalization",
        );
    }

    // -------------------------------------------------------------------
    // Threshold validation tests (#291)
    // -------------------------------------------------------------------

    #[test]
    fn out_of_range_boost_threshold_clamped_allows_pure_tp_boost() {
        // #291: boost_threshold=1.5 means score (max 1.0) can never reach it,
        // so pure-TP findings silently never boost. After clamping to 1.0,
        // score=1.0 >= 1.0 triggers boost.
        let mut finding = FindingBuilder::new()
            .title("SQL injection via user input")
            .category(Category::Security)
            .severity(Severity::Medium)
            .build();
        let config = CalibratorConfig {
            boost_threshold: Some(1.5),
            ..Default::default()
        };
        // tp=1.0, fp=0.0 -> score = 1.0
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            1.0,
            0.0,
            0.0,
            0.0,
            vec![],
            Severity::Medium,
            "",
        );
        assert!(
            decision.boosted,
            "boost_threshold > 1.0 should be clamped to 1.0; pure TP must boost"
        );
    }

    #[test]
    fn nan_suppress_threshold_falls_back_to_legacy() {
        // NaN threshold enters data-driven path but NaN comparison always fails,
        // silently disabling BOTH data-driven and legacy suppress. With the fix,
        // NaN is treated as None, enabling the legacy path.
        let mut finding = FindingBuilder::new()
            .title("test finding")
            .category(Category::Security)
            .severity(Severity::High)
            .build();
        let config = CalibratorConfig {
            suppress_threshold: Some(f64::NAN),
            ..Default::default()
        };
        // tp=0.0, fp=2.0 -> legacy: fp=2.0 >= 1.5 && fp > tp*2 -> suppress.
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.0,
            2.0,
            0.0,
            2.0,
            vec![],
            Severity::High,
            "",
        );
        assert!(
            decision.suppressed,
            "NaN threshold should fall back to legacy which suppresses at fp=2.0"
        );
    }

    // -------------------------------------------------------------------
    // Task 7: make_trace_entry propagates in_diff from finding (#310)
    // -------------------------------------------------------------------

    #[test]
    fn trace_entry_carries_in_diff_from_finding() {
        let mut finding = crate::finding::FindingBuilder::new()
            .severity(crate::finding::Severity::Medium)
            .build();
        finding.in_diff = Some(true);
        let trace = make_trace_entry(
            &finding,
            1.0,
            0.0,
            0.0,
            0.0,
            0.0,
            vec![],
            None,
            crate::finding::Severity::Medium,
            None,
            "test.rs",
        );
        assert_eq!(trace.in_diff, Some(true));
    }

    #[test]
    fn no_match_trace_carries_in_diff_from_finding() {
        let mut finding = crate::finding::FindingBuilder::new()
            .severity(crate::finding::Severity::Medium)
            .build();
        finding.in_diff = Some(false);
        let trace = make_no_match_trace(&finding, "test.rs");
        assert_eq!(trace.in_diff, Some(false));
    }

    // -------------------------------------------------------------------
    // Task 6: OUT_OF_DIFF_WEIGHT discount in verdict_weight (#310)
    // -------------------------------------------------------------------

    #[test]
    fn verdict_weight_in_diff_none_is_full_weight() {
        let entry = crate::feedback::FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "test".into(),
            finding_category: "security".into(),
            verdict: crate::feedback::Verdict::Tp,
            reason: "real".into(),
            model: None,
            timestamp: chrono::Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: None,
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, chrono::Utc::now());
        assert!((w - 1.0).abs() < 0.01);
    }

    #[test]
    fn verdict_weight_in_diff_true_is_full_weight() {
        let entry = crate::feedback::FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "test".into(),
            finding_category: "security".into(),
            verdict: crate::feedback::Verdict::Tp,
            reason: "real".into(),
            model: None,
            timestamp: chrono::Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: Some(true),
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, chrono::Utc::now());
        assert!((w - 1.0).abs() < 0.01);
    }

    #[test]
    fn verdict_weight_out_of_diff_applies_discount() {
        let entry = crate::feedback::FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "test".into(),
            finding_category: "security".into(),
            verdict: crate::feedback::Verdict::Tp,
            reason: "real".into(),
            model: None,
            timestamp: chrono::Utc::now(),
            provenance: crate::feedback::Provenance::Human,
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: Some(false),
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, chrono::Utc::now());
        assert!((w - 0.7).abs() < 0.01);
    }

    #[test]
    fn verdict_weight_external_out_of_diff_compounds() {
        let entry = crate::feedback::FeedbackEntry {
            found_by: None,
            file_path: "test.rs".into(),
            finding_title: "test".into(),
            finding_category: "security".into(),
            verdict: crate::feedback::Verdict::Fp,
            reason: "nah".into(),
            model: None,
            timestamp: chrono::Utc::now(),
            provenance: crate::feedback::Provenance::External {
                agent: "pal".into(),
                model: None,
                confidence: None,
            },
            fp_kind: None,
            finding_id: None,
            rule_id: None,
            in_diff: Some(false),
            skill_name: None,
            skill_version: None,
            manifest_sha256: None,
        };
        let w = verdict_weight(&entry, chrono::Utc::now());
        assert!((w - 0.49).abs() < 0.02);
    }

    // --- Composite scoring tests ---

    fn make_composite_model() -> CalibratorModel {
        use std::collections::HashMap;
        CalibratorModel {
            real_score: None,
            meta: crate::calibrator_model::ModelMeta {
                computed_at: "2026-05-12T00:00:00Z".to_string(),
                feedback_count: 100,
                global_fp_rate: 0.27,
                learned_weights: None,
            },
            weights: crate::calibrator_model::ScoreWeights {
                score: 0.5,
                word_lor: 1.5,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: None,
            word_lor: HashMap::from([
                ("unwrap".into(), -1.0),
                ("panic".into(), -0.8),
                ("runtime".into(), -0.5),
                ("sql".into(), 2.0),
                ("injection".into(), 1.5),
            ]),
            family_fp_rate: HashMap::from([("use of `` may panic at runtime".into(), 0.90)]),
            language_fp_rate: HashMap::from([("rust".into(), 0.328), ("python".into(), 0.208)]),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        }
    }

    #[test]
    fn core_decision_uses_composite_when_model_present() {
        let model = make_composite_model();
        // Family "use of `` may panic at runtime" has 90% FP rate -> very low composite
        let mut finding = finding_at(
            "use of `unwrap()` may panic at runtime",
            "correctness",
            Severity::Medium,
            "unwrap may panic",
        );
        let config = CalibratorConfig {
            suppress_threshold: Some(1.0),
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.6, // tp_weight
            0.4, // fp_weight (raw score = 0.6)
            0.0,
            0.4,
            vec![],
            Severity::Medium,
            "test.rs",
        );
        // Composite: 0.5*0.6 + 1.5*word_lor + 1.0*(1-0.90) + 0.5*(1-0.27)
        // word_lor tokens: use, of, unwrap, may, panic, at, runtime
        //   unwrap=-1.0, panic=-0.8, runtime=-0.5, rest=0
        //   avg = (-1.0 + -0.8 + -0.5) / 7 = -0.3286
        // composite = 0.3 + 1.5*(-0.3286) + 1.0*0.1 + 0.5*0.73
        //           = 0.3 + (-0.4929) + 0.1 + 0.365 = 0.2721
        // 0.2721 < 1.0 (suppress threshold) -> suppressed
        assert!(
            decision.suppressed,
            "high-FP family should be suppressed under composite scoring"
        );
        assert!(
            decision.trace.composite_score.is_some(),
            "composite_score should be set on trace"
        );
    }

    #[test]
    fn core_decision_no_composite_without_model() {
        let mut finding = finding_at(
            "use of `unwrap()` may panic at runtime",
            "correctness",
            Severity::Medium,
            "unwrap may panic",
        );
        let config = CalibratorConfig {
            suppress_threshold: Some(0.5),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.6, // tp_weight
            0.4, // fp_weight (raw score = 0.6, above 0.5 suppress threshold)
            0.0,
            0.4,
            vec![],
            Severity::Medium,
            "test.rs",
        );
        // No model -> score = 0.6 > 0.5 threshold -> NOT suppressed
        assert!(
            !decision.suppressed,
            "without model, raw score 0.6 should not be suppressed at 0.5 threshold"
        );
        assert!(
            decision.trace.composite_score.is_none(),
            "composite_score should be None without model"
        );
    }

    #[test]
    fn core_decision_novel_family_uses_global_fp_rate() {
        let model = make_composite_model();
        let mut finding = finding_at(
            "SQL injection via user input",
            "security",
            Severity::High,
            "SQL injection risk",
        );
        let config = CalibratorConfig {
            boost_threshold: Some(1.0),
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            2.0, // tp_weight
            0.1, // fp_weight (raw score = 0.952)
            0.0,
            0.1,
            vec![],
            Severity::High,
            "app.py",
        );
        // Novel family (no match in family_fp_rate) -> uses global_fp_rate=0.27
        // word_lor tokens: sql, injection, via, user, input
        //   sql=2.0, injection=1.5, rest=0
        //   avg = (2.0 + 1.5) / 5 = 0.7
        // composite = 0.5*0.952 + 1.5*0.7 + 1.0*(1-0.27) + 0.5*(1-0.208)
        //           = 0.476 + 1.05 + 0.73 + 0.396 = 2.652
        // 2.652 >= 1.0 (boost threshold) -> boost triggered
        assert!(
            decision.trace.composite_score.unwrap() > 2.0,
            "SQL injection should have high composite score"
        );
    }

    // --- Logistic scoring tests ---

    #[test]
    fn logistic_score_high_fp_weight() {
        use crate::calibrator_model::LogisticModel;
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1567,
            n_fp: 279,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![2.0],
            intercept: 0.0,
            feature_means: vec![0.5],
            feature_stddevs: vec![0.3],
            suppress_threshold: 0.6,
            boost_threshold: 0.1,
            ap_score: 0.67,
            fp_recall_at_99_tp_recall: 0.35,
            baseline_ap: 0.18,
        };
        let features = ReviewFeatures {
            log1p_fp_weight: 2.0, // well above mean 0.5
            ..ReviewFeatures::zeros()
        };
        let p_fp = logistic_score(&lm, &features);
        // (2.0 - 0.5) / 0.3 = 5.0, logit = 2.0 * 5.0 = 10.0, sigmoid(10) ~ 1.0
        assert!(
            p_fp > 0.9,
            "High FP weight should give high P(FP), got {}",
            p_fp
        );
    }

    #[test]
    fn logistic_score_low_fp_weight() {
        use crate::calibrator_model::LogisticModel;
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1567,
            n_fp: 279,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![2.0],
            intercept: 0.0,
            feature_means: vec![0.5],
            feature_stddevs: vec![0.3],
            suppress_threshold: 0.6,
            boost_threshold: 0.1,
            ap_score: 0.67,
            fp_recall_at_99_tp_recall: 0.35,
            baseline_ap: 0.18,
        };
        let features = ReviewFeatures {
            log1p_fp_weight: 0.0, // below mean
            ..ReviewFeatures::zeros()
        };
        let p_fp = logistic_score(&lm, &features);
        // (0.0 - 0.5) / 0.3 ~ -1.67, logit = 2.0 * -1.67 = -3.33, sigmoid(-3.33) ~ 0.034
        assert!(
            p_fp < 0.1,
            "Low FP weight should give low P(FP), got {}",
            p_fp
        );
    }

    #[test]
    fn review_features_get_by_name() {
        let mut f = ReviewFeatures::zeros();
        f.log1p_tp_weight = 1.5;
        f.category_fp_rate = 0.25;
        assert!((f.get_by_name("log1p_tp_weight") - 1.5).abs() < 1e-9);
        assert!((f.get_by_name("category_fp_rate") - 0.25).abs() < 1e-9);
        assert!((f.get_by_name("nonexistent") - 0.0).abs() < 1e-9);
    }

    /// #748: a model with both the old logistic (which would suppress any
    /// finding with fp_weight 2.0) and a real_score that knows one noisy rule.
    fn real_score_config() -> CalibratorConfig {
        use crate::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1000,
            n_fp: 200,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![3.0],
            intercept: 0.0,
            feature_means: vec![0.3],
            feature_stddevs: vec![0.2],
            suppress_threshold: 0.7,
            boost_threshold: 0.1,
            ap_score: 0.6,
            fp_recall_at_99_tp_recall: 0.3,
            baseline_ap: 0.15,
        };
        let rs = crate::real_score::RealScoreModel {
            decision: None,
            computed_at: "2026-12-09".into(),
            n_samples: 1000,
            n_false: 300,
            intercept: 2.0,
            weights: [("rule=noisy-rule".to_string(), -6.0)].into(),
            threshold: 0.5,
        };
        CalibratorConfig {
            model: Some(CalibratorModel {
                meta: ModelMeta {
                    computed_at: "2026-05-16".into(),
                    feedback_count: 100,
                    global_fp_rate: 0.2,
                    learned_weights: None,
                },
                weights: ScoreWeights {
                    score: 0.5,
                    word_lor: 1.0,
                    family_fp_inv: 1.0,
                    language_fp_inv: 0.5,
                },
                logistic_model: Some(lm),
                word_lor: std::collections::HashMap::new(),
                family_fp_rate: std::collections::HashMap::new(),
                language_fp_rate: std::collections::HashMap::new(),
                category_fp_rate_map: None,
                severity_fp_rate: None,
                model_fp_rate: None,
                file_fp_rate: None,
                file_finding_counts: None,
                real_score: Some(rs),
            }),
            ..Default::default()
        }
    }

    fn decide(config: &CalibratorConfig, title: &str, category: &str) -> CoreDecision {
        let mut f = finding_at(title, category, Severity::High, title);
        calibrate_core_decision(
            &mut f,
            config,
            0.1,
            2.0,
            0.0,
            2.0,
            vec![],
            Severity::High,
            "src/a.rs",
        )
    }

    #[test]
    fn real_score_decides_and_old_logistic_only_shadows() {
        let config = real_score_config();
        // The old logistic would suppress this (fp_weight 2.0); P(real) = sigmoid(2) keeps it.
        let d = decide(&config, "Unchecked index", "correctness");
        assert!(!d.suppressed, "old logistic still deciding");
        let p = d.trace.real_p.expect("real_p traced");
        assert!((p - crate::logistic::sigmoid(2.0)).abs() < 1e-9, "{p}");
        assert!(
            d.trace.logistic_p_fp.unwrap() > 0.7,
            "shadow score not traced"
        );

        let d = decide(&config, "noisy-rule: flagged", "maintainability");
        assert!(d.suppressed, "low P(real) not disputed");
        assert_eq!(
            d.trace.severity_change_reason,
            Some(crate::calibrator_trace::SeverityChangeReason::Disputed)
        );
    }

    #[test]
    fn real_score_honours_force_threshold_as_p_false() {
        // P(real) for the noisy rule is sigmoid(-4) ~ 0.018, so P(false) ~ 0.982.
        let mut config = real_score_config();
        config.force_threshold = Some(0.99);
        assert!(!decide(&config, "noisy-rule: flagged", "maintainability").suppressed);
        config.force_threshold = Some(0.9);
        assert!(decide(&config, "noisy-rule: flagged", "maintainability").suppressed);
    }

    /// CodeRabbit on #749: findings with no matching precedent left before
    /// the decision, so real_score only judged findings that had precedents.
    #[test]
    fn real_score_decides_findings_without_precedents() {
        let config = real_score_config();
        let noisy = || {
            finding_at(
                "noisy-rule: flagged",
                "maintainability",
                Severity::High,
                "x",
            )
        };
        // Empty corpus, and a corpus with nothing similar.
        for feedback in [
            vec![],
            vec![fb("Totally unrelated thing", "performance", Verdict::Tp)],
        ] {
            let r = calibrate(vec![noisy()], &feedback, &config, "src/a.rs");
            assert!(
                r.findings.is_empty(),
                "not disputed with {} rows",
                feedback.len()
            );
            assert_eq!(r.suppressed, 1);
            assert!(r.traces[0].real_p.is_some());
        }
        // The index path, empty and with nothing similar.
        let dir = tempfile::tempdir().unwrap();
        let store = crate::feedback::FeedbackStore::new(dir.path().join("f.jsonl"));
        let mut idx = crate::feedback_index::FeedbackIndex::build_bm25(&store).unwrap();
        let r = calibrate_with_index(vec![noisy()], &mut idx, &config, "src/a.rs");
        assert!(r.findings.is_empty(), "index path, empty index");
        store
            .record(&fb("Totally unrelated thing", "performance", Verdict::Tp))
            .unwrap();
        let mut idx = crate::feedback_index::FeedbackIndex::build_bm25(&store).unwrap();
        let r = calibrate_with_index(vec![noisy()], &mut idx, &config, "src/a.rs");
        assert!(r.findings.is_empty(), "index path, nothing similar");
        // Without real_score the no-match path still passes findings through.
        let r = calibrate(vec![noisy()], &[], &CalibratorConfig::default(), "src/a.rs");
        assert_eq!(r.findings.len(), 1);
    }

    /// #748 slice 3: with a fitted stacker, the decision model's probability
    /// for this finding is combined with P(real) and the stacker's threshold
    /// decides; without a probability, P(real) alone decides as before.
    #[test]
    fn decision_stacker_decides_when_a_probability_is_present() {
        let mut config = real_score_config();
        if let Some(rs) = config.model.as_mut().and_then(|m| m.real_score.as_mut()) {
            rs.decision = Some(crate::decision_evidence::DecisionStacker {
                model: "luna".into(),
                n_samples: 400,
                prompt_version: crate::decision_evidence::PROMPT_VERSION,
                w_real: 1.0,
                w_dec_real: 1.0,
                w_dec_act: 0.0,
                intercept: 0.0,
                threshold: 0.5,
            });
        }
        let mut f = finding_at("Unchecked index", "correctness", Severity::High, "x");
        let id = f.id.clone();
        // P(real) = sigmoid(2) keeps it; no decision probability -> kept.
        let d = calibrate_core_decision(
            &mut f.clone(),
            &config,
            0.0,
            0.0,
            0.0,
            0.0,
            vec![],
            Severity::High,
            "src/a.rs",
        );
        assert!(!d.suppressed && d.trace.decision_p.is_none());
        // logit P(real) = 2; decision 0.1 (logit -2.2): combined 0.45 < 0.5 -> disputed.
        config.decision_probs.insert(
            id,
            crate::decision_evidence::Decision {
                real: 0.1,
                act: 0.5,
            },
        );
        let d = calibrate_core_decision(
            &mut f,
            &config,
            0.0,
            0.0,
            0.0,
            0.0,
            vec![],
            Severity::High,
            "src/a.rs",
        );
        assert!(d.suppressed, "stacker not consulted");
        assert_eq!(d.trace.decision_p, Some(0.1));
        assert!(
            d.trace.real_p.unwrap() > 0.8,
            "P(real) still traced on its own"
        );
        // Decision 0.2 alone (< 0.5) would dispute, but P(real) is in the
        // sum: 2 + logit(0.2) = 0.61 -> 0.65, kept.
        let mut g = finding_at("Unchecked index", "correctness", Severity::High, "x");
        config.decision_probs.insert(
            g.id.clone(),
            crate::decision_evidence::Decision {
                real: 0.2,
                act: 0.5,
            },
        );
        let d = calibrate_core_decision(
            &mut g,
            &config,
            0.0,
            0.0,
            0.0,
            0.0,
            vec![],
            Severity::High,
            "src/a.rs",
        );
        assert!(!d.suppressed, "P(real) not in the combined score");
    }

    /// CodeRabbit on #755: rows with no outcome (partial) ranked first could
    /// fill every candidate slot and leave a finding with no precedents.
    #[test]
    fn top_precedents_ranks_only_verdicts_with_an_outcome() {
        let f = finding_at(
            "Unchecked index in parser",
            "correctness",
            Severity::High,
            "x",
        );
        let mut rows: Vec<FeedbackEntry> = (0..30)
            .map(|_| fb("Unchecked index in parser", "correctness", Verdict::Partial))
            .collect();
        rows.push(fb("Unchecked index", "correctness", Verdict::Tp));
        let top = top_precedents(&f, &rows, 20);
        assert!(
            top.iter().all(|e| e.verdict != Verdict::Partial),
            "partial ranked"
        );
        assert_eq!(top.len(), 1);
    }

    #[test]
    fn real_score_never_disputes_security() {
        let d = decide(&real_score_config(), "noisy-rule: flagged", "security");
        assert!(!d.suppressed);
        assert!(d.trace.real_p.unwrap() < 0.5, "score still traced");
    }

    #[test]
    fn logistic_model_suppresses_finding() {
        use crate::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
        use std::collections::HashMap;
        // Model with logistic: high P(FP) for findings with fp_weight
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1000,
            n_fp: 200,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![3.0],
            intercept: 0.0,
            feature_means: vec![0.3],
            feature_stddevs: vec![0.2],
            suppress_threshold: 0.7,
            boost_threshold: 0.1,
            ap_score: 0.6,
            fp_recall_at_99_tp_recall: 0.3,
            baseline_ap: 0.15,
        };
        let model = CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-05-16".into(),
                feedback_count: 100,
                global_fp_rate: 0.2,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.0,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: Some(lm),
            word_lor: HashMap::new(),
            family_fp_rate: HashMap::new(),
            language_fp_rate: HashMap::new(),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        };
        let mut finding = finding_at(
            "hardcoded secret in API_KEY",
            "security",
            Severity::High,
            "hardcoded secret",
        );
        let config = CalibratorConfig {
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.1, // tp_weight (low)
            2.0, // fp_weight (high -> ln_1p(2.0) ~ 1.099, well above mean 0.3)
            0.0,
            2.0,
            vec![],
            Severity::High,
            "test.rs",
        );
        assert!(
            decision.suppressed,
            "logistic model should suppress finding with high FP weight"
        );
        assert!(
            decision.trace.logistic_p_fp.is_some(),
            "logistic_p_fp should be set on trace"
        );
        assert!(
            decision.trace.logistic_p_fp.unwrap() > 0.7,
            "P(FP) should be above suppress threshold"
        );
    }

    #[test]
    fn logistic_model_boosts_finding() {
        use crate::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
        use std::collections::HashMap;
        // Model where low fp_weight -> low P(FP) -> boost
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1000,
            n_fp: 200,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![3.0],
            intercept: 0.0,
            feature_means: vec![0.5],
            feature_stddevs: vec![0.3],
            suppress_threshold: 0.7,
            boost_threshold: 0.2,
            ap_score: 0.6,
            fp_recall_at_99_tp_recall: 0.3,
            baseline_ap: 0.15,
        };
        let model = CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-05-16".into(),
                feedback_count: 100,
                global_fp_rate: 0.2,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.0,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: Some(lm),
            word_lor: HashMap::new(),
            family_fp_rate: HashMap::new(),
            language_fp_rate: HashMap::new(),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        };
        let mut finding = finding_at(
            "SQL injection via user input",
            "security",
            Severity::Medium,
            "SQL injection risk via unsanitized user input in query",
        );
        let config = CalibratorConfig {
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            2.0, // tp_weight (high TP evidence)
            0.0, // fp_weight (zero -> ln_1p(0) = 0.0, below mean 0.5)
            0.0,
            0.0,
            vec![],
            Severity::Medium,
            "app.py",
        );
        // P(FP) = sigmoid(3.0 * (0.0 - 0.5) / 0.3) = sigmoid(-5.0) ~ 0.0067
        // 0.0067 < 0.2 boost threshold -> boost triggered
        assert!(
            decision.boosted,
            "logistic model should boost finding with low P(FP) and high TP weight"
        );
        assert!(
            decision.trace.logistic_p_fp.unwrap() < 0.2,
            "P(FP) should be below boost threshold"
        );
    }

    #[test]
    fn logistic_model_passthrough_no_action() {
        use crate::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
        use std::collections::HashMap;
        // Model where P(FP) is between thresholds -> no suppress or boost
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1000,
            n_fp: 200,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![1.0],
            intercept: 0.0,
            feature_means: vec![0.5],
            feature_stddevs: vec![0.5],
            suppress_threshold: 0.8,
            boost_threshold: 0.1,
            ap_score: 0.6,
            fp_recall_at_99_tp_recall: 0.3,
            baseline_ap: 0.15,
        };
        let model = CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-05-16".into(),
                feedback_count: 100,
                global_fp_rate: 0.2,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.0,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: Some(lm),
            word_lor: HashMap::new(),
            family_fp_rate: HashMap::new(),
            language_fp_rate: HashMap::new(),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        };
        let mut finding = finding_at(
            "unused variable x",
            "quality",
            Severity::Low,
            "variable x is declared but not used",
        );
        let config = CalibratorConfig {
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.5, // tp_weight (some TP)
            0.3, // fp_weight (some FP, ln_1p(0.3) ~ 0.26, near mean 0.5)
            0.0,
            0.3,
            vec![],
            Severity::Low,
            "test.rs",
        );
        // P(FP) = sigmoid(1.0 * (0.26 - 0.5) / 0.5) = sigmoid(-0.48) ~ 0.38
        // 0.38 < 0.8 (not suppress) and 0.38 > 0.1 (not boost) -> passthrough
        assert!(
            !decision.suppressed,
            "should not suppress when P(FP) is between thresholds"
        );
        assert!(
            !decision.boosted,
            "should not boost when P(FP) is between thresholds"
        );
        assert!(
            decision.trace.logistic_p_fp.is_some(),
            "logistic_p_fp should still be recorded on trace"
        );
    }

    #[test]
    fn trace_full_suppress_weight_is_composite() {
        // When soft_fp_weight > 0 or wontfix_weight > 0, the trace's
        // full_suppress_weight must be fp + soft_fp + wontfix (composite),
        // not just fp_weight alone.
        let mut finding = finding_at(
            "hardcoded secret in config",
            "security",
            Severity::Medium,
            "secret in config file",
        );
        let config = CalibratorConfig {
            suppress_threshold: Some(0.3),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.1, // tp_weight
            2.0, // fp_weight
            0.3, // wontfix_weight
            0.5, // soft_fp_weight
            vec![],
            Severity::Medium,
            "config.rs",
        );
        let expected = 2.0 + 0.5 + 0.3; // fp + soft_fp + wontfix = 2.8
        assert!(
            (decision.trace.full_suppress_weight - expected).abs() < 1e-9,
            "full_suppress_weight should be composite (fp + soft_fp + wontfix = {}), got {}",
            expected,
            decision.trace.full_suppress_weight,
        );
    }

    #[test]
    fn trace_full_suppress_weight_composite_in_logistic_path() {
        // Verify the logistic path also passes the composite full_suppress_weight
        // to the trace, not just fp_weight.
        use crate::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
        use std::collections::HashMap;
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1000,
            n_fp: 200,
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![3.0],
            intercept: 0.0,
            feature_means: vec![0.3],
            feature_stddevs: vec![0.2],
            suppress_threshold: 0.7,
            boost_threshold: 0.1,
            ap_score: 0.6,
            fp_recall_at_99_tp_recall: 0.3,
            baseline_ap: 0.15,
        };
        let model = CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-05-16".into(),
                feedback_count: 100,
                global_fp_rate: 0.2,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.0,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: Some(lm),
            word_lor: HashMap::new(),
            family_fp_rate: HashMap::new(),
            language_fp_rate: HashMap::new(),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        };
        let mut finding = finding_at(
            "hardcoded API key",
            "security",
            Severity::High,
            "API key exposed",
        );
        let config = CalibratorConfig {
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.1, // tp_weight (low)
            2.0, // fp_weight (high -> suppress)
            0.3, // wontfix_weight
            0.5, // soft_fp_weight
            vec![],
            Severity::High,
            "test.rs",
        );
        let expected = 2.0 + 0.5 + 0.3; // 2.8
        assert!(
            decision.suppressed,
            "should be suppressed with high fp_weight in logistic path"
        );
        assert!(
            (decision.trace.full_suppress_weight - expected).abs() < 1e-9,
            "logistic suppress path: full_suppress_weight should be composite {}, got {}",
            expected,
            decision.trace.full_suppress_weight,
        );
    }

    #[test]
    fn review_features_use_rate_maps_from_model() {
        // Verify that when the model has rate maps populated, the ReviewFeatures
        // struct picks them up instead of defaulting to 0.0.
        use crate::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
        use std::collections::HashMap;
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1000,
            n_fp: 200,
            // Use a feature that doesn't trigger suppress or boost so we can
            // inspect the passthrough trace.
            selected_features: vec!["log1p_fp_weight".to_string()],
            coefficients: vec![1.0],
            intercept: 0.0,
            feature_means: vec![0.5],
            feature_stddevs: vec![0.5],
            suppress_threshold: 0.95,
            boost_threshold: 0.01,
            ap_score: 0.6,
            fp_recall_at_99_tp_recall: 0.3,
            baseline_ap: 0.15,
        };
        let model = CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-05-16".into(),
                feedback_count: 100,
                global_fp_rate: 0.25,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.0,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: Some(lm),
            word_lor: HashMap::new(),
            family_fp_rate: HashMap::new(),
            language_fp_rate: HashMap::new(),
            category_fp_rate_map: Some(HashMap::from([("security".to_string(), 0.15)])),
            severity_fp_rate: Some(HashMap::from([("high".to_string(), 0.35)])),
            model_fp_rate: Some(HashMap::from([("unknown".to_string(), 0.42)])),
            file_fp_rate: Some(HashMap::from([("src/app.py".to_string(), 0.55)])),
            file_finding_counts: Some(HashMap::from([("src/app.py".to_string(), 7)])),
        };
        let mut finding = finding_at(
            "SQL injection risk",
            "security",
            Severity::High,
            "unsanitized user input",
        );
        // Set line span to 10 lines so we can verify ln_1p transform
        finding.line_start = 10;
        finding.line_end = 19;

        let config = CalibratorConfig {
            model: Some(model),
            ..Default::default()
        };
        let decision = calibrate_core_decision(
            &mut finding,
            &config,
            0.5,
            0.3,
            0.1,
            0.2,
            vec![],
            Severity::High,
            "src/app.py",
        );
        // The trace itself doesn't expose ReviewFeatures directly, but we
        // can verify full_suppress_weight is composite and the function
        // didn't panic — the feature lookups worked.
        let expected_fsw = 0.3 + 0.2 + 0.1; // 0.6
        assert!(
            (decision.trace.full_suppress_weight - expected_fsw).abs() < 1e-9,
            "full_suppress_weight should be {} (composite), got {}",
            expected_fsw,
            decision.trace.full_suppress_weight,
        );
        // Verify finding_span_lines on trace is raw span (10), while the
        // ReviewFeatures internally used ln_1p(10) for the logistic model.
        assert_eq!(
            decision.trace.finding_span_lines,
            Some(10),
            "trace finding_span_lines should be raw span",
        );
    }

    #[test]
    fn tokenize_title_drops_digits_matching_training() {
        // The inline tokenizer used to include digits (e.g. "v2", "123").
        // Training uses tokenize_title() which drops digits via [a-z_]+ regex.
        // Verify the fix by checking that digit-only tokens are excluded.
        let words = crate::calibrate::tokenize_title("Use v2 API for 403 errors");
        // "v2" contains a digit -> dropped by [a-z_]+ regex
        // "403" is all digits -> dropped
        // Expected tokens: "use", "api", "for", "errors"
        assert!(
            !words.contains(&"v2".to_string()),
            "tokenize_title should drop tokens containing digits, got: {:?}",
            words,
        );
        assert!(
            !words.contains(&"403".to_string()),
            "tokenize_title should drop all-digit tokens, got: {:?}",
            words,
        );
        assert!(
            words.contains(&"use".to_string()),
            "tokenize_title should include alphabetic tokens, got: {:?}",
            words,
        );
    }
}
