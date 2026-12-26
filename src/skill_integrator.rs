//! Deterministic integrator stage for the skills framework (issue #411).
//!
//! Takes findings from all skill-matrix cells, clusters them by composite
//! key, merges overlapping findings within each cluster using noisy-or
//! confidence fusion, suppresses below a confidence floor, and produces
//! a deterministically sorted output. Two findings from one cell are never
//! clustered together (#886).
//!
//! **No LLM calls** -- this module is pure, deterministic Rust.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::Utc;

use crate::finding::{Finding, Severity, new_finding_ulid};
use crate::skill_audit::{AuditWriter, ClusterKey, IntegratorDecision, IntegratorDecisionRecord};
use crate::skill_prompt_defense::sanitize_output;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default confidence floor: findings below this are suppressed.
const DEFAULT_CONFIDENCE_FLOOR: f64 = 0.30;

// ---------------------------------------------------------------------------
// TaggedFinding
// ---------------------------------------------------------------------------

/// A finding annotated with the file path it originated from.
///
/// `Finding` does not carry a `file_path` field; the skill executor associates
/// findings with files through `CellSpec`. The integration layer must pair
/// each finding with its file path before passing to [`integrate`].
#[derive(Debug, Clone)]
pub struct TaggedFinding {
    pub file_path: String,
    pub finding: Finding,
}

// ---------------------------------------------------------------------------
// IntegratorConfig
// ---------------------------------------------------------------------------

/// Configuration for the integrator stage.
pub struct IntegratorConfig {
    /// Parent review run ID (ULID).
    pub run_id: String,
    /// Findings below this confidence are suppressed (default 0.30).
    pub confidence_floor: f64,
    /// Optional audit writer for `IntegratorDecisionRecord` rows.
    pub audit_writer: Option<Arc<AuditWriter<IntegratorDecisionRecord>>>,
}

impl Default for IntegratorConfig {
    fn default() -> Self {
        Self {
            run_id: new_finding_ulid(),
            confidence_floor: DEFAULT_CONFIDENCE_FLOOR,
            audit_writer: None,
        }
    }
}

// ---------------------------------------------------------------------------
// IntegratorOutput
// ---------------------------------------------------------------------------

/// Output of the integrator stage.
#[derive(Debug)]
pub struct IntegratorOutput {
    /// Findings that passed the confidence floor, sorted by severity desc,
    /// confidence desc, then (file_path, line_start).
    pub findings: Vec<Finding>,
    /// Findings that were suppressed (below confidence floor).
    pub suppressed: Vec<Finding>,
    /// All decision records (one per cluster).
    pub decisions: Vec<IntegratorDecisionRecord>,
}

// ---------------------------------------------------------------------------
// Primary clustering key
// ---------------------------------------------------------------------------

/// Primary composite key for clustering: `(file_path, rule_id)`.
///
/// Deliberately coarse. Findings from a rule engine group by that rule;
/// every LLM finding in a file shares one bucket (`rule_id: None`) and is
/// discriminated entirely by [`should_merge_into_cluster`].
///
/// #498 keyed this on the whole title slug, so no two axes ever shared a
/// key. Keying it on `category` was no better: category is assigned BY the
/// axis, so a security axis and a correctness axis describing one defect
/// still land in different buckets. Anything axis-correlated in the primary
/// key reproduces the bug. The line-overlap and title-topic checks are what
/// discriminate.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PrimaryKey {
    file_path: String,
    rule_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Public helpers
// ---------------------------------------------------------------------------

/// Human-readable kind label for a finding, recorded on the audit row.
///
/// Returns `rule_id` if present (AST/linter findings), otherwise the
/// finding's `category`. This is a LABEL, not the clustering key -- see
/// [`PrimaryKey`] for why nothing axis-correlated may gate the merge.
pub(crate) fn finding_kind(finding: &Finding) -> String {
    if let Some(ref rule_id) = finding.rule_id
        && !rule_id.is_empty()
    {
        return rule_id.clone();
    }
    finding.category.as_str().to_owned()
}

/// Tokens from a finding title that carry topic signal.
///
/// Slug tokens minus single characters and generic connectors, so title
/// overlap is measured on words that actually name the defect.
fn topic_tokens(title: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "a", "an", "the", "in", "on", "of", "to", "for", "with", "and", "or", "not", "is", "are",
        "was", "be", "by", "at", "from", "into", "via", "this", "that", "it", "its", "as", "when",
        "if", "no", "can", "may", "should", "could", "does", "do",
    ];
    normalize_title_slug(title)
        .split('-')
        .filter(|t| t.len() > 1 && !STOPWORDS.contains(t))
        .map(str::to_owned)
        .collect()
}

/// Count topic tokens two titles share, and the token count of the shorter
/// title. Returns `None` when either title has no topic tokens at all.
fn shared_topic_tokens(a: &str, b: &str) -> Option<(usize, usize)> {
    let ta = topic_tokens(a);
    let tb = topic_tokens(b);
    if ta.is_empty() || tb.is_empty() {
        return None;
    }
    let shared = ta.iter().filter(|t| tb.contains(t)).count();
    Some((shared, ta.len().min(tb.len())))
}

/// Whether two titles describe the same topic, judged on title text alone.
///
/// True when they share at least two topic tokens, or one token when the
/// shorter title only has one or two to give.
///
/// ponytail: token overlap, not embeddings. Upgrade to a similarity model
/// only if the audit log shows cross-axis duplicates surviving this gate.
fn titles_share_topic(a: &str, b: &str) -> bool {
    // Reflexivity. A title made entirely of vendor terms or stopwords
    // ("Potential Vulnerability") has no topic tokens at all, and without
    // this it would refuse to merge with an identical copy of itself.
    let (ra, rb) = (a.trim(), b.trim());
    if !ra.is_empty() && ra.eq_ignore_ascii_case(rb) {
        return true;
    }

    match shared_topic_tokens(a, b) {
        Some((shared, shorter)) => shared >= 2 || (shared == 1 && shorter <= 2),
        None => false,
    }
}

/// Whether one line range fully contains the other.
///
/// Stronger evidence than the 50% test in [`ranges_overlap_enough`]: two
/// axes that bracket the same code are far more likely to be describing one
/// defect than two whose ranges merely graze.
fn range_contains(a: (u32, u32), b: (u32, u32)) -> bool {
    let (a_lo, a_hi) = (a.0.min(a.1), a.0.max(a.1));
    let (b_lo, b_hi) = (b.0.min(b.1), b.0.max(b.1));
    (a_lo <= b_lo && b_hi <= a_hi) || (b_lo <= a_lo && a_hi <= b_hi)
}

/// Same-topic test for two findings whose line ranges already overlap.
///
/// The title bar drops to a single shared token when one range fully
/// contains the other, because the range is then carrying real evidence of
/// its own. Cross-axis phrasings of one defect routinely share only the
/// noun: "Unsanitized input reaches the SQL query" and "SQL injection via
/// string concatenation" have exactly `sql` in common, and under a flat
/// two-token bar the integrator refuses every such pair -- which is #498
/// again, one layer down.
///
/// ponytail: the known cost is that two unrelated defects bracketing the
/// same lines and sharing one content word ("parser") will merge, keeping
/// only the higher-confidence body. The audit log showed it happening
/// inside one model answer (#886), which [`same_cell`] now rules out. Across
/// cells it stands: tighten by weighting tokens with corpus IDF if the log
/// shows it there.
fn findings_share_topic(a: &str, a_range: (u32, u32), b: &str, b_range: (u32, u32)) -> bool {
    if titles_share_topic(a, b) {
        return true;
    }
    range_contains(a_range, b_range)
        && shared_topic_tokens(a, b).is_some_and(|(shared, _)| shared >= 1)
}

/// Produce a deterministic slug from a finding title.
///
/// Lowercase, ASCII alphanumeric + dashes only, vendor terms stripped,
/// runs of dashes collapsed, leading/trailing dashes trimmed.
pub(crate) fn normalize_title_slug(title: &str) -> String {
    // Vendor terms to strip (common LLM prefixes/suffixes that add noise).
    const VENDOR_TERMS: &[&str] = &[
        "potential",
        "possible",
        "detected",
        "warning",
        "error",
        "issue",
        "finding",
        "vulnerability",
    ];

    let lower = title.to_lowercase();

    // Replace non-ASCII-alphanumeric chars with dashes.
    let slugged: String = lower
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();

    // Split on dashes, filter vendor terms, rejoin.
    let parts: Vec<&str> = slugged
        .split('-')
        .filter(|p| !p.is_empty() && !VENDOR_TERMS.contains(p))
        .collect();

    let joined = parts.join("-");

    // Collapse any remaining runs of dashes (defensive).
    collapse_dashes(&joined)
}

/// Collapse consecutive dashes into a single dash, trim leading/trailing.
fn collapse_dashes(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut prev_was_dash = true; // true to trim leading dashes
    for c in s.chars() {
        if c == '-' {
            if !prev_was_dash {
                result.push('-');
                prev_was_dash = true;
            }
        } else {
            result.push(c);
            prev_was_dash = false;
        }
    }
    // Trim trailing dash.
    if result.ends_with('-') {
        result.pop();
    }
    result
}

/// Check whether two line ranges overlap by at least 50% of the shorter
/// range's length.
///
/// Single-line ranges `(n, n)` have length 1 and overlap if they share any
/// line. A range `(a, b)` has length `b - a + 1`.
pub(crate) fn ranges_overlap_enough(a: (u32, u32), b: (u32, u32)) -> bool {
    let a_start = a.0.min(a.1);
    let a_end = a.0.max(a.1);
    let b_start = b.0.min(b.1);
    let b_end = b.0.max(b.1);

    let overlap_start = a_start.max(b_start);
    let overlap_end = a_end.min(b_end);

    if overlap_start > overlap_end {
        return false;
    }
    let overlap_len = overlap_end - overlap_start + 1;

    let a_len = a_end - a_start + 1;
    let b_len = b_end - b_start + 1;
    let shorter = a_len.min(b_len);

    // 50% threshold: overlap >= shorter / 2, but use integer math to
    // avoid floating-point: overlap * 2 >= shorter.
    u64::from(overlap_len) * 2 >= u64::from(shorter)
}

// ---------------------------------------------------------------------------
// Noisy-or confidence fusion
// ---------------------------------------------------------------------------

/// Compute noisy-or fusion: `1 - product(1 - c_i * w_i)`.
///
/// Each entry is `(confidence, weight)`. Confidences and weights are clamped
/// to [0, 1] internally. The result is bounded [0, 1].
fn noisy_or(pairs: &[(f64, f64)]) -> f64 {
    let product: f64 = pairs
        .iter()
        .map(|&(c, w)| {
            let c = c.clamp(0.0, 1.0);
            let w = w.clamp(0.0, 1.0);
            1.0 - c * w
        })
        .product();
    (1.0 - product).clamp(0.0, 1.0)
}

// ---------------------------------------------------------------------------
// Ensemble dedup helper
// ---------------------------------------------------------------------------

/// Groups for ensemble dedup: same `originating_skill` across different
/// models should collapse into a single source before noisy-or.
///
/// Returns `(confidence, weight)` pairs ready for noisy-or, where ensemble
/// duplicates (same skill, different models) are collapsed by taking the max
/// confidence among them.
fn collapse_ensemble_duplicates(findings: &[&TaggedFinding]) -> Vec<(f64, f64)> {
    collapse_with(findings, confidence_of)
}

/// The same collapse over computed confidences only, for the suppression
/// floor: a model-reported 0.9 must not lift a computed 0.2 over the floor
/// (noisy-or would make the pair 0.92).
fn collapse_computed_only(findings: &[&TaggedFinding]) -> Vec<(f64, f64)> {
    collapse_with(findings, |f| {
        f.confidence
            .filter(|c| c.is_finite())
            .map(|c| f64::from(c.clamp(0.0, 1.0)))
    })
}

fn collapse_with(
    findings: &[&TaggedFinding],
    pick: impl Fn(&Finding) -> Option<f64>,
) -> Vec<(f64, f64)> {
    // Group by originating_skill. Findings without originating_skill each
    // get their own unique key. A finding with no confidence contributes
    // nothing: a noisy-or over fabricated 0.5s reported agreement between
    // two axes as 0.75 confidence when neither had said anything.
    let mut skill_groups: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut anonymous_idx: u64 = 0;

    for tf in findings {
        let key = match &tf.finding.originating_skill {
            Some(skill) if !skill.is_empty() => skill.clone(),
            _ => {
                anonymous_idx += 1;
                format!("__anonymous_{anonymous_idx}")
            }
        };
        let group = skill_groups.entry(key).or_default();
        if let Some(conf) = pick(&tf.finding) {
            group.push(conf);
        }
    }

    // For each skill group with a known confidence, take the max. Weight is
    // 1.0 for all cross-skill contributions.
    skill_groups
        .values()
        .filter(|confs| !confs.is_empty())
        .map(|confs| {
            let max_conf = confs.iter().copied().fold(0.0_f64, f64::max);
            (max_conf, 1.0)
        })
        .collect()
}

/// The confidence a finding carries: the computed one, else what the model
/// reported (the axes ask for it in their output schema), else nothing.
/// Nothing stays nothing; the integrator does not invent a number.
fn confidence_of(f: &Finding) -> Option<f64> {
    let finite = |c: Option<f32>| c.filter(|c| c.is_finite());
    finite(f.confidence)
        .or_else(|| finite(f.llm_confidence))
        .map(|c| f64::from(c.clamp(0.0, 1.0)))
}

/// Extract severity label as a String.
fn severity_label(s: &Severity) -> String {
    match s {
        Severity::Critical => "critical",
        Severity::High => "high",
        Severity::Medium => "medium",
        Severity::Low => "low",
        Severity::Info => "info",
    }
    .to_owned()
}

// ---------------------------------------------------------------------------
// integrate (main entry point)
// ---------------------------------------------------------------------------

/// Deterministic integrator: cluster, merge, suppress, sort.
///
/// Accepts tagged findings (finding + file_path) from all skill-matrix cells.
/// Findings are consumed (moved in).
pub fn integrate(
    tagged_findings: Vec<TaggedFinding>,
    config: &IntegratorConfig,
) -> IntegratorOutput {
    if tagged_findings.is_empty() {
        return IntegratorOutput {
            findings: vec![],
            suppressed: vec![],
            decisions: vec![],
        };
    }

    // Step 1: Group by primary key (file_path, rule_id).
    let mut primary_groups: BTreeMap<PrimaryKey, Vec<TaggedFinding>> = BTreeMap::new();
    for tf in tagged_findings {
        let key = PrimaryKey {
            file_path: tf.file_path.clone(),
            rule_id: tf
                .finding
                .rule_id
                .as_ref()
                .filter(|r| !r.is_empty())
                .cloned(),
        };
        primary_groups.entry(key).or_default().push(tf);
    }

    // Step 2: Within each primary group, form merge clusters based on
    // line-range overlap (secondary key) or shared canonical_pattern.
    let mut all_findings: Vec<Finding> = Vec::new();
    let mut all_suppressed: Vec<Finding> = Vec::new();
    let mut all_decisions: Vec<IntegratorDecisionRecord> = Vec::new();

    for (primary_key, group) in &primary_groups {
        let clusters = form_line_clusters(group);

        for cluster in clusters {
            let (finding, decision) = process_cluster(&cluster, primary_key, config);

            // Write audit record if writer is present.
            if let Some(ref writer) = config.audit_writer
                && let Err(e) = writer.write(&decision)
            {
                tracing::warn!(
                    target: "quorum::skill_integrator",
                    error = %e,
                    "failed to write integrator decision audit record"
                );
            }

            match decision.decision {
                IntegratorDecision::Suppressed => {
                    all_suppressed.push(finding);
                }
                IntegratorDecision::Merged | IntegratorDecision::PassThrough => {
                    all_findings.push(finding);
                }
            }
            all_decisions.push(decision);
        }
    }

    // Step 3: Sort output deterministically.
    // Primary: severity desc, secondary: confidence desc, tertiary: (file_path, line_start).
    // We need file_path for tertiary sort but Finding doesn't carry it.
    // Use the cluster_key from decisions to build a lookup, or sort by
    // finding fields only (line_start as proxy).
    all_findings.sort_by(|a, b| {
        // Severity desc (Critical > High > ... > Info, so reverse).
        b.severity
            .cmp(&a.severity)
            .then_with(|| {
                // Confidence desc; unknown sorts after any known value.
                let ca = confidence_of(a);
                let cb = confidence_of(b);
                cb.partial_cmp(&ca).unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                a.line_start
                    .cmp(&b.line_start)
                    .then_with(|| a.line_end.cmp(&b.line_end))
                    .then_with(|| a.title.cmp(&b.title))
            })
    });

    IntegratorOutput {
        findings: all_findings,
        suppressed: all_suppressed,
        decisions: all_decisions,
    }
}

// ---------------------------------------------------------------------------
// Line-range clustering within a primary-key group
// ---------------------------------------------------------------------------

/// Form merge clusters within a primary-key group based on line-range overlap
/// or shared canonical_pattern.
///
/// Uses a greedy single-pass approach: each finding joins the first existing
/// cluster whose seed (its first member) is the [`same_defect`], and starts
/// its own otherwise.
///
/// A finding never joins a cluster that already holds one from its own cell
/// ([`same_cell`]), whatever the pattern, lines or titles say (#886). It can
/// still join a later cluster or start one, so no cluster ever holds two
/// findings from one model answer.
///
/// Returns a Vec of clusters, each containing references to the TaggedFindings.
fn form_line_clusters(group: &[TaggedFinding]) -> Vec<Vec<&TaggedFinding>> {
    // Order the group first so the partition is a function of the finding
    // set, not of the order the executor happened to emit axes in. The
    // primary key got coarser in #498, which made groups big enough for
    // greedy order-dependence to actually bite.
    let mut ordered: Vec<&TaggedFinding> = group.iter().collect();
    ordered.sort_by(|a, b| {
        a.finding
            .line_start
            .cmp(&b.finding.line_start)
            .then_with(|| a.finding.line_end.cmp(&b.finding.line_end))
            .then_with(|| a.finding.title.cmp(&b.finding.title))
            .then_with(|| a.finding.id.cmp(&b.finding.id))
    });

    // ponytail: O(n^2) in the group size, and #498 made groups bigger by
    // widening the primary key to (file, rule_id). n is findings-per-file
    // per review -- single digits in practice, 22 across four files in the
    // measurement run. Index by line range if a file ever produces enough
    // findings for this to show up in duration_ms.
    let mut clusters: Vec<Vec<&TaggedFinding>> = Vec::new();

    for tf in ordered {
        let mut merged_into = None;

        for (ci, cluster) in clusters.iter().enumerate() {
            // Match against the cluster seed only. Matching any member
            // would let A~B and B~C chain A and C together even when A and
            // C share nothing -- silently dropping one of two unrelated
            // defects, which is the failure this whole gate exists to stop.
            // The cell check is against every member: a finding from
            // another cell can match a seed whose cluster already took one
            // of its cell's findings.
            if should_merge_into_cluster(tf, cluster[0])
                && !cluster
                    .iter()
                    .any(|member| same_cell(&member.finding, &tf.finding))
            {
                merged_into = Some(ci);
                break;
            }
        }

        if let Some(ci) = merged_into {
            clusters[ci].push(tf);
        } else {
            clusters.push(vec![tf]);
        }
    }

    clusters
}

/// Check if a tagged finding should merge into a cluster, given that
/// cluster's seed finding.
///
/// The primary key is coarse (file + rule_id-or-category), so this is where
/// the discrimination happens: overlapping lines are necessary but not
/// sufficient. Findings that share a `rule_id` are the same rule by
/// definition; LLM findings additionally have to describe the same topic.
fn should_merge_into_cluster(tf: &TaggedFinding, seed: &TaggedFinding) -> bool {
    same_defect(&tf.finding, &seed.finding)
}

/// Whether two findings came out of the same cell: one skill run on one file
/// by one model, a single model answer.
///
/// A model does not report one defect twice in one answer, so two findings
/// from one cell are two defects and are never merged (#886). Merging them
/// kept one description, the union of the ranges and the higher severity:
/// in the eval, "End the workflow span when the early ownership claim
/// fails" was shown at `high` in place of "Release the lease if snapshot
/// preparation fails". The cost: a model that does repeat itself in one
/// answer is now shown twice.
///
/// The cell is identified by `skill_run_id`, the ULID `execute_cell` mints
/// per call and `tag_findings` stamps on every finding of that call. Skill
/// name and model are not enough: they do not say which call. Each model
/// is its own call with its own id (a fallback model too), so one skill's
/// findings from two models still merge. A finding with no id (anything
/// not produced by a cell) is in no cell.
fn same_cell(a: &Finding, b: &Finding) -> bool {
    matches!(
        (a.skill_run_id.as_deref(), b.skill_run_id.as_deref()),
        (Some(ra), Some(rb)) if !ra.is_empty() && ra == rb
    )
}

/// Whether two findings in one file describe the same defect: the test the
/// integrator clusters by, for findings that are not from the [`same_cell`].
///
/// An identical `canonical_pattern` is enough on its own, whatever the
/// lines: the integrator then widens the merged finding to the bounding
/// range, so no instance's location is lost. Otherwise
/// [`same_defect_on_same_lines`].
fn same_defect(a: &Finding, b: &Finding) -> bool {
    same_canonical_pattern(a, b) || same_defect_on_same_lines(a, b)
}

fn same_canonical_pattern(a: &Finding, b: &Finding) -> bool {
    matches!(
        (a.canonical_pattern.as_deref(), b.canonical_pattern.as_deref()),
        (Some(ap), Some(bp)) if !ap.is_empty() && ap == bp
    )
}

/// [`same_defect`] with the lines required: the ranges overlap
/// ([`ranges_overlap_enough`]) and the two share a canonical pattern, or
/// carry the same rule id (inside the integrator the primary key guarantees
/// that for any rule finding), or their titles share a topic
/// ([`findings_share_topic`]).
///
/// The test [`fold_axes_into_rule_findings`] uses. A fold keeps the rule
/// finding's anchor and never widens it, so a pattern match alone would
/// fold an axis finding on one instance of a pattern into the rule finding
/// on another, and the axis's location would be gone.
fn same_defect_on_same_lines(a: &Finding, b: &Finding) -> bool {
    let a_range = (a.line_start, a.line_end);
    let b_range = (b.line_start, b.line_end);
    if !ranges_overlap_enough(a_range, b_range) {
        return false;
    }

    let same_rule = a
        .rule_id
        .as_deref()
        .is_some_and(|r| !r.is_empty() && b.rule_id.as_deref() == Some(r));
    same_canonical_pattern(a, b)
        || same_rule
        || findings_share_topic(&a.title, a_range, &b.title, b_range)
}

// ---------------------------------------------------------------------------
// Axis findings against the file's rule and AST findings (#829)
// ---------------------------------------------------------------------------

/// Append one file's integrated axis findings, or its `--deep` agent's
/// (#974; "axis" below means either), to its rule and local-AST
/// findings, folding each axis finding that describes the same defect as a
/// rule finding into that rule finding. Returns how many were folded.
///
/// Before #829 the axes route appended with `extend`, so a rule and an axis
/// flagging one defect on one line both reached the output and the PR.
///
/// The match is [`same_defect_on_same_lines`], the integrator's own
/// clustering test with the lines always required, with the rule finding as
/// the seed, and the axis finding's range must lie within the rule
/// finding's ([`axis_within`]); an axis finding joins the first rule
/// finding it matches, in `findings` order. On a match the rule finding is
/// kept, being deterministic and precisely anchored: its id, title, rule id,
/// source, category and line range stay. From the axis it takes what the
/// integrator takes when merging -- the higher severity, the noisy-or of the
/// two confidences, the union of the evidence -- plus an evidence entry and
/// a description trailer naming the axis, the trailer carrying the axis's
/// description, and the axis's suggested fix when the rule has none.
///
/// The folded axis finding is kept whole in the rule finding's `folded`,
/// so its producer stays structured for the review record.
///
/// Called at the end of `settle_file_findings`, after each finding has been
/// hidden outside the diff and suppressed on its own terms: a suppression
/// naming only the rule or only the axis must not reach the other. A rule
/// finding stamped outside the diff (`in_diff == Some(false)`, still shown
/// under `--show-out-of-diff`) is never a target, consistent with hiding,
/// which rescues a model finding in a changed function but never a rule
/// finding. Both inputs were calibrated on their own paths.
pub fn fold_axes_into_rule_findings(
    findings: &mut Vec<Finding>,
    axis_findings: Vec<Finding>,
) -> usize {
    let rule_count = findings.len();
    let mut folded = 0;
    for axis in axis_findings {
        let target = findings[..rule_count].iter().position(|f| {
            !matches!(f.source, crate::finding::Source::Llm(_))
                && f.in_diff != Some(false)
                && axis_within(&axis, f)
                && same_defect_on_same_lines(f, &axis)
        });
        match target {
            Some(i) => {
                absorb_axis_finding(&mut findings[i], axis);
                folded += 1;
            }
            None => findings.push(axis),
        }
    }
    if folded > 0 {
        tracing::info!(
            target: "quorum::skill_integrator",
            folded,
            "axis findings folded into rule findings"
        );
    }
    folded
}

/// Whether `axis`'s line range lies within `rule`'s (equal counts; no
/// slack beyond it). The fold keeps the rule's anchor, so an axis range
/// reaching past it -- such as the integrator's bounding range over two
/// same-pattern instances -- would lose the lines outside.
fn axis_within(axis: &Finding, rule: &Finding) -> bool {
    let (a_lo, a_hi) = (
        axis.line_start.min(axis.line_end),
        axis.line_start.max(axis.line_end),
    );
    let (r_lo, r_hi) = (
        rule.line_start.min(rule.line_end),
        rule.line_start.max(rule.line_end),
    );
    r_lo <= a_lo && a_hi <= r_hi
}

/// Fold `axis` into `rule`; see [`fold_axes_into_rule_findings`].
fn absorb_axis_finding(rule: &mut Finding, axis: Finding) {
    // A model finding with no axis is the `--deep` agent's (#974).
    let axis_name = axis.originating_skill.as_deref().filter(|s| !s.is_empty());
    let verified = !axis.is_unverified();
    let agent = if verified {
        "--deep agent"
    } else {
        "--deep agent, unconfirmed"
    };
    let producer = axis_name.map_or_else(|| agent.to_owned(), |s| format!("{s} axis"));
    let axis_name = axis_name.unwrap_or(agent).to_owned();

    // What the agent could not verify adds its text, labelled, and nothing
    // that reads as the rule's own: no weight, evidence or fix (#974).
    if verified {
        if axis.severity > rule.severity {
            rule.severity = axis.severity.clone();
        }
        let known: Vec<(f64, f64)> = [confidence_of(rule), confidence_of(&axis)]
            .into_iter()
            .flatten()
            .map(|c| (c, 1.0))
            .collect();
        if !known.is_empty() {
            rule.confidence = Some(noisy_or(&known) as f32);
        }
        for ev in &axis.evidence {
            if !rule.evidence.contains(ev) {
                rule.evidence.push(ev.clone());
            }
        }
        if rule.suggested_fix.is_none() {
            rule.suggested_fix.clone_from(&axis.suggested_fix);
        }
    }

    let agreement = sanitize_output(&format!("Also flagged by the {producer}"));
    if !rule.evidence.contains(&agreement) {
        rule.evidence.push(agreement);
    }

    // The integrator's trailer, with the axis's own account when the rule's
    // description does not already say it.
    let axis_text = axis.description.trim();
    let trailer = if axis_text.is_empty() || rule.description.contains(axis_text) {
        format!("\n\nAlso flagged by: {axis_name}")
    } else {
        format!(
            "\n\nAlso flagged by: {axis_name} ({}): {axis_text}",
            axis.title.trim()
        )
    };
    rule.description.push_str(&sanitize_output(&trailer));

    // The axis finding itself, whole: its producer stays structured.
    rule.folded.push(axis);
}

// ---------------------------------------------------------------------------
// Process a single cluster
// ---------------------------------------------------------------------------

/// Process a cluster: merge or pass-through, then check suppression.
///
/// Returns `(output_finding, decision_record)`.
fn process_cluster(
    cluster: &[&TaggedFinding],
    primary_key: &PrimaryKey,
    config: &IntegratorConfig,
) -> (Finding, IntegratorDecisionRecord) {
    let is_single = cluster.len() == 1;

    // Compute merged fields.
    let max_severity = cluster
        .iter()
        .map(|tf| &tf.finding.severity)
        .max()
        .cloned()
        .unwrap_or(Severity::Info);

    // Collapse ensemble duplicates before noisy-or.
    let noisy_or_pairs = collapse_ensemble_duplicates(cluster);
    // No known input, no output number: the log records null, not 0.5.
    let merged_confidence = (!noisy_or_pairs.is_empty()).then(|| noisy_or(&noisy_or_pairs));

    // Pick the highest-confidence finding for the body (description); an
    // unknown confidence sorts below any known one, ties keep the first.
    let best = cluster
        .iter()
        .rev()
        .max_by(|a, b| {
            let ca = confidence_of(&a.finding);
            let cb = confidence_of(&b.finding);
            ca.partial_cmp(&cb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap(); // cluster is non-empty

    // Compute originating_skills union, ordered by max confidence desc.
    // Unknown stays `None`, which sorts below a known 0.0, so a skill that
    // said nothing never outranks one that said "zero".
    let mut skill_max: BTreeMap<String, Option<f64>> = BTreeMap::new();
    for tf in cluster {
        if let Some(ref skill) = tf.finding.originating_skill
            && !skill.is_empty()
        {
            let conf = confidence_of(&tf.finding);
            let entry = skill_max.entry(skill.clone()).or_insert(None);
            if conf > *entry {
                *entry = conf;
            }
        }
    }
    let mut skill_confs: Vec<(String, Option<f64>)> = skill_max.into_iter().collect();
    skill_confs.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let originating_skills: Vec<String> = skill_confs.iter().map(|(s, _)| s.clone()).collect();

    // Build the merged description.
    let mut description = best.finding.description.clone();
    if originating_skills.len() > 1 {
        let trailer = format!(
            "\n\nAlso flagged by: {}",
            originating_skills[1..].join(", ")
        );
        let sanitized_trailer = sanitize_output(&trailer);
        description.push_str(&sanitized_trailer);
    }

    // Compute the bounding line range across the cluster.
    let line_start = cluster
        .iter()
        .map(|tf| tf.finding.line_start)
        .min()
        .unwrap_or(1);
    let line_end = cluster
        .iter()
        .map(|tf| tf.finding.line_end)
        .max()
        .unwrap_or(1);

    // Build the output finding.
    let output_id = new_finding_ulid();
    let mut output = best.finding.clone();
    output.id = output_id.clone();
    output.severity = max_severity.clone();
    output.confidence = merged_confidence.map(|c| c as f32);
    output.description = description;
    output.line_start = line_start;
    output.line_end = line_end;

    // Set originating_skill to the first (highest-confidence) skill.
    if let Some(first_skill) = originating_skills.first() {
        output.originating_skill = Some(first_skill.clone());
    }

    // Merge evidence from all findings.
    let mut all_evidence: Vec<String> = Vec::new();
    for tf in cluster {
        for ev in &tf.finding.evidence {
            if !all_evidence.contains(ev) {
                all_evidence.push(ev.clone());
            }
        }
    }
    output.evidence = all_evidence;

    // Check suppression. Only a computed confidence can put a cluster
    // below the floor: a model-reported value ranks and is logged, but the
    // model's own hedge must not delete its finding, since nothing on the
    // CLI shows an integrator-suppressed finding and no verdict could ever
    // be recorded against it.
    let computed_pairs = collapse_computed_only(cluster);
    let computed_confidence = (!computed_pairs.is_empty()).then(|| noisy_or(&computed_pairs));
    let below_floor = computed_confidence.filter(|c| *c < config.confidence_floor);
    let suppressed = below_floor.is_some();

    // Determine decision type.
    let decision_type = if suppressed {
        IntegratorDecision::Suppressed
    } else if is_single {
        IntegratorDecision::PassThrough
    } else {
        IntegratorDecision::Merged
    };

    // Build calibrator_weights map (skill -> 1.0 for now; calibrator
    // integration will refine these in a follow-up).
    let calibrator_weights: HashMap<String, f64> = originating_skills
        .iter()
        .map(|s| (s.clone(), 1.0))
        .collect();

    // Build the decision record.
    let severity_label_str = severity_label(&max_severity);
    let reason = match decision_type {
        IntegratorDecision::Merged => {
            format!(
                "{} findings merged from skills: {}",
                cluster.len(),
                originating_skills.join(", ")
            )
        }
        IntegratorDecision::Suppressed => {
            let c = below_floor.expect("suppressed only when a value is below the floor");
            format!(
                "confidence {c:.3} below floor {:.3}",
                config.confidence_floor
            )
        }
        IntegratorDecision::PassThrough => "single finding, no merge needed".to_owned(),
    };

    let decision = IntegratorDecisionRecord {
        run_id: config.run_id.clone(),
        ts: Utc::now(),
        decision: decision_type,
        cluster_key: ClusterKey {
            file_path: primary_key.file_path.clone(),
            line_range: (line_start, line_end),
            finding_kind: finding_kind(&output),
        },
        input_finding_ids: cluster.iter().map(|tf| tf.finding.id.clone()).collect(),
        input_titles: cluster
            .iter()
            .map(|tf| sanitize_output(&tf.finding.title))
            .collect(),
        input_confidences: cluster
            .iter()
            .map(|tf| confidence_of(&tf.finding))
            .collect(),
        input_severities: cluster
            .iter()
            .map(|tf| severity_label(&tf.finding.severity))
            .collect(),
        calibrator_weights,
        confidence_floor: config.confidence_floor,
        output_finding_id: if suppressed { None } else { Some(output_id) },
        output_confidence: merged_confidence,
        severity_pre_clamp: severity_label_str.clone(),
        severity_post_clamp: severity_label_str,
        reason,
        originating_skills,
    };

    (output, decision)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::category::Category;
    use crate::finding::{FindingBuilder, Severity, Source};

    // -- Helpers --------------------------------------------------------------

    fn tagged(file_path: &str, finding: Finding) -> TaggedFinding {
        TaggedFinding {
            file_path: file_path.to_owned(),
            finding,
        }
    }

    /// Canonical cluster partition: each cluster as its sorted input finding
    /// ids, the clusters themselves sorted. Output ULIDs and timestamps are
    /// regenerated per run, so the input ids are the only stable identity.
    fn partition_of(out: &IntegratorOutput) -> Vec<Vec<String>> {
        let mut parts: Vec<Vec<String>> = out
            .decisions
            .iter()
            .map(|d| {
                let mut ids = d.input_finding_ids.clone();
                ids.sort();
                ids
            })
            .collect();
        parts.sort();
        parts
    }

    fn default_config() -> IntegratorConfig {
        IntegratorConfig {
            run_id: "test-run-001".to_owned(),
            confidence_floor: DEFAULT_CONFIDENCE_FLOOR,
            audit_writer: None,
        }
    }

    // =========================================================================
    // Slug normalization (~4)
    // =========================================================================

    #[test]
    fn slug_simple_title() {
        assert_eq!(
            normalize_title_slug("SQL Injection Risk"),
            "sql-injection-risk"
        );
    }

    #[test]
    fn slug_strips_non_ascii() {
        assert_eq!(
            normalize_title_slug("buffer overflow\u{00AE}"),
            "buffer-overflow"
        );
    }

    #[test]
    fn slug_collapses_dashes() {
        assert_eq!(normalize_title_slug("use---after---free"), "use-after-free");
    }

    #[test]
    fn slug_empty_input() {
        assert_eq!(normalize_title_slug(""), "");
    }

    #[test]
    fn slug_strips_vendor_terms() {
        assert_eq!(
            normalize_title_slug("Potential SQL Injection Vulnerability"),
            "sql-injection"
        );
    }

    // =========================================================================
    // Finding kind (~3)
    // =========================================================================

    #[test]
    fn kind_uses_rule_id_when_present() {
        let f = FindingBuilder::new()
            .rule_id("ast-grep:python/bare-except-pass")
            .title("Bare except")
            .build();
        assert_eq!(finding_kind(&f), "ast-grep:python/bare-except-pass");
    }

    #[test]
    fn kind_uses_category_for_llm_findings() {
        let f = FindingBuilder::new()
            .title("Unvalidated User Input")
            .category(Category::Validation)
            .build();
        assert_eq!(finding_kind(&f), "validation");
    }

    #[test]
    fn kind_is_title_independent() {
        // #498: differently-worded titles in the same category must share a
        // primary key, or the merge path is never reached.
        let a = FindingBuilder::new()
            .title("SQL injection via string concatenation")
            .category(Category::Security)
            .build();
        let b = FindingBuilder::new()
            .title("Unsanitized input reaches SQL query")
            .category(Category::Security)
            .build();
        assert_eq!(finding_kind(&a), finding_kind(&b));
    }

    #[test]
    fn kind_empty_title_still_keyed_by_category() {
        let f = FindingBuilder::new()
            .title("")
            .category(Category::Performance)
            .build();
        assert_eq!(finding_kind(&f), "performance");
    }

    // =========================================================================
    // Title topic overlap (~4)
    // =========================================================================

    #[test]
    fn topic_shared_for_one_token_title() {
        assert!(titles_share_topic("Deadlock", "Deadlock on shutdown path"));
    }

    #[test]
    fn topic_shared_when_shorter_title_has_exactly_two_tokens() {
        // Pins the `shorter <= 2` boundary: 2-token title, 1 shared token.
        assert!(titles_share_topic(
            "Race condition",
            "Race in the scheduler"
        ));
    }

    #[test]
    fn topic_not_shared_when_shorter_title_has_three_tokens_and_one_match() {
        // The other side of the same boundary: 3 tokens needs 2 shared.
        assert!(!titles_share_topic(
            "Unbounded retry loop",
            "Loop variable captured by the closure"
        ));
    }

    #[test]
    fn identical_titles_always_share_topic() {
        // A title made only of vendor terms slugs to the empty string and
        // has no topic tokens; it must still match itself.
        for t in [
            "Potential Vulnerability",
            "Detected Issue",
            "a b",
            "SQL injection",
        ] {
            assert!(titles_share_topic(t, t), "title must match itself: {t}");
        }
        assert!(titles_share_topic(
            "Potential Vulnerability",
            "potential vulnerability"
        ));
    }

    #[test]
    fn topic_not_shared_on_single_incidental_token() {
        // One shared word between two long titles is not enough.
        assert!(!titles_share_topic(
            "Unbounded loop in the request parser",
            "Missing null check before parser dispatch"
        ));
    }

    #[test]
    fn topic_empty_titles_never_share() {
        assert!(!titles_share_topic("", ""));
        assert!(!titles_share_topic("", "SQL injection"));
    }

    // =========================================================================
    // Range overlap (~5)
    // =========================================================================

    #[test]
    fn ranges_identical_overlaps() {
        assert!(ranges_overlap_enough((10, 20), (10, 20)));
    }

    #[test]
    fn ranges_50_percent_overlaps() {
        // Range a: 10-19 (len 10), range b: 15-24 (len 10).
        // Overlap: 15-19 = 5 lines. 5/10 = 50%.
        assert!(ranges_overlap_enough((10, 19), (15, 24)));
    }

    #[test]
    fn ranges_under_50_percent_no_overlap() {
        // Range a: 10-19 (len 10), range b: 16-25 (len 10).
        // Overlap: 16-19 = 4 lines. 4/10 = 40% < 50%.
        assert!(!ranges_overlap_enough((10, 19), (16, 25)));
    }

    #[test]
    fn ranges_no_overlap_at_all() {
        assert!(!ranges_overlap_enough((1, 10), (20, 30)));
    }

    #[test]
    fn ranges_contained_within() {
        // Inner range (12, 15) len 4 is fully inside (10, 20) len 11.
        // Overlap = 4. Shorter = 4. 4/4 = 100%.
        assert!(ranges_overlap_enough((10, 20), (12, 15)));
    }

    #[test]
    fn ranges_single_line_same() {
        assert!(ranges_overlap_enough((5, 5), (5, 5)));
    }

    #[test]
    fn ranges_single_line_different() {
        assert!(!ranges_overlap_enough((5, 5), (6, 6)));
    }

    // =========================================================================
    // Noisy-or (~2)
    // =========================================================================

    #[test]
    fn noisy_or_single_source() {
        let result = noisy_or(&[(0.8, 1.0)]);
        assert!((result - 0.8).abs() < 1e-10);
    }

    #[test]
    fn noisy_or_multiple_sources() {
        // 1 - (1 - 0.8*1.0) * (1 - 0.6*1.0) = 1 - 0.2 * 0.4 = 1 - 0.08 = 0.92
        let result = noisy_or(&[(0.8, 1.0), (0.6, 1.0)]);
        assert!((result - 0.92).abs() < 1e-10);
    }

    #[test]
    fn noisy_or_empty() {
        assert!((noisy_or(&[]) - 0.0).abs() < 1e-10);
    }

    #[test]
    fn noisy_or_clamped_inputs() {
        // Inputs > 1.0 should be clamped.
        let result = noisy_or(&[(1.5, 1.0)]);
        assert!((result - 1.0).abs() < 1e-10);
    }

    // =========================================================================
    // Integration tests (~10)
    // =========================================================================

    #[test]
    fn single_finding_passes_through() {
        let f = FindingBuilder::new()
            .id("F001")
            .title("Test finding")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .build();

        let config = default_config();
        let output = integrate(vec![tagged("src/main.rs", f)], &config);

        assert_eq!(output.findings.len(), 1);
        assert!(output.suppressed.is_empty());
        assert_eq!(output.decisions.len(), 1);
        assert_eq!(
            output.decisions[0].decision,
            IntegratorDecision::PassThrough
        );
    }

    #[test]
    fn two_findings_same_key_merged() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(12, 18)
            .originating_skill("correctness")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1, "should merge into one finding");
        let merged = &output.findings[0];
        assert_eq!(merged.severity, Severity::High, "severity = max");
        // Noisy-or of 0.8 and 0.6: 1 - (1-0.8)*(1-0.6) = 0.92
        let conf = confidence_of(merged).unwrap();
        assert!(
            (conf - 0.92).abs() < 0.01,
            "confidence should be noisy-or; got {conf}"
        );
        // Both skills in originating_skills.
        assert_eq!(output.decisions.len(), 1);
        let decision = &output.decisions[0];
        assert_eq!(decision.decision, IntegratorDecision::Merged);
        assert!(decision.originating_skills.contains(&"security".to_owned()));
        assert!(
            decision
                .originating_skills
                .contains(&"correctness".to_owned())
        );
    }

    #[test]
    fn two_axes_same_defect_overlapping_lines_merge() {
        // Regression for #498. Two LLM skill findings from different axes
        // describing the same SQL-injection defect in different words. No
        // rule_id, no canonical_pattern -- exactly what the skill executor
        // produces. They must land in one cluster and merge.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL injection via string concatenation in build_query")
            .category(Category::Security)
            .confidence(0.7)
            .severity(Severity::High)
            .lines(40, 52)
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("Unsanitized input reaches SQL query")
            .category(Category::Security)
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(44, 50)
            .originating_skill("correctness")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/db.rs", f1), tagged("src/db.rs", f2)],
            &config,
        );

        assert_eq!(
            output.findings.len(),
            1,
            "two axes on the same defect should merge into one finding"
        );
        assert_eq!(output.decisions.len(), 1);
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Merged);
        assert_eq!(output.decisions[0].input_finding_ids.len(), 2);

        // The merge must actually do the merging, not just collapse a row.
        let merged = &output.findings[0];
        assert_eq!(merged.severity, Severity::High, "severity = max");
        let conf = confidence_of(merged).unwrap();
        assert!(
            (conf - 0.88).abs() < 0.01,
            "noisy-or of 0.7 and 0.6 should be 0.88; got {conf}"
        );
        assert_eq!(
            (merged.line_start, merged.line_end),
            (40, 52),
            "bounding range across the cluster"
        );
        assert!(
            merged.description.contains("Also flagged by: correctness"),
            "merged body should credit the other axis: {}",
            merged.description
        );
        let skills = &output.decisions[0].originating_skills;
        assert!(skills.contains(&"security".to_owned()));
        assert!(skills.contains(&"correctness".to_owned()));
    }

    #[test]
    fn same_rule_id_merges_regardless_of_title() {
        // AST/linter findings: the rule_id IS the identity, so an unrelated
        // title must not block the merge.
        let f1 = FindingBuilder::new()
            .id("F001")
            .rule_id("ast-grep:rust/ignored-io-result")
            .title("Ignored io::Result from write")
            .confidence(0.7)
            .severity(Severity::Medium)
            .lines(10, 14)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .rule_id("ast-grep:rust/ignored-io-result")
            .title("Discarded return value")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(11, 13)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/io.rs", f1), tagged("src/io.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1, "same rule_id should merge");
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Merged);
    }

    #[test]
    fn chained_topic_overlap_does_not_transitively_merge_unrelated_defects() {
        // A~B and B~C, but A and C share nothing. Greedy clustering that
        // matched any cluster member would collapse all three and silently
        // drop one real defect.
        let a = FindingBuilder::new()
            .id("F001")
            .title("SQL injection in query builder")
            .category(Category::Security)
            .confidence(0.7)
            .severity(Severity::High)
            .lines(40, 52)
            .build();
        let b = FindingBuilder::new()
            .id("F002")
            .title("SQL injection allows credential theft")
            .category(Category::Security)
            .confidence(0.7)
            .severity(Severity::High)
            .lines(40, 52)
            .build();
        let c = FindingBuilder::new()
            .id("F003")
            .title("Credential theft via logged access token")
            .category(Category::Security)
            .confidence(0.7)
            .severity(Severity::High)
            .lines(40, 52)
            .build();

        let config = default_config();
        let output = integrate(
            vec![
                tagged("src/db.rs", a),
                tagged("src/db.rs", b),
                tagged("src/db.rs", c),
            ],
            &config,
        );

        // Cardinality alone would not catch a regression here: {A,B},{C}
        // and {A},{B,C} are both "2 findings", and only one of them is what
        // this code does. The seed is the sort-first member, so C seeds and
        // B joins it; A shares nothing with the seed and stands alone. What
        // matters either way is that all three do NOT collapse into one.
        assert_eq!(
            partition_of(&output),
            vec![
                vec!["F001".to_owned()],
                vec!["F002".to_owned(), "F003".to_owned()]
            ],
            "no transitive chaining: A and C must not end up together"
        );
        assert!(
            partition_of(&output)
                .iter()
                .all(|cluster| !(cluster.contains(&"F001".to_owned())
                    && cluster.contains(&"F003".to_owned()))),
            "A and C share no topic tokens and must never share a cluster"
        );
    }

    #[test]
    fn cluster_partition_is_order_independent() {
        // Same set, different input order, same number of output findings.
        let make = |order: [usize; 3]| {
            let build = |i: usize| match i {
                0 => FindingBuilder::new()
                    .id("F001")
                    .title("SQL injection in query builder")
                    .category(Category::Security)
                    .confidence(0.7)
                    .lines(40, 52)
                    .build(),
                1 => FindingBuilder::new()
                    .id("F002")
                    .title("SQL injection allows credential theft")
                    .category(Category::Security)
                    .confidence(0.7)
                    .lines(40, 52)
                    .build(),
                _ => FindingBuilder::new()
                    .id("F003")
                    .title("Credential theft via logged access token")
                    .category(Category::Security)
                    .confidence(0.7)
                    .lines(40, 52)
                    .build(),
            };
            order
                .iter()
                .map(|&i| tagged("src/db.rs", build(i)))
                .collect::<Vec<_>>()
        };

        let config = default_config();
        let forward = partition_of(&integrate(make([0, 1, 2]), &config));
        let reversed = partition_of(&integrate(make([2, 1, 0]), &config));
        let shuffled = partition_of(&integrate(make([1, 2, 0]), &config));

        // Compare cluster MEMBERSHIP, not cardinality. Three orderings can
        // yield three different partitions that agree on the count --
        // {F1,F2},{F3} and {F1,F3},{F2} are both "2 findings".
        assert_eq!(forward, reversed, "reversed order changed the partition");
        assert_eq!(forward, shuffled, "shuffled order changed the partition");
        // The seed is the sort-first member (by line range, then title), so
        // "Credential theft via logged access token" (F003) seeds, F002
        // joins it on {credential, theft}, and F001 shares nothing with the
        // seed and stands alone. Which PAIR merges is a function of the
        // canonical sort, not of input order -- that is the property.
        assert_eq!(
            forward,
            vec![
                vec!["F001".to_owned()],
                vec!["F002".to_owned(), "F003".to_owned()]
            ],
            "and the partition itself must be the expected one"
        );
    }

    #[test]
    fn multi_axis_corpus_produces_at_least_one_merge_decision() {
        // The #498 canary. Its signature in the audit log was that every
        // single decision came back PassThrough; assert the distribution,
        // not just the finding count.
        let mk = |id: &str, title: &str, cat: Category, skill: &str, lo: u32, hi: u32| {
            tagged(
                "src/handler.rs",
                FindingBuilder::new()
                    .id(id)
                    .title(title)
                    .category(cat)
                    .confidence(0.7)
                    .severity(Severity::Medium)
                    .lines(lo, hi)
                    .originating_skill(skill)
                    .build(),
            )
        };

        let config = default_config();
        let output = integrate(
            vec![
                mk(
                    "F1",
                    "Unbounded request body read into memory",
                    Category::Reliability,
                    "security",
                    20,
                    30,
                ),
                mk(
                    "F2",
                    "Request body read without a size bound",
                    Category::Reliability,
                    "correctness",
                    22,
                    28,
                ),
                mk(
                    "F3",
                    "Missing timeout on outbound HTTP call",
                    Category::Reliability,
                    "reliability",
                    60,
                    66,
                ),
                mk(
                    "F4",
                    "Outbound HTTP call has no timeout",
                    Category::Reliability,
                    "correctness",
                    61,
                    65,
                ),
                mk(
                    "F5",
                    "Nested match could be a single let-else",
                    Category::Maintainability,
                    "simplicity",
                    90,
                    96,
                ),
                mk(
                    "F6",
                    "Hardcoded credential in the client builder",
                    Category::Security,
                    "security",
                    12,
                    14,
                ),
            ],
            &config,
        );

        // A merge COUNT of 2 is satisfied by the wrong two merges just as
        // well as by the right ones. Pin the partition.
        assert_eq!(
            partition_of(&output),
            vec![
                vec!["F1".to_owned(), "F2".to_owned()],
                vec!["F3".to_owned(), "F4".to_owned()],
                vec!["F5".to_owned()],
                vec!["F6".to_owned()],
            ],
            "the two cross-axis pairs merge; the unrelated two stay alone"
        );
        let merged: Vec<&IntegratorDecisionRecord> = output
            .decisions
            .iter()
            .filter(|d| d.decision == IntegratorDecision::Merged)
            .collect();
        assert_eq!(merged.len(), 2, "decision kind must say Merged too");
        for d in merged {
            assert_eq!(
                d.originating_skills.len(),
                2,
                "a merged row credits both axes: {:?}",
                d.originating_skills
            );
        }
        assert_eq!(output.findings.len(), 4);
    }

    #[test]
    fn containment_relaxes_the_title_bar_to_one_shared_token() {
        // Two axes, one defect, one shared noun. Under a flat two-token bar
        // this pair refuses to merge -- #498 one layer down.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("Unsanitized input reaches the SQL query")
            .category(Category::Correctness)
            .confidence(0.7)
            .lines(1, 5)
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL injection via string concatenation")
            .category(Category::Correctness)
            .confidence(0.7)
            .lines(1, 5)
            .originating_skill("correctness")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/db.rs", f1), tagged("src/db.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1);
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Merged);
    }

    #[test]
    fn containment_does_not_merge_titles_with_nothing_in_common() {
        // The relaxed bar is one *shared* token, not zero. Identical ranges
        // must still not collapse unrelated defects.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("Hardcoded credential in the client builder")
            .category(Category::Security)
            .confidence(0.7)
            .lines(1, 5)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("Unbounded retry loop on transport failure")
            .category(Category::Security)
            .confidence(0.7)
            .lines(1, 5)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/db.rs", f1), tagged("src/db.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 2);
    }

    #[test]
    fn partial_overlap_keeps_the_two_token_bar() {
        // Ranges that merely graze (50% of the shorter, no containment) get
        // no discount: one shared token is not enough.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("Unsanitized input reaches the SQL query")
            .category(Category::Correctness)
            .confidence(0.7)
            .lines(10, 19)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL injection via string concatenation")
            .category(Category::Correctness)
            .confidence(0.7)
            .lines(15, 24)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/db.rs", f1), tagged("src/db.rs", f2)],
            &config,
        );

        assert!(ranges_overlap_enough((10, 19), (15, 24)));
        assert!(!range_contains((10, 19), (15, 24)));
        assert_eq!(output.findings.len(), 2);
    }

    #[test]
    fn two_axes_with_different_categories_still_merge() {
        // Observed shape from a real 3-axis review of src/dep_manifest.rs:
        // the correctness axis reported [419,436] as Correctness and the
        // simplicity axis reported [422,440] as Maintainability. Category
        // is assigned BY the axis, so keying on it partitions by axis just
        // as the title slug did -- the merge must not depend on it.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("Manifest parse silently drops malformed entries")
            .category(Category::Correctness)
            .confidence(0.7)
            .severity(Severity::Medium)
            .lines(419, 436)
            .originating_skill("correctness")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("Malformed manifest entries are dropped without a warning")
            .category(Category::Maintainability)
            .confidence(0.6)
            .severity(Severity::Low)
            .lines(422, 440)
            .originating_skill("simplicity")
            .build();

        let config = default_config();
        let output = integrate(
            vec![
                tagged("src/dep_manifest.rs", f1),
                tagged("src/dep_manifest.rs", f2),
            ],
            &config,
        );

        assert_eq!(
            output.findings.len(),
            1,
            "cross-category axes on one defect must merge"
        );
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Merged);
        assert_eq!(
            output.findings[0].severity,
            Severity::Medium,
            "max severity"
        );
    }

    #[test]
    fn merged_decision_records_input_titles() {
        // A merge row that names only two ULIDs cannot be audited. #498
        // survived because nobody could tell a correct decision from a
        // wrong one by reading the log.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("Context7 response limits are not enforced for JSON content")
            .category(Category::Security)
            .confidence(0.6)
            .lines(803, 830)
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("JSON responses bypass the requested maximum token budget")
            .category(Category::Correctness)
            .confidence(0.6)
            .lines(815, 830)
            .originating_skill("correctness")
            .build();

        let config = default_config();
        let output = integrate(
            vec![
                tagged("src/context_enrichment.rs", f1),
                tagged("src/context_enrichment.rs", f2),
            ],
            &config,
        );

        assert_eq!(output.decisions.len(), 1);
        let d = &output.decisions[0];
        assert_eq!(d.decision, IntegratorDecision::Merged);
        assert_eq!(d.input_titles.len(), d.input_finding_ids.len());
        assert!(
            d.input_titles
                .iter()
                .any(|t| t.contains("response limits are not enforced")),
            "audit row must carry the inputs' titles: {:?}",
            d.input_titles
        );
        assert!(
            d.input_titles
                .iter()
                .any(|t| t.contains("bypass the requested maximum token budget"))
        );
    }

    #[test]
    fn two_distinct_defects_same_category_overlapping_lines_stay_separate() {
        // Guard against over-merging in the other direction (#498): two
        // genuinely different security defects on the same lines must not
        // collapse just because they share a file and a category.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("Hardcoded API key in client constructor")
            .category(Category::Security)
            .confidence(0.8)
            .severity(Severity::High)
            .lines(40, 52)
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("TLS certificate verification disabled")
            .category(Category::Security)
            .confidence(0.7)
            .severity(Severity::High)
            .lines(44, 50)
            .originating_skill("security")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/db.rs", f1), tagged("src/db.rs", f2)],
            &config,
        );

        assert_eq!(
            output.findings.len(),
            2,
            "unrelated defects must not merge on line overlap alone"
        );
        assert_eq!(output.decisions.len(), 2);
        assert!(
            output
                .decisions
                .iter()
                .all(|d| d.decision == IntegratorDecision::PassThrough),
            "both should pass through untouched"
        );
        assert!(output.suppressed.is_empty());
        let titles: Vec<&str> = output.findings.iter().map(|f| f.title.as_str()).collect();
        assert!(titles.iter().any(|t| t.contains("API key")));
        assert!(titles.iter().any(|t| t.contains("TLS")));
    }

    // =========================================================================
    // Same cell: two findings from one model answer are two defects
    // =========================================================================

    /// One cell's model call, as `skill_executor::tag_findings` stamps it.
    const CORRECTNESS_CALL: &str = "01MA3VW6D1GTXGR6EVRBAXXKMF";
    const SECURITY_CALL: &str = "01MA3VWMJ0WJTY1MWT33FCBGG4";

    /// The mastra-30384 pair from the eval audit log: one `correctness`
    /// call (`skill_run_id` 01MA3VW6...) emitted both. The log keeps only
    /// the merged range, 4647-4660; the two ranges here are an assignment
    /// consistent with it and with the run where the pair did not merge
    /// (span 4645-4647, lease 4647-4655).
    fn span_finding() -> Finding {
        FindingBuilder::new()
            .id("01MA3VWMHYFXEA9Q61CW00SVPM")
            .title("End the workflow span when the early ownership claim fails")
            .description("The span opened before the claim is never ended on this path.")
            .category(Category::Correctness)
            .severity(Severity::Medium)
            .lines(4647, 4647)
            .originating_skill("correctness")
            .skill_run_id(CORRECTNESS_CALL)
            .build()
    }

    fn lease_finding() -> Finding {
        FindingBuilder::new()
            .id("01MA3VWMHYNNJFMFT1M5A31J3V")
            .title("Release the lease if snapshot preparation fails")
            .description("A throw during snapshot preparation never releases the lease.")
            .category(Category::Correctness)
            .severity(Severity::High)
            .lines(4647, 4660)
            .originating_skill("correctness")
            .skill_run_id(CORRECTNESS_CALL)
            .build()
    }

    const WORKFLOW_TS: &str = "packages/core/src/workflows/workflow.ts";

    #[test]
    fn two_findings_from_one_cell_stay_separate_with_their_own_severity_and_body() {
        // The titles share one topic token ("fails") and one range contains
        // the other, which is all `findings_share_topic` asks for. A model
        // does not report one defect twice in one answer, so these are two.
        let output = integrate(
            vec![
                tagged(WORKFLOW_TS, span_finding()),
                tagged(WORKFLOW_TS, lease_finding()),
            ],
            &default_config(),
        );

        let mut got: Vec<(&str, &Severity, (u32, u32), &str)> = output
            .findings
            .iter()
            .map(|f| {
                (
                    f.title.as_str(),
                    &f.severity,
                    (f.line_start, f.line_end),
                    f.description.as_str(),
                )
            })
            .collect();
        got.sort_by_key(|g| g.0);
        assert_eq!(
            got,
            vec![
                (
                    "End the workflow span when the early ownership claim fails",
                    &Severity::Medium,
                    (4647, 4647),
                    "The span opened before the claim is never ended on this path.",
                ),
                (
                    "Release the lease if snapshot preparation fails",
                    &Severity::High,
                    (4647, 4660),
                    "A throw during snapshot preparation never releases the lease.",
                ),
            ]
        );
        assert!(output.suppressed.is_empty());
    }

    #[test]
    fn one_cell_split_keeps_the_decision_log_one_record_per_finding() {
        let output = integrate(
            vec![
                tagged(WORKFLOW_TS, span_finding()),
                tagged(WORKFLOW_TS, lease_finding()),
            ],
            &default_config(),
        );

        // Each record: decision, its one input, that input's own title,
        // severity and range, and the output finding it points at.
        let mut got: Vec<_> = output
            .decisions
            .iter()
            .map(|d| {
                (
                    d.input_titles.clone(),
                    d.decision.clone(),
                    d.input_finding_ids.clone(),
                    d.input_severities.clone(),
                    d.severity_post_clamp.clone(),
                    d.cluster_key.line_range,
                    d.originating_skills.clone(),
                )
            })
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let s = |v: &str| v.to_owned();
        assert_eq!(
            got,
            vec![
                (
                    vec![s(
                        "End the workflow span when the early ownership claim fails"
                    )],
                    IntegratorDecision::PassThrough,
                    vec![s("01MA3VWMHYFXEA9Q61CW00SVPM")],
                    vec![s("medium")],
                    s("medium"),
                    (4647, 4647),
                    vec![s("correctness")],
                ),
                (
                    vec![s("Release the lease if snapshot preparation fails")],
                    IntegratorDecision::PassThrough,
                    vec![s("01MA3VWMHYNNJFMFT1M5A31J3V")],
                    vec![s("high")],
                    s("high"),
                    (4647, 4660),
                    vec![s("correctness")],
                ),
            ]
        );

        // Every record names the finding that was actually emitted for it.
        for d in &output.decisions {
            let out = output
                .findings
                .iter()
                .find(|f| Some(&f.id) == d.output_finding_id.as_ref())
                .expect("record points at an emitted finding");
            assert_eq!(vec![out.title.clone()], d.input_titles);
        }
    }

    #[test]
    fn two_cells_on_one_defect_still_merge() {
        // mastra-30401, `correctness` + `security` on runner.ts, merged in
        // the eval at 2733-2742. The titles share one token ("output"), so
        // this is the containment bar the same-cell rule must leave alone.
        // The log does not say which axis wrote which title.
        let a = FindingBuilder::new()
            .id("A")
            .title("Later processors receive stale model output")
            .severity(Severity::Medium)
            .lines(2733, 2742)
            .originating_skill("correctness")
            .skill_run_id(CORRECTNESS_CALL)
            .build();
        let b = FindingBuilder::new()
            .id("B")
            .title("Pass the current mapped output to each processor")
            .severity(Severity::Medium)
            .lines(2735, 2740)
            .originating_skill("security")
            .skill_run_id(SECURITY_CALL)
            .build();

        let output = integrate(
            vec![tagged("runner.ts", a), tagged("runner.ts", b)],
            &default_config(),
        );

        assert_eq!(output.findings.len(), 1);
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Merged);
        assert_eq!(
            output.decisions[0].originating_skills,
            vec!["correctness".to_owned(), "security".to_owned()]
        );
        assert!(
            output.findings[0]
                .description
                .contains("Also flagged by: security")
        );
    }

    #[test]
    fn a_cluster_never_takes_a_second_finding_from_a_cell_it_already_holds() {
        // The seed is from `security`; both `correctness` findings match
        // it (contained range, "lease" in common). The first joins. The
        // second matches the seed too, but the cluster already holds its
        // cell's other finding, so it stays its own finding.
        let seed = FindingBuilder::new()
            .id("SEC")
            .title("Lease stays held after a failed preparation")
            .severity(Severity::Medium)
            .lines(4640, 4670)
            .originating_skill("security")
            .skill_run_id(SECURITY_CALL)
            .build();
        let mut renew = lease_finding();
        renew.id = "RENEW".to_owned();
        renew.title = "Renew the lease before the long snapshot write".to_owned();
        renew.severity = Severity::Low;
        renew.line_start = 4662;
        renew.line_end = 4668;

        let output = integrate(
            vec![
                tagged(WORKFLOW_TS, seed),
                tagged(WORKFLOW_TS, lease_finding()),
                tagged(WORKFLOW_TS, renew),
            ],
            &default_config(),
        );

        assert_eq!(
            partition_of(&output),
            vec![
                vec!["01MA3VWMHYNNJFMFT1M5A31J3V".to_owned(), "SEC".to_owned()],
                vec!["RENEW".to_owned()],
            ]
        );
        let renew_out = output
            .findings
            .iter()
            .find(|f| f.title.starts_with("Renew"))
            .unwrap();
        assert_eq!(renew_out.severity, Severity::Low);
        assert_eq!((renew_out.line_start, renew_out.line_end), (4662, 4668));
    }

    #[test]
    fn one_cell_never_merges_even_on_a_shared_canonical_pattern_or_title() {
        // The strongest merge signals there are: identical title, identical
        // range, identical canonical pattern. Same call, so still two.
        let mut a = lease_finding();
        a.canonical_pattern = Some("lease-not-released".to_owned());
        let mut b = a.clone();
        b.id = "SECOND".to_owned();

        let output = integrate(
            vec![tagged(WORKFLOW_TS, a), tagged(WORKFLOW_TS, b)],
            &default_config(),
        );
        assert_eq!(output.findings.len(), 2);
    }

    #[test]
    fn findings_without_a_call_id_are_in_no_cell() {
        // Not produced by a cell (or an empty id): the cell rule does not
        // apply, and the same pair merges as before.
        for id in [None, Some(String::new())] {
            let mut a = span_finding();
            let mut b = lease_finding();
            a.skill_run_id = id.clone();
            b.skill_run_id = id.clone();
            let output = integrate(
                vec![tagged(WORKFLOW_TS, a), tagged(WORKFLOW_TS, b)],
                &default_config(),
            );
            assert_eq!(output.findings.len(), 1, "skill_run_id {id:?}");
        }
    }

    #[test]
    fn two_findings_different_files_not_merged() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::High)
            .lines(10, 20)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/lib.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 2, "different files should not merge");
    }

    #[test]
    fn two_findings_same_file_unrelated_titles_not_merged() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("Buffer Overflow")
            .confidence(0.7)
            .severity(Severity::High)
            .lines(10, 20)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(
            output.findings.len(),
            2,
            "unrelated titles should not merge"
        );
    }

    #[test]
    fn two_findings_same_kind_non_overlapping_ranges_not_merged() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.7)
            .severity(Severity::High)
            .lines(100, 110)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(
            output.findings.len(),
            2,
            "non-overlapping ranges should not merge"
        );
    }

    #[test]
    fn finding_below_floor_suppressed() {
        let f = FindingBuilder::new()
            .id("F001")
            .title("Minor style")
            .confidence(0.1)
            .severity(Severity::Info)
            .lines(1, 1)
            .build();

        let config = IntegratorConfig {
            confidence_floor: 0.30,
            ..default_config()
        };
        let output = integrate(vec![tagged("src/main.rs", f)], &config);

        assert!(output.findings.is_empty(), "should be suppressed");
        assert_eq!(output.suppressed.len(), 1);
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Suppressed);
    }

    #[test]
    fn ensemble_same_skill_collapsed_before_merge() {
        // 3 findings from "security" on different models should count as 1
        // source in noisy-or (max confidence among them). Each model is its
        // own call, so they are three cells and still merge (#886).
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .originating_skill("security")
            .skill_run_id("call-gpt")
            .source(Source::Llm("gpt-5.4".into()))
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.7)
            .severity(Severity::High)
            .lines(10, 20)
            .originating_skill("security")
            .skill_run_id("call-gemini")
            .source(Source::Llm("gemini-2.5-pro".into()))
            .build();
        let f3 = FindingBuilder::new()
            .id("F003")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(10, 20)
            .originating_skill("security")
            .skill_run_id("call-claude")
            .source(Source::Llm("claude-4".into()))
            .build();

        let config = default_config();
        let output = integrate(
            vec![
                tagged("src/main.rs", f1),
                tagged("src/main.rs", f2),
                tagged("src/main.rs", f3),
            ],
            &config,
        );

        assert_eq!(output.findings.len(), 1);
        let merged = &output.findings[0];
        // All 3 are from "security" skill: collapsed to 1 source with
        // max confidence 0.8. Noisy-or of single (0.8, 1.0) = 0.8.
        let conf = confidence_of(merged).unwrap();
        assert!(
            (conf - 0.8).abs() < 0.01,
            "ensemble from same skill should collapse to max; got {conf}"
        );
    }

    #[test]
    fn output_sorted_severity_desc_confidence_desc() {
        let f_info = FindingBuilder::new()
            .id("F001")
            .title("Low prio A")
            .confidence(0.9)
            .severity(Severity::Info)
            .lines(1, 1)
            .build();
        let f_high = FindingBuilder::new()
            .id("F002")
            .title("High prio B")
            .confidence(0.5)
            .severity(Severity::High)
            .lines(10, 10)
            .build();
        let f_critical = FindingBuilder::new()
            .id("F003")
            .title("Critical C")
            .confidence(0.7)
            .severity(Severity::Critical)
            .lines(20, 20)
            .build();

        let config = default_config();
        let output = integrate(
            vec![
                tagged("src/main.rs", f_info),
                tagged("src/main.rs", f_high),
                tagged("src/main.rs", f_critical),
            ],
            &config,
        );

        assert_eq!(output.findings.len(), 3);
        assert_eq!(output.findings[0].severity, Severity::Critical);
        assert_eq!(output.findings[1].severity, Severity::High);
        assert_eq!(output.findings[2].severity, Severity::Info);
    }

    #[test]
    fn determinism_test() {
        // Same input produces identical output across multiple runs.
        // Use fixed IDs and deterministic config.
        let make_input = || {
            vec![
                tagged(
                    "src/main.rs",
                    FindingBuilder::new()
                        .id("DET-001")
                        .title("SQL Injection")
                        .confidence(0.8)
                        .severity(Severity::High)
                        .lines(10, 20)
                        .originating_skill("security")
                        .build(),
                ),
                tagged(
                    "src/main.rs",
                    FindingBuilder::new()
                        .id("DET-002")
                        .title("SQL Injection")
                        .confidence(0.6)
                        .severity(Severity::Medium)
                        .lines(12, 18)
                        .originating_skill("correctness")
                        .build(),
                ),
                tagged(
                    "src/lib.rs",
                    FindingBuilder::new()
                        .id("DET-003")
                        .title("Buffer Overflow")
                        .confidence(0.9)
                        .severity(Severity::Critical)
                        .lines(50, 60)
                        .build(),
                ),
            ]
        };

        let config = default_config();
        let out1 = integrate(make_input(), &config);
        let out2 = integrate(make_input(), &config);

        // Compare everything except IDs (which are fresh ULIDs) and timestamps.
        assert_eq!(out1.findings.len(), out2.findings.len());
        assert_eq!(out1.suppressed.len(), out2.suppressed.len());
        assert_eq!(out1.decisions.len(), out2.decisions.len());

        for (a, b) in out1.findings.iter().zip(out2.findings.iter()) {
            assert_eq!(a.severity, b.severity);
            assert_eq!(a.title, b.title);
            assert_eq!(a.confidence, b.confidence);
            assert_eq!(a.line_start, b.line_start);
            assert_eq!(a.line_end, b.line_end);
        }

        for (a, b) in out1.decisions.iter().zip(out2.decisions.iter()) {
            assert_eq!(a.decision, b.decision);
            assert_eq!(a.cluster_key, b.cluster_key);
            assert_eq!(a.input_finding_ids, b.input_finding_ids);
            assert_eq!(a.output_confidence, b.output_confidence);
        }
    }

    #[test]
    fn audit_records_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("integrator.jsonl");
        let writer = Arc::new(AuditWriter::<IntegratorDecisionRecord>::new(path.clone()));

        let config = IntegratorConfig {
            run_id: "audit-test-run".to_owned(),
            confidence_floor: DEFAULT_CONFIDENCE_FLOOR,
            audit_writer: Some(writer),
        };

        let f = FindingBuilder::new()
            .id("F001")
            .title("Test")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(1, 10)
            .build();

        let output = integrate(vec![tagged("src/main.rs", f)], &config);
        assert_eq!(output.decisions.len(), 1);

        // Verify the file was written.
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.is_empty(), "audit file should have been written");
        assert!(
            content.contains("audit-test-run"),
            "audit record should contain run_id"
        );
    }

    #[test]
    fn empty_input_returns_empty_output() {
        let config = default_config();
        let output = integrate(vec![], &config);
        assert!(output.findings.is_empty());
        assert!(output.suppressed.is_empty());
        assert!(output.decisions.is_empty());
    }

    #[test]
    fn canonical_pattern_short_circuits_line_check() {
        // Two findings with the same canonical_pattern but non-overlapping
        // lines should still merge.
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.7)
            .severity(Severity::High)
            .lines(10, 20)
            .canonical_pattern("sql-injection-concat")
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(100, 110)
            .canonical_pattern("sql-injection-concat")
            .originating_skill("correctness")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(
            output.findings.len(),
            1,
            "identical canonical_pattern should merge despite non-overlapping lines"
        );
        assert_eq!(output.decisions[0].decision, IntegratorDecision::Merged);
    }

    #[test]
    fn no_confidence_stays_unknown() {
        let f = FindingBuilder::new()
            .id("F001")
            .title("No confidence")
            .severity(Severity::Medium)
            .lines(1, 1)
            // No .confidence() call => None
            .build();

        let config = default_config();
        let output = integrate(vec![tagged("src/main.rs", f)], &config);

        assert_eq!(output.findings.len(), 1);
        assert_eq!(
            confidence_of(&output.findings[0]),
            None,
            "the integrator must not invent a confidence for a finding that carried none"
        );
        assert_eq!(output.decisions[0].input_confidences, vec![None]);
        assert_eq!(output.decisions[0].output_confidence, None);
    }

    /// Two axes agreeing on a defect, neither with a confidence, used to
    /// come out at 0.75 (noisy-or of two fabricated 0.5s). Agreement is
    /// still a merge; it is not a number.
    #[test]
    fn merging_unknown_confidences_stays_unknown_and_is_not_suppressed() {
        let a = FindingBuilder::new()
            .id("F001")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("correctness")
            .build();
        let b = FindingBuilder::new()
            .id("F002")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("security")
            .build();
        let output = integrate(
            vec![tagged("src/main.rs", a), tagged("src/main.rs", b)],
            &default_config(),
        );
        assert_eq!(output.findings.len(), 1, "same defect from two axes merges");
        assert!(
            output.suppressed.is_empty(),
            "nothing known, nothing below the floor"
        );
        assert_eq!(confidence_of(&output.findings[0]), None);
        assert_eq!(output.decisions[0].input_confidences, vec![None, None]);
    }

    /// One axis reports a confidence and the other does not: the known
    /// value is the merged value, undiluted by a placeholder.
    #[test]
    fn known_confidence_is_not_diluted_by_an_unknown_one() {
        let a = FindingBuilder::new()
            .id("F001")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("correctness")
            .confidence(0.6)
            .build();
        let b = FindingBuilder::new()
            .id("F002")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("security")
            .build();
        let output = integrate(
            vec![tagged("src/main.rs", a), tagged("src/main.rs", b)],
            &default_config(),
        );
        assert_eq!(output.findings.len(), 1);
        let conf = confidence_of(&output.findings[0]).unwrap();
        assert!((conf - 0.6).abs() < 1e-6, "got {conf}");
    }

    /// A computed NaN must not shadow a usable model-reported value.
    #[test]
    fn non_finite_computed_confidence_falls_back_to_the_model_value() {
        let mut f = FindingBuilder::new()
            .id("F001")
            .title("NaN computed")
            .severity(Severity::Medium)
            .lines(1, 1)
            .confidence(f32::NAN)
            .build();
        f.llm_confidence = Some(0.7);
        let got = confidence_of(&f).expect("model value must be used");
        assert!((got - 0.7).abs() < 1e-6, "got {got}");
    }

    /// The axes ask the model for a confidence; it lands in
    /// `llm_confidence`, and the integrator reads it when nothing computed
    /// one.
    #[test]
    fn model_reported_confidence_reaches_the_integrator() {
        let mut f = FindingBuilder::new()
            .id("F001")
            .title("Reported")
            .severity(Severity::Medium)
            .lines(1, 1)
            .build();
        f.llm_confidence = Some(0.2);
        let output = integrate(vec![tagged("src/main.rs", f)], &default_config());
        assert_eq!(
            output.findings.len(),
            1,
            "a model-reported 0.2 ranks and is logged; it must not suppress"
        );
        assert!(output.suppressed.is_empty());
        let got = confidence_of(&output.findings[0]).expect("reported value carried");
        assert!((got - 0.2).abs() < 1e-6, "got {got}");
        let logged = output.decisions[0].input_confidences[0].expect("logged as known");
        assert!((logged - 0.2).abs() < 1e-6, "got {logged}");
    }

    /// A model-reported 0.9 beside a computed 0.2 must not lift the pair
    /// over the floor: the floor is judged on computed values alone, while
    /// the merged (ranking, audit) value still blends both.
    #[test]
    fn reported_confidence_cannot_lift_a_computed_one_over_the_floor() {
        let low = FindingBuilder::new()
            .id("F001")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("correctness")
            .confidence(0.2)
            .build();
        let mut hedged = FindingBuilder::new()
            .id("F002")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("security")
            .build();
        hedged.llm_confidence = Some(0.9);
        let output = integrate(
            vec![tagged("src/main.rs", low), tagged("src/main.rs", hedged)],
            &default_config(),
        );
        assert!(
            output.findings.is_empty() && output.suppressed.len() == 1,
            "suppressed on 0.2"
        );
        let merged = output.decisions[0].output_confidence.unwrap();
        assert!(
            (merged - 0.92).abs() < 1e-6,
            "audit still records the blend: {merged}"
        );
    }

    /// A skill that said nothing must not outrank one that said zero.
    #[test]
    fn unknown_confidence_ranks_below_known_zero_in_originating_skills() {
        let zero = FindingBuilder::new()
            .id("F001")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("security")
            .confidence(0.0)
            .build();
        let unknown = FindingBuilder::new()
            .id("F002")
            .title("Unchecked unwrap on parse result")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("correctness")
            .build();
        let output = integrate(
            vec![tagged("src/main.rs", zero), tagged("src/main.rs", unknown)],
            &IntegratorConfig {
                confidence_floor: 0.0,
                ..default_config()
            },
        );
        assert_eq!(output.findings.len(), 1);
        assert_eq!(
            output.findings[0].originating_skill.as_deref(),
            Some("security"),
            "the known zero leads; alphabetical order would have said correctness"
        );
    }

    /// A computed confidence below the floor still suppresses: the floor is
    /// for what the pipeline established, not for what the model hedged.
    #[test]
    fn computed_confidence_below_floor_suppresses() {
        let f = FindingBuilder::new()
            .id("F001")
            .title("Computed low")
            .severity(Severity::Medium)
            .lines(1, 1)
            .confidence(0.2)
            .build();
        let output = integrate(vec![tagged("src/main.rs", f)], &default_config());
        assert!(output.findings.is_empty() && output.suppressed.len() == 1);
        assert!(
            output.decisions[0]
                .reason
                .contains("confidence 0.200 below floor"),
            "reason: {}",
            output.decisions[0].reason
        );
    }

    /// Equal confidences: the merged body comes from the sort-first member
    /// (lowest line, then title, then id), whatever order the axes emitted.
    #[test]
    fn equal_confidence_tie_keeps_the_sort_first_member_body() {
        let first = FindingBuilder::new()
            .id("F001")
            .title("Unchecked unwrap on parse result")
            .description("FIRST body")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("correctness")
            .build();
        let second = FindingBuilder::new()
            .id("F002")
            .title("Unchecked unwrap on parse result")
            .description("SECOND body")
            .severity(Severity::Medium)
            .lines(10, 12)
            .originating_skill("security")
            .build();
        for order in [
            vec![first.clone(), second.clone()],
            vec![second.clone(), first.clone()],
        ] {
            let output = integrate(
                order
                    .into_iter()
                    .map(|f| tagged("src/main.rs", f))
                    .collect(),
                &default_config(),
            );
            assert_eq!(output.findings.len(), 1);
            assert!(
                output.findings[0].description.starts_with("FIRST body"),
                "got: {}",
                output.findings[0].description
            );
        }
    }

    #[test]
    fn merged_finding_gets_fresh_ulid() {
        let f1 = FindingBuilder::new()
            .id("ORIGINAL-001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .build();
        let f2 = FindingBuilder::new()
            .id("ORIGINAL-002")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(12, 18)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1);
        let merged_id = &output.findings[0].id;
        assert_ne!(merged_id, "ORIGINAL-001");
        assert_ne!(merged_id, "ORIGINAL-002");
        assert_eq!(merged_id.len(), 26, "should be a ULID");
    }

    #[test]
    fn also_flagged_by_trailer_sanitized() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .description("Found SQL injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .originating_skill("security")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .description("Also found SQL injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(12, 18)
            .originating_skill("correctness")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1);
        let desc = &output.findings[0].description;
        assert!(
            desc.contains("Also flagged by: correctness"),
            "should have trailer; got: {desc}"
        );
    }

    #[test]
    fn evidence_merged_deduped() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .evidence("dataflow: req -> db")
            .evidence("line 15: execute()")
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(12, 18)
            .evidence("dataflow: req -> db") // duplicate
            .evidence("stack: handler -> query")
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1);
        let evidence = &output.findings[0].evidence;
        assert_eq!(evidence.len(), 3, "duplicates should be deduped");
        assert!(evidence.contains(&"dataflow: req -> db".to_owned()));
        assert!(evidence.contains(&"line 15: execute()".to_owned()));
        assert!(evidence.contains(&"stack: handler -> query".to_owned()));
    }

    #[test]
    fn bounding_line_range_computed() {
        let f1 = FindingBuilder::new()
            .id("F001")
            .title("SQL Injection")
            .confidence(0.8)
            .severity(Severity::High)
            .lines(10, 20)
            .build();
        let f2 = FindingBuilder::new()
            .id("F002")
            .title("SQL Injection")
            .confidence(0.6)
            .severity(Severity::Medium)
            .lines(15, 25)
            .build();

        let config = default_config();
        let output = integrate(
            vec![tagged("src/main.rs", f1), tagged("src/main.rs", f2)],
            &config,
        );

        assert_eq!(output.findings.len(), 1);
        assert_eq!(output.findings[0].line_start, 10);
        assert_eq!(output.findings[0].line_end, 25);
    }

    // =========================================================================
    // Folding axis findings into rule findings (#829)
    // =========================================================================

    fn rule_finding(title: &str, line: u32) -> Finding {
        FindingBuilder::new()
            .title(title)
            .description("rule says")
            .severity(Severity::Medium)
            .source(Source::Linter("ast-grep".into()))
            .lines(line, line)
            .rule_id("ast-grep:rust/ignored-io-result")
            .build()
    }

    fn axis_finding(title: &str, line: u32) -> Finding {
        FindingBuilder::new()
            .title(title)
            .description("axis says")
            .severity(Severity::High)
            .source(Source::Llm("m".into()))
            .lines(line, line)
            .confidence(0.5)
            .originating_skill("correctness")
            .build()
    }

    const RULE_TITLE: &str = "ignored-io-result: I/O Result discarded as a statement";
    const AXIS_TITLE: &str = "Result of fs::write is discarded";

    #[test]
    fn fold_merges_same_defect_into_the_rule_finding() {
        let rule = rule_finding(RULE_TITLE, 2);
        let rule_id = rule.id.clone();
        let mut findings = vec![rule];
        let folded = fold_axes_into_rule_findings(&mut findings, vec![axis_finding(AXIS_TITLE, 2)]);
        assert_eq!(folded, 1);
        assert_eq!(findings.len(), 1);
        let f = &findings[0];
        assert_eq!(f.id, rule_id);
        assert_eq!(f.title, RULE_TITLE);
        assert_eq!(f.severity, Severity::High);
        assert_eq!(f.confidence, Some(0.5));
        assert!(
            f.evidence
                .contains(&"Also flagged by the correctness axis".to_owned())
        );
        assert!(f.description.starts_with("rule says"), "{}", f.description);
        assert!(f.description.contains("axis says"), "{}", f.description);
    }

    /// #974: the `--deep` agent's unverified finding is recorded on the rule
    /// finding and labelled, but lends it no severity, confidence, evidence or fix.
    #[test]
    fn folding_an_unverified_finding_adds_no_weight() {
        use crate::finding::VerifyVerdict;
        for (verdict, severity, confidence, producer, kept) in [
            (
                VerifyVerdict::Unconfirmed,
                Severity::Low,
                Some(0.2),
                "--deep agent, unconfirmed",
                false,
            ),
            (
                VerifyVerdict::Confirmed,
                Severity::High,
                Some(0.6),
                "--deep agent",
                true,
            ),
        ] {
            let mut rule = rule_finding(RULE_TITLE, 2);
            rule.severity = Severity::Low;
            rule.confidence = Some(0.2);
            let mut agent = axis_finding(AXIS_TITLE, 2);
            agent.originating_skill = None;
            agent.confidence = Some(0.5);
            agent.evidence = vec!["agent evidence".into()];
            agent.suggested_fix = Some("agent fix".into());
            agent.set_verify_verdict(verdict);
            let mut findings = vec![rule];
            assert_eq!(fold_axes_into_rule_findings(&mut findings, vec![agent]), 1);
            assert_eq!(findings[0].severity, severity, "{verdict:?}");
            assert_eq!(findings[0].confidence, confidence, "{verdict:?}");
            let f = &findings[0];
            assert!(
                f.evidence
                    .contains(&format!("Also flagged by the {producer}")),
                "{:?}",
                f.evidence
            );
            assert!(
                f.description
                    .contains(&format!("Also flagged by: {producer} (")),
                "{}",
                f.description
            );
            // Its evidence and fix stay with the folded finding.
            assert_eq!(f.evidence.contains(&"agent evidence".to_owned()), kept);
            assert_eq!(f.suggested_fix.is_some(), kept, "{verdict:?}");
            assert_eq!(f.folded[0].suggested_fix.as_deref(), Some("agent fix"));
        }
    }

    #[test]
    fn fold_keeps_both_on_another_line_or_topic() {
        let mut findings = vec![rule_finding(RULE_TITLE, 2)];
        let folded = fold_axes_into_rule_findings(
            &mut findings,
            vec![
                axis_finding(AXIS_TITLE, 9),
                axis_finding("Integer overflow in the counter", 2),
            ],
        );
        assert_eq!(folded, 0);
        assert_eq!(findings.len(), 3);
    }

    /// Settling can rescue the axis finding (a model finding in a changed
    /// function) but never the rule finding, so an out-of-diff rule finding
    /// must not absorb it.
    #[test]
    fn fold_skips_a_rule_finding_outside_the_diff() {
        let mut rule = rule_finding(RULE_TITLE, 2);
        rule.in_diff = Some(false);
        let mut findings = vec![rule];
        let folded = fold_axes_into_rule_findings(&mut findings, vec![axis_finding(AXIS_TITLE, 2)]);
        assert_eq!(folded, 0);
        assert_eq!(findings.len(), 2);
    }

    /// Only rule and local-AST findings are targets: an axis finding never
    /// folds into a model finding, including one appended in the same call.
    #[test]
    fn fold_never_targets_a_model_finding() {
        let mut findings = vec![axis_finding(AXIS_TITLE, 2)];
        let folded = fold_axes_into_rule_findings(
            &mut findings,
            vec![axis_finding(AXIS_TITLE, 2), axis_finding(AXIS_TITLE, 2)],
        );
        assert_eq!(folded, 0);
        assert_eq!(findings.len(), 3);
    }

    /// The integrator's test, kept by its extraction into `same_defect`:
    /// two findings with one rule id on overlapping lines are one defect
    /// whatever their titles; different rule ids need a shared topic.
    #[test]
    fn fold_never_crosses_lines_on_a_shared_canonical_pattern() {
        // One pattern, three instances: the rule flags lines 2 and 3, the
        // axis flags lines 3 and 4, every finding naming the same pattern.
        let with_pattern = |mut f: Finding| {
            f.canonical_pattern = Some("fs-write-result-discarded".into());
            f
        };
        let first = with_pattern(rule_finding(RULE_TITLE, 2));
        let second = with_pattern(rule_finding(RULE_TITLE, 3));
        let mut findings = vec![first.clone(), second.clone()];
        let folded = fold_axes_into_rule_findings(
            &mut findings,
            vec![
                with_pattern(axis_finding(AXIS_TITLE, 3)),
                with_pattern(axis_finding(AXIS_TITLE, 4)),
            ],
        );
        assert_eq!(folded, 1);
        assert_eq!(findings.len(), 3, "{findings:#?}");
        assert_eq!(
            findings[0].description, first.description,
            "first absorbed it"
        );
        assert!(findings[1].description.contains("axis says"));
        assert_eq!(findings[2].line_start, 4, "the unflagged instance survives");
        assert!(findings[2].rule_id.is_none());
    }

    /// Two same-pattern axis findings on lines 3 and 4 leave the integrator
    /// as one finding spanning 3-4. Folded into the line-3 rule finding, the
    /// line-4 instance would be lost, so it stays a finding of its own. The
    /// rule's range may be the larger one.
    #[test]
    fn fold_requires_the_axis_range_within_the_rule_range() {
        let mut spanning = axis_finding(AXIS_TITLE, 3);
        spanning.line_end = 4;
        let mut findings = vec![rule_finding(RULE_TITLE, 3)];
        let folded = fold_axes_into_rule_findings(&mut findings, vec![spanning]);
        assert_eq!(folded, 0, "{findings:#?}");
        assert_eq!(findings.len(), 2);
        assert_eq!((findings[1].line_start, findings[1].line_end), (3, 4));

        let mut wide_rule = rule_finding(RULE_TITLE, 2);
        wide_rule.line_end = 5;
        let mut findings = vec![wide_rule];
        let folded = fold_axes_into_rule_findings(&mut findings, vec![axis_finding(AXIS_TITLE, 3)]);
        assert_eq!(folded, 1, "{findings:#?}");
    }

    #[test]
    fn same_defect_rule_id_needs_both_sides() {
        let a = rule_finding("alpha beta", 2);
        let mut b = rule_finding("gamma delta", 2);
        assert!(same_defect(&a, &b));
        b.rule_id = Some("ast-grep:rust/other".into());
        assert!(!same_defect(&a, &b));
    }
}
