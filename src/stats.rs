use crate::analytics;
use crate::dimensions::{self, ContextDimensionSlice, DimensionSlice, FileHotspotRow};
use crate::feedback::FeedbackStore;
use crate::formatting;
use crate::glyphs;
use crate::output::Style;
use crate::review_log::ReviewLog;
use crate::telemetry::TelemetryStore;
/// Stats dashboard -- reads local data files and computes metrics.
use anyhow::Context;

/// Highlights cap: we show the most active slices, trimmed hard to keep the
/// default dashboard compact. Callers wanting everything use --by-repo etc.
const HIGHLIGHT_TOP_N: usize = 3;
/// Rolling-50 windows for the precision trajectory sparkline. 4 windows
/// covers ~200 recent reviews which is enough to read a trend.
const ROLLING_N: usize = 50;
const ROLLING_WINDOWS: usize = 4;

/// #491 guard: `TelemetryEntry` fields that `compute_report` actually reads
/// back. Paired with `TELEMETRY_WRITE_ONLY_ALLOWLIST`; the guard test
/// `every_telemetry_field_is_consumed_or_allowlisted` asserts the two lists
/// together cover every serialized field. Adding a counter then forces a
/// deliberate choice about who reads it instead of a silent omission.
///
/// ponytail: hand-maintained. The test proves every field is *accounted for*,
/// not that `compute_report` truly touches the ones listed here — Rust has no
/// field reflection, and a proc-macro tracking real reads would cost more than
/// the bug it prevents.
pub const TELEMETRY_CONSUMED_FIELDS: &[&str] = &[
    "ts",       // load_since() window filter
    "findings", // findings_per_review, tokens_per_finding, capture_total
    "model",    // modal model
    "tokens_in",
    "tokens_out",
    "suppressed",  // suppression_rate
    "duration_ms", // Activity: avg duration
    // Context7 block, emitted when any counter is non-zero.
    "context7_resolved",
    "context7_resolve_failed",
    "context7_query_failed",
    "context7_skipped_popular",
    "context7_sections_off_library",
    "fp_kind_utilization_rate", // Feedback Health: "FP kinds tagged"
    // Judge block, emitted when the judge ran at all.
    "judge_calls",
    "judge_approved",
    "judge_rejected",
    "judge_uncertain",
    "judge_skipped",
    "judge_cache_hits",
    "judge_latency_ms",
];

/// #491 debt ledger: fields written to `~/.quorum/telemetry.jsonl` that no
/// stats view reads back, each with the reason that is acceptable. Every entry
/// here is a metric whose silence is indistinguishable from health. Shrink
/// this list; do not grow it.
pub const TELEMETRY_WRITE_ONLY_ALLOWLIST: &[(&str, &str)] = &[(
    "files",
    "per-review path list, not an aggregate metric; file-level rollups come \
     from feedback via `stats --by-file`",
)];

/// #491: aggregate of the `TelemetryEntry` counters that used to be written
/// and never read. Summed over the same 7-day window as the rest of the
/// Activity block.
///
/// Rendering follows the `suppressed` precedent — a block is printed only
/// when something in it is non-zero, so a clean run stays quiet.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct TelemetryCounters {
    pub context7_resolved: u64,
    pub context7_resolve_failed: u64,
    pub context7_query_failed: u64,
    pub context7_skipped_popular: u64,
    pub context7_sections_off_library: u64,
    pub judge_calls: u64,
    pub judge_approved: u64,
    pub judge_rejected: u64,
    pub judge_uncertain: u64,
    pub judge_skipped: u64,
    pub judge_cache_hits: u64,
    pub judge_latency_ms: u64,
    /// Mean review wall-clock over the window. 0 when no reviews.
    pub avg_duration_ms: u64,
    /// Mean of the per-review rate over entries that carry one. `None` when
    /// no entry in the window had FP feedback to measure.
    pub fp_kind_utilization_rate: Option<f64>,
}

impl TelemetryCounters {
    /// True when any Context7 counter fired -- gates the Context7 block.
    pub fn any_context7(&self) -> bool {
        self.context7_resolved
            | self.context7_resolve_failed
            | self.context7_query_failed
            | self.context7_skipped_popular
            | self.context7_sections_off_library
            != 0
    }

    /// True when the judge ran (or was deliberately skipped) at all.
    pub fn any_judge(&self) -> bool {
        self.judge_calls | self.judge_skipped | self.judge_cache_hits != 0
    }

    /// Fold a window of telemetry entries into one aggregate.
    fn sum(entries: &[crate::telemetry::TelemetryEntry]) -> Self {
        let mut c = Self::default();
        let mut duration_total: u64 = 0;
        let mut fp_kind_total: f64 = 0.0;
        let mut fp_kind_n: usize = 0;

        for e in entries {
            c.context7_resolved += u64::from(e.context7_resolved);
            c.context7_resolve_failed += u64::from(e.context7_resolve_failed);
            c.context7_query_failed += u64::from(e.context7_query_failed);
            c.context7_skipped_popular += u64::from(e.context7_skipped_popular);
            c.context7_sections_off_library += u64::from(e.context7_sections_off_library);
            c.judge_calls += u64::from(e.judge_calls);
            c.judge_approved += u64::from(e.judge_approved);
            c.judge_rejected += u64::from(e.judge_rejected);
            c.judge_uncertain += u64::from(e.judge_uncertain);
            c.judge_skipped += u64::from(e.judge_skipped);
            c.judge_cache_hits += u64::from(e.judge_cache_hits);
            c.judge_latency_ms = c.judge_latency_ms.saturating_add(e.judge_latency_ms);
            duration_total = duration_total.saturating_add(e.duration_ms);
            // NaN-safe: a corrupt row must not poison the mean.
            if let Some(r) = e.fp_kind_utilization_rate.filter(|r| r.is_finite()) {
                fp_kind_total += f64::from(r);
                fp_kind_n += 1;
            }
        }

        if !entries.is_empty() {
            c.avg_duration_ms = duration_total / entries.len() as u64;
        }
        if fp_kind_n > 0 {
            c.fp_kind_utilization_rate = Some(fp_kind_total / fp_kind_n as f64);
        }
        c
    }
}

pub struct StatsReport {
    pub feedback_count: usize,
    pub precision: f64,
    pub tp: usize,
    pub fp: usize,
    pub partial: usize,
    pub wontfix: usize,
    pub precision_trend: Vec<analytics::PrecisionWindow>,
    pub reviews_7d: usize,
    pub findings_per_review: f64,
    pub suppression_rate: f64,
    pub tokens_in_7d: u64,
    pub tokens_out_7d: u64,
    /// Input tokens the provider served from its prompt cache: part of what
    /// `tokens_in_7d` counts. Summed from the review log
    /// (`reviews.tokens_cache_read`), the only place the count is stored: the
    /// telemetry rows the other two totals come from have no such column.
    /// A review writes both rows, each best-effort and each with its own
    /// timestamp, so after a failed write (or for a review exactly at the
    /// 7-day edge) this can cover a review the other totals do not, or the
    /// reverse; nothing clamps it to `tokens_in_7d`.
    pub tokens_cache_read_7d: u64,
    pub cost_7d: CostEstimate,
    pub tokens_per_finding: f64,
    pub model: String,
    pub top_repos: Vec<DimensionSlice>,
    pub top_callers: Vec<DimensionSlice>,
    pub rolling_windows: Vec<DimensionSlice>,
    /// Provenance-tier breakdown (Human / PostFix / External / AutoCalib /
    /// Unknown). Computed from the same feedback store as `precision`.
    pub tier_summary: analytics::TierSummary,

    // ─── Stats redesign Phase A: linkage / capture / external overlap ───
    //
    /// Fraction of feedback entries whose finding_id matches some review's
    /// finding_ids. Gates whether per-finding precision math is shown.
    pub linkage_rate: f64,
    pub linkage_linked: usize,
    pub linkage_unlinked: usize,
    /// Fraction of recent (7d) findings that received any feedback. Used
    /// inline with the headline trend so trend footing is visible.
    pub capture_rate: f64,
    pub capture_labeled: usize,
    pub capture_total: usize,
    /// True iff `linkage_rate >= 0.85`. Drives the headline-trend
    /// rendering between per-finding (`precision_trend_per_finding`) and
    /// the entry-level fallback with banner.
    pub headline_trend_uses_finding_id: bool,
    /// Per-agent overlap with quorum's own (Human-tier) verdicts. Surfaced
    /// in the External corpus block.
    pub external_overlap: analytics::ExternalOverlap,
    /// #736: owner verdicts per reviewer that raised the finding, as
    /// [tp, partial, fp, wontfix]. Sorted by reviewer name.
    pub found_by: Vec<(String, [usize; 4])>,
    /// Per-finding precision trend (None when linkage rate is below the
    /// per-finding gate so renderers don't have to recompute the cutoff).
    pub precision_trend_per_finding: Vec<analytics::PrecisionWindow>,

    /// #491: Context7 / judge / duration counters, summed over the same
    /// 7-day window as the Activity block.
    pub counters: TelemetryCounters,
}

/// Take top-N slices by review volume. Ties resolved by insertion order
/// (which reflects first-seen-in-log); stable enough for a highlight.
fn take_top(mut slices: Vec<DimensionSlice>, n: usize) -> Vec<DimensionSlice> {
    slices.sort_by_key(|s| std::cmp::Reverse(s.n_reviews));
    slices.truncate(n);
    slices
}

/// Cached input tokens of the reviews logged at or after `since`.
fn cache_read_since(
    records: &[crate::review_log::ReviewRecord],
    since: chrono::DateTime<chrono::Utc>,
) -> u64 {
    records
        .iter()
        .filter(|r| r.timestamp >= since)
        .map(|r| r.tokens_cache_read)
        .sum()
}

/// What a period's reviews cost, estimated from the review log (#961).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CostEstimate {
    pub usd: f64,
    /// Models (with the tier, when it is the reason) that have no known
    /// price: `usd` leaves their tokens out.
    pub unpriced: std::collections::BTreeSet<String>,
    /// Reviews recorded before usage was kept per model: priced as if their
    /// first model had made every call at the standard tier.
    pub reviews_before_breakdown: usize,
    /// Answers that reported no usage, so cost something `usd` leaves out.
    pub calls_without_usage: u64,
    /// Answers that did not say which tier served them although one was asked
    /// for: priced at the standard tier.
    pub calls_tier_unreported: u64,
}

impl CostEstimate {
    fn is_empty(&self) -> bool {
        self.usd == 0.0 && self.caveats().is_empty()
    }

    /// The unpriced names for a terminal: a served tier is the provider's
    /// text, so control characters are neutralised.
    fn unpriced_names(&self) -> Vec<String> {
        self.unpriced
            .iter()
            .map(|n| quorum::redact::for_log(n, 80))
            .collect()
    }

    /// What the figure leaves out or assumes, for the text outputs.
    fn caveats(&self) -> String {
        let mut parts = Vec::new();
        if !self.unpriced.is_empty() {
            parts.push(format!("no price for {}", self.unpriced_names().join(", ")));
        }
        if self.calls_without_usage > 0 {
            parts.push(format!(
                "{} calls reported no usage",
                self.calls_without_usage
            ));
        }
        if self.calls_tier_unreported > 0 {
            parts.push(format!(
                "{} calls at an unreported tier, priced as standard",
                self.calls_tier_unreported
            ));
        }
        if self.reviews_before_breakdown > 0 {
            parts.push(format!(
                "{} older reviews at standard price",
                self.reviews_before_breakdown
            ));
        }
        parts.join("; ")
    }
}

fn cost_since(
    records: &[crate::review_log::ReviewRecord],
    since: chrono::DateTime<chrono::Utc>,
) -> CostEstimate {
    let mut cost = CostEstimate::default();
    for r in records.iter().filter(|r| r.timestamp >= since) {
        let before_breakdown;
        let usage = if r.usage.is_empty() && r.tokens_in + r.tokens_out > 0 {
            cost.reviews_before_breakdown += 1;
            before_breakdown = [crate::llm_client::ModelUsage {
                model: r.model.clone(),
                tokens_in: r.tokens_in,
                tokens_out: r.tokens_out,
                tokens_cache_read: r.tokens_cache_read,
                ..Default::default()
            }];
            &before_breakdown[..]
        } else {
            &r.usage[..]
        };
        for u in usage {
            cost.calls_without_usage += u.calls_without_usage;
            cost.calls_tier_unreported += u.calls_tier_unreported;
            match (formatting::estimate_cost(u), &u.tier) {
                (Some(usd), _) => cost.usd += usd,
                (None, Some(tier)) => {
                    cost.unpriced.insert(format!("{} ({tier})", u.model));
                }
                (None, None) => {
                    cost.unpriced.insert(u.model.clone());
                }
            }
        }
    }
    cost
}

pub fn compute_report(
    feedback_store: &FeedbackStore,
    telemetry_store: &TelemetryStore,
    review_log: &ReviewLog,
) -> anyhow::Result<StatsReport> {
    // #980: an unreadable store is an error, not a report of zeros.
    let feedback = feedback_store.load_all()?;
    let feedback_count = feedback.len();
    let tier_summary = analytics::compute_tier_stats(&feedback);

    // Aggregate feedback stats
    let stats = analytics::compute_stats(&feedback);
    let total_tp: usize = stats.values().map(|s| s.tp).sum();
    let total_fp: usize = stats.values().map(|s| s.fp).sum();
    let total_partial: usize = stats.values().map(|s| s.partial).sum();
    let total_wontfix: usize = stats.values().map(|s| s.wontfix).sum();
    let relevant = total_tp + total_partial;
    let precision_denom = relevant + total_fp;
    let precision = if precision_denom > 0 {
        relevant as f64 / precision_denom as f64
    } else {
        0.0
    };

    // Precision trend (7-day windows)
    let precision_trend = analytics::precision_trend(&feedback, 7);

    // Telemetry: last 7 days
    let since_7d = chrono::Utc::now() - chrono::Duration::days(7);
    let recent = telemetry_store
        .load_since(since_7d)
        .context("cannot read the last week's telemetry")?;
    let reviews_7d = recent.len();
    let tokens_in_7d: u64 = recent.iter().map(|e| e.tokens_in).sum();
    let tokens_out_7d: u64 = recent.iter().map(|e| e.tokens_out).sum();

    let total_findings_7d: usize = recent
        .iter()
        .map(|e| e.findings.values().sum::<usize>())
        .sum();
    let total_suppressed_7d: usize = recent.iter().map(|e| e.suppressed).sum();

    // #491: the counters that used to be written and never read.
    let counters = TelemetryCounters::sum(&recent);

    let findings_per_review = if reviews_7d > 0 {
        total_findings_7d as f64 / reviews_7d as f64
    } else {
        0.0
    };

    let suppression_rate = if total_findings_7d + total_suppressed_7d > 0 {
        total_suppressed_7d as f64 / (total_findings_7d + total_suppressed_7d) as f64
    } else {
        0.0
    };

    let tokens_per_finding = if total_findings_7d > 0 {
        (tokens_in_7d + tokens_out_7d) as f64 / total_findings_7d as f64
    } else {
        0.0
    };

    // Most frequent model in recent telemetry
    let mut model_counts = std::collections::HashMap::<String, usize>::new();
    for entry in &recent {
        if !entry.model.is_empty() {
            *model_counts.entry(entry.model.clone()).or_insert(0) += 1;
        }
    }
    let model = model_counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(m, _)| m)
        .unwrap_or_default();

    // Dimensional highlights: load all for repo/caller bucketing.
    // An empty log is "no data", which the renderer hides; an unreadable one
    // is an error.
    let review_records = review_log
        .load_all()
        .context("cannot read the review log")?;
    let tokens_cache_read_7d = cache_read_since(&review_records, since_7d);
    let cost_7d = cost_since(&review_records, since_7d);
    let top_repos = take_top(dimensions::group_by_repo(&review_records), HIGHLIGHT_TOP_N);
    let top_callers = take_top(
        dimensions::group_by_caller(&review_records),
        HIGHLIGHT_TOP_N,
    );

    // Rolling windows: only need last N * ROLLING_WINDOWS records.
    let rolling_needed = ROLLING_N.saturating_mul(ROLLING_WINDOWS);
    let rolling_records = review_log
        .load_recent(rolling_needed)
        .context("cannot read the recent reviews")?;
    let rolling_windows = dimensions::rolling_window(&rolling_records, ROLLING_N, ROLLING_WINDOWS);

    // Linkage: only needs finding_ids, not full records.
    let finding_ids = review_log
        .load_all_finding_ids()
        .context("cannot read the recorded finding IDs")?;
    let link = analytics::linkage_stats_from_ids(&finding_ids, &feedback);
    let linkage_rate = link.rate();
    let headline_trend_uses_finding_id = linkage_rate >= 0.85;

    let capture_total = total_findings_7d;
    // Capture-labeled = feedback entries timestamped in the 7d window.
    // Coarse but useful — exact would require joining each feedback row
    // to a review timestamp, which we deliberately don't do here.
    let capture_labeled = feedback.iter().filter(|e| e.timestamp >= since_7d).count();
    let capture_rate = if capture_total > 0 {
        (capture_labeled as f64 / capture_total as f64).min(1.0)
    } else {
        0.0
    };

    // Build a quorum verdict map (Human-tier) keyed by finding_id for
    // External overlap computation.
    let mut quorum_verdicts: std::collections::HashMap<String, crate::feedback::Verdict> =
        std::collections::HashMap::new();
    for e in &feedback {
        if !matches!(e.provenance, crate::feedback::Provenance::Human) {
            continue;
        }
        if let Some(fid) = &e.finding_id {
            quorum_verdicts.insert(fid.clone(), e.verdict.clone());
        }
    }
    let external_overlap = analytics::compute_external_overlap(&feedback, &quorum_verdicts);
    let mut found_by = std::collections::BTreeMap::<String, [usize; 4]>::new();
    for e in &feedback {
        let Some(who) = &e.found_by else { continue };
        // Owner-judged only: the label must hold even for a hand-edited row.
        if !matches!(
            e.provenance,
            crate::feedback::Provenance::Human | crate::feedback::Provenance::PostFix
        ) {
            continue;
        }
        let slot = match e.verdict {
            crate::feedback::Verdict::Tp => 0,
            crate::feedback::Verdict::Partial => 1,
            crate::feedback::Verdict::Fp => 2,
            crate::feedback::Verdict::Wontfix => 3,
            _ => continue,
        };
        found_by.entry(who.clone()).or_default()[slot] += 1;
    }
    let found_by: Vec<_> = found_by.into_iter().collect();

    let precision_trend_per_finding = if headline_trend_uses_finding_id {
        analytics::precision_trend_per_finding(&feedback, 7)
    } else {
        Vec::new()
    };

    Ok(StatsReport {
        feedback_count,
        precision,
        tp: total_tp,
        fp: total_fp,
        partial: total_partial,
        wontfix: total_wontfix,
        precision_trend,
        reviews_7d,
        findings_per_review,
        suppression_rate,
        tokens_in_7d,
        tokens_out_7d,
        tokens_cache_read_7d,
        cost_7d,
        tokens_per_finding,
        model,
        top_repos,
        top_callers,
        rolling_windows,
        tier_summary,
        linkage_rate,
        linkage_linked: link.linked,
        linkage_unlinked: link.unlinked,
        capture_rate,
        capture_labeled,
        capture_total,
        headline_trend_uses_finding_id,
        external_overlap,
        found_by,
        precision_trend_per_finding,
        counters,
    })
}

/// Default-shape dashboard without dimensional highlights. For callers that
/// want the pre-highlights output; reachable via `stats --minimal`.
pub fn format_human_minimal(report: &StatsReport, style: &Style) -> String {
    format_human_core(report, style)
}

/// Minimum window count for showing a precision percentage. Below this
/// the window is rendered as `n<30` to flag low-N noise — matches the
/// design doc's stability cutoff.
const MIN_TREND_WINDOW_N: usize = 30;

/// Render the External corpus block — per-agent contribution and
/// agreement rate against quorum's Human-tier verdicts.
pub fn format_external_corpus(overlap: &analytics::ExternalOverlap) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    writeln!(out, "\nExternal corpus").unwrap();
    for agent in &overlap.per_agent {
        if agent.overlap == 0 {
            writeln!(
                out,
                "  {agent}: {findings} entries (no overlap with quorum verdicts)",
                agent = agent.agent,
                findings = agent.findings,
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "  {agent}: {findings} entries, {overlap} overlap, {pct}% agreement",
                agent = agent.agent,
                findings = agent.findings,
                overlap = agent.overlap,
                pct = (agent.agreement_rate() * 100.0).round() as u32,
            )
            .unwrap();
        }
    }
    out
}

/// Render the headline precision trend with Wilson CI on the most recent
/// window. Uses `precision_trend_per_finding` when the linkage gate is
/// open; otherwise falls back to entry-level `precision_trend` with a
/// "entry-level pending finding-id rollout" banner.
/// Render the severity-regression alarm, or nothing when healthy.
///
/// Deliberately loud and deliberately unconditional: the 0.28.0 outage was
/// recorded accurately in `reviews.jsonl` for two months and never read back,
/// because reading it required a suspicion nobody had. A ledger nobody queries
/// on a schedule is decoration.
#[must_use]
pub fn format_severity_regression(reg: &dimensions::SeverityRegression) -> String {
    format!(
        "\nWARNING: high-severity findings collapsed on quorum {v}.\n\
         \x20 {rate:.3} critical+high per file over {files} files, against a \
         {base:.3} median on earlier versions ({pct:.0}% of baseline).\n\
         \x20 A reviewer that silently stops reporting looks identical to a clean \
         codebase. Check that the LLM leg is producing findings before trusting \
         a quiet result.\n",
        v = reg.version,
        rate = reg.rate,
        files = reg.files,
        base = reg.baseline,
        pct = (reg.rate / reg.baseline) * 100.0,
    )
}

pub fn format_headline_trend(report: &StatsReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();

    let (windows, banner) = if report.headline_trend_uses_finding_id {
        (&report.precision_trend_per_finding, None)
    } else {
        (
            &report.precision_trend,
            Some("entry-level pending finding-id rollout"),
        )
    };

    if windows.is_empty() {
        if let Some(b) = banner {
            writeln!(out, "  Trend: (no data) — {b}").unwrap();
        } else {
            writeln!(out, "  Trend: (no data)").unwrap();
        }
        return out;
    }

    // Build "77 → 81 → 78 → 76%" chain — tail window keeps `%` to anchor
    // the eye on the current value.
    let mut chain = String::new();
    for (i, w) in windows.iter().enumerate() {
        let is_last = i == windows.len() - 1;
        let cell = if w.count < MIN_TREND_WINDOW_N {
            "n<30".to_string()
        } else if is_last {
            format!("{}%", (w.precision * 100.0).round() as u32)
        } else {
            format!("{}", (w.precision * 100.0).round() as u32)
        };
        if i > 0 {
            chain.push_str(" → ");
        }
        chain.push_str(&cell);
    }

    let tail = windows.last().unwrap();
    let ci = if tail.count >= MIN_TREND_WINDOW_N && tail.precision_denom > 0 {
        let successes = (tail.precision * tail.precision_denom as f64).round() as usize;
        let (lo, hi) = crate::stats_math::wilson_interval(successes, tail.precision_denom, 0.95);
        format!(
            " [{lo}-{hi}]",
            lo = (lo * 100.0).round() as u32,
            hi = (hi * 100.0).round() as u32,
        )
    } else {
        String::new()
    };

    let n_annotation = format!(" n={}", tail.count);
    let capture = if report.capture_total > 0 {
        format!(
            ", capture: {}% ({}/{})",
            (report.capture_rate * 100.0).round() as u32,
            report.capture_labeled,
            report.capture_total,
        )
    } else {
        String::new()
    };

    if let Some(b) = banner {
        writeln!(out, "  Trend: {chain}{ci}{n_annotation}{capture} — {b}").unwrap();
    } else {
        writeln!(out, "  Trend: {chain}{ci}{n_annotation}{capture}").unwrap();
    }
    out
}

pub fn format_human(report: &StatsReport, style: &Style) -> String {
    // Default = !full: hide By caller and Rolling, keep By repo. See
    // format_human_with_full for the full-fat variant.
    format_human_with_full(report, style, false)
}

/// Render the dashboard, gating dimensional drill-downs (By caller,
/// Rolling N) on `full`. By repo stays in default — it's the most
/// scannable orientation.
pub fn format_human_with_full(report: &StatsReport, style: &Style, full: bool) -> String {
    let mut out = format_human_core(report, style);
    let unicode = crate::output::unicode_ok_default();
    if !report.top_repos.is_empty() {
        out.push_str(&format_highlight_block(
            "By repo (top)",
            &report.top_repos,
            style,
            unicode,
        ));
    }
    if full {
        if !report.top_callers.is_empty() {
            out.push_str(&format_highlight_block(
                "By caller (top)",
                &report.top_callers,
                style,
                unicode,
            ));
        }
        if !report.rolling_windows.is_empty() {
            out.push_str(&format_highlight_block(
                "Rolling windows (50 reviews each)",
                &report.rolling_windows,
                style,
                unicode,
            ));
        }
    }
    out
}

/// One highlight section: a mini-table (up to 3 rows) sized to not compete
/// with the full --by-repo/--by-caller tables. Intentionally narrower than
/// format_dimension_table.
fn format_highlight_block(
    title: &str,
    slices: &[DimensionSlice],
    style: &Style,
    unicode: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "\n{bold}{title}{reset}\n",
        bold = style.bold,
        reset = style.reset,
        title = title,
    ));
    for s in slices {
        let key = if s.key.chars().count() > 18 {
            let t: String = s.key.chars().take(17).collect();
            format!("{}.", t)
        } else {
            s.key.clone()
        };
        let trend = if s.sparkline_points.is_empty() {
            String::new()
        } else {
            let spark = glyphs::sparkline(&s.sparkline_points, unicode);
            let arrow = glyphs::trend_arrow(&s.sparkline_points, unicode);
            format!("  {} {}", spark, arrow)
        };
        let low = if s.low_sample {
            format!(
                "  {dim}(low sample){reset}",
                dim = style.dim,
                reset = style.reset
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  {key:<18}  {reviews:>4} reviews  {fpf:>5.1} find/file{trend}{low}\n",
            key = key,
            reviews = s.n_reviews,
            fpf = s.findings_per_file,
            trend = trend,
            low = low,
        ));
    }
    out
}

/// #491: Context7 and judge counter blocks. Each is emitted only when
/// something in it fired, so a clean run's dashboard is unchanged.
fn format_counter_blocks(c: &TelemetryCounters, style: &Style) -> String {
    let mut out = String::new();

    if c.any_context7() {
        out.push_str(&format!(
            "\n{bold}Context7 (last 7 days){reset}\n",
            bold = style.bold,
            reset = style.reset
        ));
        out.push_str(&format!(
            // #843: v3 searches under the v1 counter names (see main.rs).
            "  Searches with docs: {}  No docs: {}  Failed: {}\n",
            c.context7_resolved, c.context7_resolve_failed, c.context7_query_failed,
        ));
        out.push_str(&format!(
            "  Skipped (popular): {}\n",
            c.context7_skipped_popular,
        ));
        if c.context7_sections_off_library > 0 {
            out.push_str(&format!(
                "  Sections from other libraries dropped: {}\n",
                c.context7_sections_off_library,
            ));
        }
    }

    if c.any_judge() {
        out.push_str(&format!(
            "\n{bold}Judge (last 7 days){reset}\n",
            bold = style.bold,
            reset = style.reset
        ));
        out.push_str(&format!(
            "  Calls: {}  Approved: {}  Rejected: {}  Uncertain: {}\n",
            c.judge_calls, c.judge_approved, c.judge_rejected, c.judge_uncertain,
        ));
        let avg_latency = c.judge_latency_ms.checked_div(c.judge_calls).unwrap_or(0);
        out.push_str(&format!(
            "  Skipped: {}  Cache hits: {}  Avg latency: {}\n",
            c.judge_skipped,
            c.judge_cache_hits,
            formatting::format_duration(std::time::Duration::from_millis(avg_latency)),
        ));
    }

    out
}

fn format_human_core(report: &StatsReport, style: &Style) -> String {
    let mut out = String::new();

    out.push_str(&format!(
        "{bold}Feedback Health{reset}\n",
        bold = style.bold,
        reset = style.reset
    ));
    out.push_str(&format!(
        "  Entries: {}  Precision: {}\n",
        formatting::format_count(report.feedback_count as u64),
        formatting::format_pct(report.precision),
    ));
    out.push_str(&format!(
        "  TP: {}  FP: {}  Partial: {}  Wontfix: {}\n",
        report.tp, report.fp, report.partial, report.wontfix,
    ));
    if let Some(rate) = report.counters.fp_kind_utilization_rate {
        out.push_str(&format!(
            "  FP kinds tagged: {}\n",
            formatting::format_pct(rate)
        ));
    }

    // Channel attribution table — counts only, no precision column.
    // Always rendered (even all-zero Human) so the dashboard shape is
    // stable; format_channel_attribution hides empty non-Human channels.
    out.push('\n');
    out.push_str(&analytics::format_channel_attribution(&report.tier_summary));

    // Headline trend with Wilson CI on the most recent window, plus
    // capture-rate inline so trend footing is visible.
    out.push_str(&format_headline_trend(report));

    // External corpus block — per-agent overlap + agreement rate.
    if !report.external_overlap.per_agent.is_empty() {
        out.push_str(&format_external_corpus(&report.external_overlap));
    }
    if !report.found_by.is_empty() {
        out.push_str("\nFound by (owner-judged)\n");
        for (who, [tp, partial, fp, wontfix]) in &report.found_by {
            let n = tp + partial + fp + wontfix;
            out.push_str(&format!(
                "  {who}: {n} judged ({tp} tp, {partial} partial, {fp} fp, {wontfix} wontfix)\n"
            ));
        }
    }

    out.push_str(&format!(
        "\n{bold}Activity (last 7 days){reset}\n",
        bold = style.bold,
        reset = style.reset
    ));
    out.push_str(&format!(
        "  Reviews: {}  Findings/review: {:.1}  Suppression: {}{}\n",
        report.reviews_7d,
        report.findings_per_review,
        formatting::format_pct(report.suppression_rate),
        if report.counters.avg_duration_ms > 0 {
            format!(
                "  Avg duration: {}",
                formatting::format_duration(std::time::Duration::from_millis(
                    report.counters.avg_duration_ms
                ))
            )
        } else {
            String::new()
        },
    ));

    out.push_str(&format_counter_blocks(&report.counters, style));

    // Cached tokens come from the review log, the other two from telemetry:
    // a cached count with no telemetry behind it is still printed, beside
    // the zeros, rather than dropped.
    if report.tokens_in_7d > 0
        || report.tokens_out_7d > 0
        || report.tokens_cache_read_7d > 0
        || !report.cost_7d.is_empty()
    {
        out.push_str(&format!(
            "\n{bold}Spend (last 7 days){reset}\n",
            bold = style.bold,
            reset = style.reset
        ));
        // The cached share is shown only when the provider reported one.
        let cached = if report.tokens_cache_read_7d > 0 {
            format!(
                " ({} cached)",
                formatting::format_count(report.tokens_cache_read_7d)
            )
        } else {
            String::new()
        };
        let caveats = report.cost_7d.caveats();
        let caveats = if caveats.is_empty() {
            caveats
        } else {
            format!("; {caveats}")
        };
        out.push_str(&format!(
            "  Tokens: {} in{cached} / {} out  Cost: {} (estimate{caveats})  Tokens/finding: {}\n",
            formatting::format_count(report.tokens_in_7d),
            formatting::format_count(report.tokens_out_7d),
            formatting::format_cost(report.cost_7d.usd),
            formatting::format_count(report.tokens_per_finding as u64),
        ));
    }

    out
}

/// Render a dimensional-stats table (by-repo / by-caller / rolling) for humans.
/// Follows DESIGN.md §4 (dim labels, default values, 2-space indent) and §11 (numeric formatting).
pub fn format_dimension_table(
    mode: &str,
    slices: &[DimensionSlice],
    style: &Style,
    unicode: bool,
) -> String {
    let mut out = String::new();
    let key_header = match mode {
        "by-caller" => "Caller",
        "by-version" => "Version",
        "rolling" => "Window",
        _ => "Repo",
    };

    out.push_str(&format!(
        "{bold}~ Stats: {mode}{reset}\n\n",
        bold = style.bold,
        reset = style.reset,
        mode = mode,
    ));

    if slices.is_empty() {
        out.push_str("  (no data)\n");
        return out;
    }

    // Column widths -- fixed so layout stays aligned in monospace terminals.
    let key_width = 16usize;
    out.push_str(&format!(
        "  {bold}{key:<kw$}  {:>7}  {:>13}  {:<22}  {:<16}{reset}\n",
        "Reviews",
        "Findings/file",
        "Accept rate",
        "Trend",
        bold = style.bold,
        reset = style.reset,
        key = key_header,
        kw = key_width,
    ));

    for s in slices {
        let display_key = truncate_key(&s.key, key_width);

        let accept_cell = match s.accept_rate {
            Some(r) if !s.low_sample => {
                let bar = glyphs::hbar(r * 100.0, 100.0, unicode);
                let pct = format!("{:>3}%", (r * 100.0).round() as i64);
                format!(
                    "{}{bar}{reset} {}",
                    color_for_accept(r, style),
                    pct,
                    bar = bar,
                    reset = style.reset
                )
            }
            _ => format!(
                "{dim}—                    {reset}",
                dim = style.dim,
                reset = style.reset
            ),
        };

        let trend_cell = if s.sparkline_points.is_empty() {
            format!("{dim}—{reset}", dim = style.dim, reset = style.reset)
        } else {
            let spark = glyphs::sparkline(&s.sparkline_points, unicode);
            let arrow = glyphs::trend_arrow(&s.sparkline_points, unicode);
            format!("{} {}", spark, arrow)
        };

        let low_tag = if s.low_sample {
            format!(
                "  {dim}(low sample){reset}",
                dim = style.dim,
                reset = style.reset
            )
        } else {
            String::new()
        };

        out.push_str(&format!(
            "  {key:<kw$}  {reviews:>7}  {fpf:>13.1}  {accept:<22}  {trend:<16}{low}\n",
            key = display_key,
            kw = key_width,
            reviews = s.n_reviews,
            fpf = s.findings_per_file,
            accept = accept_cell,
            trend = trend_cell,
            low = low_tag,
        ));
    }

    // Totals line (dim).
    let total_reviews: u32 = slices.iter().map(|s| s.n_reviews).sum();
    let low_count = slices.iter().filter(|s| s.low_sample).count();
    let low_note = if low_count > 0 {
        format!(" ({} low-sample)", low_count)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "\n  {dim}{} {}  {} reviews{}{reset}\n",
        slices.len(),
        if slices.len() == 1 {
            unit_label_singular(mode)
        } else {
            unit_label_plural(mode)
        },
        total_reviews,
        low_note,
        dim = style.dim,
        reset = style.reset,
    ));

    out
}

fn truncate_key(key: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if key.chars().count() <= width {
        key.to_string()
    } else if width == 1 {
        // Can't fit ellipsis; just take the first char so layout stays aligned.
        key.chars().take(1).collect()
    } else {
        let mut s: String = key.chars().take(width - 1).collect();
        s.push('.');
        s
    }
}

fn color_for_accept(rate: f64, style: &Style) -> &str {
    if rate >= 0.70 {
        style.green
    } else if rate < 0.40 {
        style.red
    } else {
        ""
    }
}

fn unit_label_singular(mode: &str) -> &'static str {
    match mode {
        "by-caller" => "caller",
        "by-version" => "version",
        "rolling" => "window",
        _ => "repo",
    }
}

fn unit_label_plural(mode: &str) -> &'static str {
    match mode {
        "by-caller" => "callers",
        "by-version" => "versions",
        "rolling" => "windows",
        _ => "repos",
    }
}

/// Compact one-line dimensional summary (LLM-targeted, no glyphs per DESIGN.md §2).
pub fn format_dimension_compact(mode: &str, slices: &[DimensionSlice]) -> String {
    let mut parts = Vec::with_capacity(slices.len() + 1);
    let mut low_count = 0usize;
    for s in slices {
        if s.low_sample {
            low_count += 1;
            continue;
        }
        let acc = s
            .accept_rate
            .map(|r| format!(" acc{}", (r * 100.0).round() as i64))
            .unwrap_or_default();
        parts.push(format!(
            "{}(n{} fpf{:.1}{})",
            s.key, s.n_reviews, s.findings_per_file, acc,
        ));
    }
    let low_suffix = if low_count > 0 {
        format!(" +{} low-sample", low_count)
    } else {
        String::new()
    };
    format!("{}: {}{}", mode, parts.join(" "), low_suffix)
}

pub fn format_compact(report: &StatsReport) -> String {
    let mut parts = vec![
        format!("feedback:{}", report.feedback_count),
        format!("precision:{}", formatting::format_pct(report.precision)),
        format!("tp:{}", report.tp),
        format!("fp:{}", report.fp),
    ];

    if !report.precision_trend.is_empty() {
        let trend: Vec<String> = report
            .precision_trend
            .iter()
            .map(|w| formatting::format_pct(w.precision))
            .collect();
        parts.push(format!("trend:{}", trend.join(">")));
    }

    parts.push(format!("reviews_7d:{}", report.reviews_7d));
    parts.push(format!(
        "findings_per_review:{:.1}",
        report.findings_per_review
    ));

    if report.tokens_in_7d > 0 {
        parts.push(format!(
            "tokens_in:{}",
            formatting::format_count(report.tokens_in_7d)
        ));
        parts.push(format!(
            "tokens_out:{}",
            formatting::format_count(report.tokens_out_7d)
        ));
    }
    if !report.cost_7d.is_empty() {
        parts.push(format!(
            "cost:{}{}",
            formatting::format_cost(report.cost_7d.usd),
            if report.cost_7d.caveats().is_empty() {
                "@estimate"
            } else {
                "@partial-estimate"
            }
        ));
        if !report.cost_7d.unpriced.is_empty() {
            let names = report.cost_7d.unpriced_names().join(",").replace(' ', "");
            parts.push(format!("unpriced:{names}"));
        }
    }
    // From the review log, not telemetry, so not gated on `tokens_in_7d`.
    if report.tokens_cache_read_7d > 0 {
        parts.push(format!(
            "tokens_cached:{}",
            formatting::format_count(report.tokens_cache_read_7d)
        ));
    }

    parts.push(format!(
        "linkage:{}",
        formatting::format_pct(report.linkage_rate)
    ));
    parts.push(format!(
        "capture:{}",
        formatting::format_pct(report.capture_rate)
    ));

    if !report.external_overlap.per_agent.is_empty() {
        let agent_parts: Vec<String> = report
            .external_overlap
            .per_agent
            .iter()
            .map(|a| format!("{}:{}/{}", a.agent, a.agree, a.overlap))
            .collect();
        parts.push(format!("external:{}", agent_parts.join(",")));
    }
    if !report.found_by.is_empty() {
        // reviewer:tp/partial/fp/wontfix
        let found: Vec<String> = report
            .found_by
            .iter()
            .map(|(who, [tp, partial, fp, wontfix])| format!("{who}:{tp}/{partial}/{fp}/{wontfix}"))
            .collect();
        parts.push(format!("found_by:{}", found.join(",")));
    }

    // #491: only non-zero counters, so the compact line stays short on
    // clean runs but a failure spike is impossible to miss.
    let c = &report.counters;
    for (name, value) in [
        ("context7_resolved", c.context7_resolved),
        ("context7_resolve_failed", c.context7_resolve_failed),
        ("context7_query_failed", c.context7_query_failed),
        ("context7_skipped_popular", c.context7_skipped_popular),
        (
            "context7_sections_off_library",
            c.context7_sections_off_library,
        ),
        ("judge_calls", c.judge_calls),
        ("judge_approved", c.judge_approved),
        ("judge_rejected", c.judge_rejected),
        ("judge_uncertain", c.judge_uncertain),
        ("judge_skipped", c.judge_skipped),
        ("judge_cache_hits", c.judge_cache_hits),
        ("avg_duration_ms", c.avg_duration_ms),
    ] {
        if value > 0 {
            parts.push(format!("{name}:{value}"));
        }
    }
    if let Some(rate) = c.fp_kind_utilization_rate {
        parts.push(format!("fp_kind_tagged:{}", formatting::format_pct(rate)));
    }

    if !report.precision_trend_per_finding.is_empty() {
        let pf: Vec<String> = report
            .precision_trend_per_finding
            .iter()
            .map(|w| formatting::format_pct(w.precision))
            .collect();
        parts.push(format!("per-finding:{}", pf.join(">")));
    }

    format!("{}\n", parts.join(" "))
}

/// Render a context-dimension table (--by-source / --by-reviewed-repo / --misleading)
/// using the same semigraphics conventions as `format_dimension_table`.
pub fn format_context_dimension_table(
    mode: &str,
    slices: &[ContextDimensionSlice],
    style: &Style,
    unicode: bool,
) -> String {
    let mut out = String::new();
    let key_header = match mode {
        "by-source" => "Source",
        "by-reviewed-repo" => "Repo",
        "misleading" => "Cause",
        _ => "Key",
    };

    out.push_str(&format!(
        "{bold}~ Stats: {mode}{reset}\n\n",
        bold = style.bold,
        reset = style.reset,
        mode = mode,
    ));

    if slices.is_empty() {
        out.push_str("  (no data)\n");
        return out;
    }

    let key_width = 20usize;
    out.push_str(&format!(
        "  {bold}{key:<kw$}  {:>7}  {:>9}  {:>9}  {:>10}  {:>10}  {:<16}{reset}\n",
        "Reviews",
        "AvgChunks",
        "AvgTokens",
        "ErrRate",
        "AdaptRate",
        "Trend",
        bold = style.bold,
        reset = style.reset,
        key = key_header,
        kw = key_width,
    ));

    for s in slices {
        let display_key = truncate_key(&s.key, key_width);

        let err_cell = rate_cell(s.retriever_error_rate, style, unicode);
        let adapt_cell = rate_cell(s.adaptive_threshold_rate, style, unicode);

        let trend_cell = if s.sparkline_points.is_empty() {
            format!("{dim}—{reset}", dim = style.dim, reset = style.reset)
        } else {
            let spark = glyphs::sparkline(&s.sparkline_points, unicode);
            let arrow = glyphs::trend_arrow(&s.sparkline_points, unicode);
            format!("{} {}", spark, arrow)
        };

        let low_tag = if s.low_sample {
            format!(
                "  {dim}(low sample){reset}",
                dim = style.dim,
                reset = style.reset
            )
        } else {
            String::new()
        };

        out.push_str(&format!(
            "  {key:<kw$}  {reviews:>7}  {chunks:>9.2}  {tokens:>9.1}  {err:<10}  {adapt:<10}  {trend:<16}{low}\n",
            key = display_key,
            kw = key_width,
            reviews = s.n_reviews,
            chunks = s.avg_injected_chunk_count,
            tokens = s.avg_injected_tokens,
            err = err_cell,
            adapt = adapt_cell,
            trend = trend_cell,
            low = low_tag,
        ));
    }

    let total_reviews: u32 = slices.iter().map(|s| s.n_reviews).sum();
    let low_count = slices.iter().filter(|s| s.low_sample).count();
    let low_note = if low_count > 0 {
        format!(" ({} low-sample)", low_count)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "\n  {dim}{} rows  {} reviews{}{reset}\n",
        slices.len(),
        total_reviews,
        low_note,
        dim = style.dim,
        reset = style.reset,
    ));

    out
}

fn rate_cell(rate: f64, style: &Style, unicode: bool) -> String {
    let bar = glyphs::hbar(rate * 100.0, 100.0, unicode);
    let pct = format!("{:>3}%", (rate * 100.0).round() as i64);
    format!("{}{bar} {}{reset}", "", pct, bar = bar, reset = style.reset)
}

/// Compact one-line summary for context dimensions (LLM-targeted, no glyphs).
pub fn format_context_dimension_compact(mode: &str, slices: &[ContextDimensionSlice]) -> String {
    let mut parts = Vec::with_capacity(slices.len() + 1);
    let mut low_count = 0usize;
    for s in slices {
        if s.low_sample {
            low_count += 1;
            continue;
        }
        parts.push(format!(
            "{}(n{} ch{:.1} tk{:.0} err{} adp{})",
            s.key,
            s.n_reviews,
            s.avg_injected_chunk_count,
            s.avg_injected_tokens,
            (s.retriever_error_rate * 100.0).round() as i64,
            (s.adaptive_threshold_rate * 100.0).round() as i64,
        ));
    }
    let low_suffix = if low_count > 0 {
        format!(" +{} low-sample", low_count)
    } else {
        String::new()
    };
    format!("{}: {}{}", mode, parts.join(" "), low_suffix)
}

pub fn format_json(report: &StatsReport) -> anyhow::Result<String> {
    let json = serde_json::json!({
        "feedback_count": report.feedback_count,
        "precision": report.precision,
        "tp": report.tp,
        "fp": report.fp,
        "partial": report.partial,
        "wontfix": report.wontfix,
        "precision_trend": report.precision_trend.iter().map(|w| {
            serde_json::json!({
                "week_start": w.week_start.to_rfc3339(),
                "precision": w.precision,
                "count": w.count,
            })
        }).collect::<Vec<_>>(),
        "reviews_7d": report.reviews_7d,
        "findings_per_review": report.findings_per_review,
        "suppression_rate": report.suppression_rate,
        "tokens_in_7d": report.tokens_in_7d,
        "tokens_out_7d": report.tokens_out_7d,
        "tokens_cache_read_7d": report.tokens_cache_read_7d,
        "cost_7d": report.cost_7d.usd,
        "cost_7d_basis": "per-model-served-tier",
        "cost_7d_unpriced_models": report.cost_7d.unpriced,
        "cost_7d_reviews_before_breakdown": report.cost_7d.reviews_before_breakdown,
        "cost_7d_calls_without_usage": report.cost_7d.calls_without_usage,
        "cost_7d_calls_tier_unreported": report.cost_7d.calls_tier_unreported,
        "tokens_per_finding": report.tokens_per_finding,
        "model": report.model,
        "top_repos": report.top_repos,
        "top_callers": report.top_callers,
        "rolling_windows": report.rolling_windows,
        "linkage_rate": report.linkage_rate,
        "linkage_linked": report.linkage_linked,
        "linkage_unlinked": report.linkage_unlinked,
        "capture_rate": report.capture_rate,
        "capture_labeled": report.capture_labeled,
        "capture_total": report.capture_total,
        "headline_trend_uses_finding_id": report.headline_trend_uses_finding_id,
        "external_overlap": {
            "agents": report.external_overlap.per_agent.iter().map(|a| {
                serde_json::json!({
                    "agent": a.agent,
                    "findings": a.findings,
                    "overlap": a.overlap,
                    "agree": a.agree,
                    "agreement_rate": a.agreement_rate(),
                })
            }).collect::<Vec<_>>()
        },
        "found_by": report.found_by.iter().map(|(who, [tp, partial, fp, wontfix])| {
            serde_json::json!({"reviewer": who, "tp": tp, "partial": partial, "fp": fp, "wontfix": wontfix})
        }).collect::<Vec<_>>(),
        "counters": report.counters,
        "precision_trend_per_finding": report.precision_trend_per_finding.iter().map(|w| {
            serde_json::json!({
                "week_start": w.week_start.to_rfc3339(),
                "precision": w.precision,
                "count": w.count,
            })
        }).collect::<Vec<_>>(),
    });
    Ok(serde_json::to_string_pretty(&json)?)
}

/// #491: `stats --skills` -- per-axis rollup of `skill_invocations.jsonl`.
///
/// `read` carries the reader's own health: a corrupt audit log that silently
/// returns fewer rows is the same bug one level down, so parse errors are
/// printed even when every row aggregates cleanly.
pub fn format_skill_table(
    rows: &[dimensions::SkillAuditRow],
    read: &crate::skill_audit::AuditReadStats,
    style: &Style,
    unicode: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{bold}~ Stats: skills{reset}\n\n",
        bold = style.bold,
        reset = style.reset,
    ));
    out.push_str(&format!(
        "  Rows: {} parsed, {} parse errors\n\n",
        read.parsed_ok, read.parse_errors,
    ));

    if rows.is_empty() {
        out.push_str("  (no skill invocations recorded)\n");
        return out;
    }

    let name_width = rows
        .iter()
        .map(|r| r.skill.chars().count())
        .max()
        .unwrap_or(5)
        .clamp(5, 30);
    let max_findings = rows.iter().map(|r| r.findings_emitted).max().unwrap_or(0);

    out.push_str(&format!(
        "  {bold}{:<nw$}  {:>5}  {:>8}  {:>5}  {:>6}  {:>7}  {:>6}{reset}\n",
        "Skill",
        "Runs",
        "Findings",
        "Zero%",
        "Streak",
        "Clamped",
        "Errors",
        bold = style.bold,
        reset = style.reset,
        nw = name_width,
    ));

    for r in rows {
        let bar = glyphs::hbar(
            r.findings_emitted as f64,
            max_findings.max(1) as f64,
            unicode,
        );
        out.push_str(&format!(
            "  {:<nw$}  {:>5}  {:>8}  {:>4}%  {:>6}  {:>7}  {:>6}  {}{}\n",
            truncate_key(&r.skill, name_width),
            r.runs,
            r.findings_emitted,
            (r.zero_finding_rate() * 100.0).round() as u32,
            r.zero_streak,
            r.findings_clamped,
            r.errors,
            bar,
            if r.low_sample { " *" } else { "" },
            nw = name_width,
        ));
    }

    // The loud part. A skill that has gone quiet is the failure this view
    // exists to catch -- it must not be something you have to notice in a
    // column of numbers.
    for r in rows
        .iter()
        .filter(|r| r.zero_streak >= dimensions::MIN_SAMPLE)
    {
        out.push_str(&format!(
            "\n  warning: {} emitted zero findings across its last {} run(s)\n",
            r.skill, r.zero_streak,
        ));
    }

    let parse_errors = merge_histograms(rows.iter().map(|r| &r.parse_error_classes));
    if !parse_errors.is_empty() {
        out.push_str(&format!(
            "\n  Parse errors: {}\n",
            join_histogram(&parse_errors)
        ));
    }
    let failures = merge_histograms(rows.iter().map(|r| &r.failure_reasons));
    if !failures.is_empty() {
        out.push_str(&format!("  Failures: {}\n", join_histogram(&failures)));
    }
    let fallbacks: u32 = rows.iter().map(|r| r.model_fallbacks).sum();
    if fallbacks > 0 {
        out.push_str(&format!("  Model fallbacks: {fallbacks}\n"));
    }
    // Shown only when something other than the mode default chose the axes
    // (`--axes`, or a `.quorum/review.toml` scope), so plain runs stay quiet.
    let sources = merge_histograms(rows.iter().map(|r| &r.selection_sources));
    if sources.keys().any(|k| k != "mode_macro") {
        out.push_str(&format!(
            "  Axes selected by: {}\n",
            join_histogram(&sources)
        ));
    }

    if rows.iter().any(|r| r.low_sample) {
        out.push_str(&format!(
            "\n  * = low sample (<{} runs)\n",
            dimensions::MIN_SAMPLE
        ));
    }
    out
}

/// #491: `stats --integrator` -- decision-kind rollup of
/// `integrator_decisions.jsonl`, with the severity-transition histogram that
/// would have shown the v0.28.0 severity collapse the week it shipped.
pub fn format_integrator_table(
    rows: &[dimensions::IntegratorAuditRow],
    transitions: &std::collections::BTreeMap<String, u32>,
    read: &crate::skill_audit::AuditReadStats,
    style: &Style,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{bold}~ Stats: integrator{reset}\n\n",
        bold = style.bold,
        reset = style.reset,
    ));
    out.push_str(&format!(
        "  Rows: {} parsed, {} parse errors\n\n",
        read.parsed_ok, read.parse_errors,
    ));

    if rows.is_empty() {
        out.push_str("  (no integrator decisions recorded)\n");
        return out;
    }

    out.push_str(&format!(
        "  {bold}{:<14}  {:>6}  {:>6}  {:>10}  {:>12}{reset}\n",
        "Decision",
        "Count",
        "Share",
        "Avg conf",
        "Sev changed",
        bold = style.bold,
        reset = style.reset,
    ));
    for r in rows {
        out.push_str(&format!(
            "  {:<14}  {:>6}  {:>5}%  {:>10}  {:>12}{}\n",
            r.decision,
            r.count,
            (r.share * 100.0).round() as u32,
            r.avg_output_confidence
                .map(|c| format!("{c:.2}"))
                .unwrap_or_else(|| "-".to_owned()),
            r.severity_changed,
            if r.low_sample { " *" } else { "" },
        ));
    }

    if !transitions.is_empty() {
        out.push_str(&format!(
            "\n  Severity transitions: {}\n",
            join_histogram(transitions)
        ));
    }

    // Loud cases. A run where the integrator ate everything, or downgraded
    // most of what it saw, is the shape both prior incidents took.
    let total: u32 = rows.iter().map(|r| r.count).sum();
    if total >= dimensions::MIN_SAMPLE {
        if let Some(sup) = rows.iter().find(|r| r.decision == "suppressed")
            && sup.count == total
        {
            out.push_str(&format!(
                "\n  warning: the integrator suppressed all {total} decision(s) -- \
                 no finding reached output\n"
            ));
        }
        let changed: u32 = rows.iter().map(|r| r.severity_changed).sum();
        if changed * 2 > total {
            out.push_str(&format!(
                "\n  warning: {changed} of {total} decision(s) changed severity -- \
                 check for a clamp regression\n"
            ));
        }
    }

    let reasons = merge_histograms(rows.iter().map(|r| &r.reasons));
    if !reasons.is_empty() {
        let mut top: Vec<_> = reasons.iter().collect();
        top.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rendered: Vec<String> = top
            .iter()
            .take(5)
            .map(|(k, v)| format!("{k} {v}"))
            .collect();
        out.push_str(&format!("\n  Top reasons: {}\n", rendered.join(", ")));
    }

    if rows.iter().any(|r| r.low_sample) {
        out.push_str(&format!(
            "\n  * = low sample (<{} decisions)\n",
            dimensions::MIN_SAMPLE
        ));
    }
    out
}

/// Single-line `--integrator` output, including the severity-transition
/// histogram when any clamp fired.
pub fn format_integrator_compact(
    rows: &[dimensions::IntegratorAuditRow],
    transitions: &std::collections::BTreeMap<String, u32>,
    read: &crate::skill_audit::AuditReadStats,
) -> String {
    if rows.is_empty() {
        return format!("integrator: (no data) parse_errors:{}", read.parse_errors);
    }
    let parts: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{}={},sev_changed={}",
                r.decision, r.count, r.severity_changed
            )
        })
        .collect();
    let mut line = format!(
        "integrator: {} | parsed:{} parse_errors:{}",
        parts.join(" | "),
        read.parsed_ok,
        read.parse_errors
    );
    if !transitions.is_empty() {
        line.push_str(&format!(" | transitions:{}", join_histogram(transitions)));
    }
    line
}

/// Sum a set of per-row histograms into one, for the table footers.
fn merge_histograms<'a>(
    maps: impl Iterator<Item = &'a std::collections::BTreeMap<String, u32>>,
) -> std::collections::BTreeMap<String, u32> {
    let mut merged = std::collections::BTreeMap::new();
    for m in maps {
        for (k, v) in m {
            *merged.entry(k.clone()).or_insert(0) += v;
        }
    }
    merged
}

/// Render a histogram as `key count, key count` in key order.
fn join_histogram(hist: &std::collections::BTreeMap<String, u32>) -> String {
    hist.iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Single-line `--skills` output for LLM/CI consumption. Carries the same
/// blackout signal (`zero_streak`) as the table.
pub fn format_skill_compact(
    rows: &[dimensions::SkillAuditRow],
    read: &crate::skill_audit::AuditReadStats,
) -> String {
    if rows.is_empty() {
        return format!("skills: (no data) parse_errors:{}", read.parse_errors);
    }
    let parts: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{}:runs={},findings={},zero_streak={},errors={}",
                r.skill, r.runs, r.findings_emitted, r.zero_streak, r.errors
            )
        })
        .collect();
    format!(
        "skills: {} | parsed:{} parse_errors:{}",
        parts.join(" | "),
        read.parsed_ok,
        read.parse_errors
    )
}

pub fn format_file_hotspots(rows: &[FileHotspotRow], style: &Style, unicode: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{bold}~ Stats: by-file{reset}\n\n",
        bold = style.bold,
        reset = style.reset,
    ));

    if rows.is_empty() {
        out.push_str("  (no file hotspot data)\n");
        return out;
    }

    let path_width = rows
        .iter()
        .map(|r| r.file_path.chars().count())
        .max()
        .unwrap_or(4)
        .clamp(4, 40);

    out.push_str(&format!(
        "  {bold}{:<pw$}  {:>4}  {:>4}  {:>7}  {:>7}  {:>5}  {:<10}{reset}\n",
        "File",
        "TPs",
        "FPs",
        "Wontfix",
        "Partial",
        "Total",
        "Last seen",
        bold = style.bold,
        reset = style.reset,
        pw = path_width,
    ));

    for r in rows {
        let char_len = r.file_path.chars().count();
        let display_path = if char_len > path_width {
            let tail_len = path_width.saturating_sub(2);
            let tail: String = r
                .file_path
                .chars()
                .rev()
                .take(tail_len)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("..{}", tail)
        } else {
            r.file_path.clone()
        };
        let bar = glyphs::hbar(r.tp_count as f64, rows[0].tp_count.max(1) as f64, unicode);
        let date = r.last_seen.format("%Y-%m-%d").to_string();
        out.push_str(&format!(
            "  {:<pw$}  {:>4}  {:>4}  {:>7}  {:>7}  {:>5}  {}  {}\n",
            display_path,
            r.tp_count,
            r.fp_count,
            r.wontfix_count,
            r.partial_count,
            r.total,
            date,
            bar,
            pw = path_width,
        ));
    }
    out
}

pub fn format_file_hotspots_compact(rows: &[FileHotspotRow]) -> String {
    if rows.is_empty() {
        return "by-file: (no data)".to_string();
    }
    let parts: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{}:tp={},fp={},total={}",
                r.file_path, r.tp_count, r.fp_count, r.total
            )
        })
        .collect();
    format!("by-file: {}", parts.join(" | "))
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::TempDir;

    fn make_review_log(
        dir: &TempDir,
        records: &[crate::review_log::ReviewRecord],
    ) -> crate::review_log::ReviewLog {
        let log = crate::review_log::ReviewLog::new(dir.path().join("reviews.jsonl"));
        for r in records {
            log.record(r).unwrap();
        }
        log
    }

    fn rec(repo: &str, caller: &str, findings: u32) -> crate::review_log::ReviewRecord {
        use crate::review_log::{Flags, ReviewRecord, SeverityCounts};
        ReviewRecord {
            run_id: ReviewRecord::new_ulid(),
            timestamp: chrono::Utc::now(),
            quorum_version: "test".into(),
            repo: Some(repo.into()),
            invoked_from: caller.into(),
            model: "gpt-5.4".into(),
            files_reviewed: 1,
            lines_added: None,
            lines_removed: None,
            findings_by_severity: SeverityCounts {
                critical: 0,
                high: findings,
                medium: 0,
                low: 0,
                info: 0,
            },
            suppressed_by_rule: Default::default(),
            tokens_in: 0,
            tokens_out: 0,
            tokens_cache_read: 0,
            duration_ms: 100,
            flags: Flags {
                deep: false,
                parallel_n: 1,
                ensemble: false,
            },
            mode: None,
            context: Default::default(),
            finding_ids: Vec::new(),
            usage: Vec::new(),
            outcome: None,
        }
    }

    // ─── #491: failure counters surfaced in stats ───

    /// All-zero telemetry entry; tests set the one or two fields they care
    /// about. Mirrors what `run_review` writes for a clean, judge-less run.
    fn tentry() -> crate::telemetry::TelemetryEntry {
        crate::telemetry::TelemetryEntry {
            ts: chrono::Utc::now(),
            files: vec!["src/main.rs".into()],
            findings: std::collections::HashMap::from([("high".to_string(), 1usize)]),
            model: "gpt-5.6".into(),
            tokens_in: 100,
            tokens_out: 50,
            duration_ms: 0,
            suppressed: 0,
            context7_resolved: 0,
            context7_resolve_failed: 0,
            context7_query_failed: 0,
            context7_skipped_popular: 0,
            fp_kind_utilization_rate: None,
            judge_calls: 0,
            judge_approved: 0,
            judge_rejected: 0,
            judge_uncertain: 0,
            judge_skipped: 0,
            judge_cache_hits: 0,
            judge_latency_ms: 0,
            context7_sections_off_library: 0,
        }
    }

    fn report_from(entries: &[crate::telemetry::TelemetryEntry]) -> (TempDir, StatsReport) {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        for e in entries {
            tl.record(e).unwrap();
        }
        let rl = make_review_log(&dir, &[]);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        (dir, report)
    }

    #[test]
    fn context7_failures_are_surfaced() {
        // The bug in #491: a review where every Context7 search failed reads
        // identically to one where all succeeded.
        let mut a = tentry();
        a.context7_resolved = 4;
        a.context7_resolve_failed = 3;
        let mut b = tentry();
        b.context7_query_failed = 1;
        b.context7_skipped_popular = 2;

        let (_dir, report) = report_from(&[a, b]);
        assert_eq!(report.counters.context7_resolved, 4);
        assert_eq!(report.counters.context7_resolve_failed, 3);
        assert_eq!(report.counters.context7_query_failed, 1);
        assert_eq!(report.counters.context7_skipped_popular, 2);

        let out = format_human(&report, &Style::plain());
        assert!(out.contains("Context7"), "expected Context7 block: {out}");
        assert!(
            out.contains("No docs: 3"),
            "expected searches without docs: {out}"
        );
        assert!(out.contains("Failed: 1"), "expected failed searches: {out}");
    }

    #[test]
    fn context7_block_hidden_when_all_counters_zero() {
        // Follows the `suppressed` precedent: quiet runs stay quiet.
        let (_dir, report) = report_from(&[tentry()]);
        let out = format_human(&report, &Style::plain());
        assert!(
            !out.contains("Context7"),
            "clean run should not print a Context7 block: {out}"
        );
    }

    #[test]
    fn judge_counters_are_surfaced() {
        let mut a = tentry();
        a.judge_calls = 10;
        a.judge_approved = 6;
        a.judge_rejected = 3;
        a.judge_uncertain = 1;
        a.judge_skipped = 2;
        a.judge_cache_hits = 4;
        a.judge_latency_ms = 2000;

        let (_dir, report) = report_from(&[a]);
        assert_eq!(report.counters.judge_calls, 10);
        assert_eq!(report.counters.judge_rejected, 3);

        let out = format_human(&report, &Style::plain());
        assert!(out.contains("Judge"), "expected Judge block: {out}");
        assert!(out.contains("Rejected: 3"), "expected rejections: {out}");
        assert!(out.contains("Uncertain: 1"), "expected uncertain: {out}");
    }

    #[test]
    fn judge_block_hidden_when_judge_never_ran() {
        let (_dir, report) = report_from(&[tentry()]);
        let out = format_human(&report, &Style::plain());
        assert!(
            !out.contains("Judge"),
            "judge-less run should not print a Judge block: {out}"
        );
    }

    #[test]
    fn fp_kind_utilization_is_surfaced_when_present() {
        // CLAUDE.md documented this as reported for months while nothing
        // read it (#491). It is averaged over entries that carry it.
        let mut a = tentry();
        a.fp_kind_utilization_rate = Some(0.5);
        let mut b = tentry();
        b.fp_kind_utilization_rate = Some(1.0);

        let (_dir, report) = report_from(&[a, b]);
        assert_eq!(report.counters.fp_kind_utilization_rate, Some(0.75));
        let out = format_human(&report, &Style::plain());
        assert!(
            out.contains("FP kinds tagged"),
            "expected fp_kind utilization line: {out}"
        );
    }

    #[test]
    fn fp_kind_utilization_absent_when_untagged() {
        let (_dir, report) = report_from(&[tentry()]);
        assert_eq!(report.counters.fp_kind_utilization_rate, None);
        assert!(!format_human(&report, &Style::plain()).contains("FP kinds tagged"));
    }

    #[test]
    fn avg_duration_is_surfaced() {
        let mut a = tentry();
        a.duration_ms = 4000;
        let mut b = tentry();
        b.duration_ms = 2000;
        let (_dir, report) = report_from(&[a, b]);
        assert_eq!(report.counters.avg_duration_ms, 3000);
        let out = format_human(&report, &Style::plain());
        assert!(out.contains("Avg duration"), "expected duration: {out}");
    }

    #[test]
    fn counters_appear_in_json_and_compact() {
        let mut a = tentry();
        a.context7_resolve_failed = 2;
        a.judge_rejected = 1;
        let (_dir, report) = report_from(&[a]);

        let json: serde_json::Value = serde_json::from_str(&format_json(&report).unwrap()).unwrap();
        assert_eq!(json["counters"]["context7_resolve_failed"], 2);
        assert_eq!(json["counters"]["judge_rejected"], 1);

        let compact = format_compact(&report);
        assert!(
            compact.contains("context7_resolve_failed:2"),
            "compact should carry non-zero counters: {compact}"
        );
        assert!(
            !compact.contains("judge_uncertain"),
            "compact should omit zero counters: {compact}"
        );
    }

    // ─── #491: --skills human rendering ───

    fn skill_row(skill: &str, runs: u32, findings: u64, streak: u32) -> dimensions::SkillAuditRow {
        dimensions::SkillAuditRow {
            skill: skill.into(),
            runs,
            findings_emitted: findings,
            zero_finding_runs: streak,
            zero_streak: streak,
            findings_clamped: 0,
            errors: 0,
            model_fallbacks: 0,
            avg_duration_ms: 1000,
            tokens_in: 0,
            tokens_out: 0,
            parse_error_classes: Default::default(),
            selection_sources: Default::default(),
            failure_reasons: Default::default(),
            low_sample: runs < dimensions::MIN_SAMPLE,
        }
    }

    #[test]
    fn skill_table_shouts_about_a_zero_finding_streak() {
        let mut row = skill_row("axis", 440, 0, 440);
        row.parse_error_classes.insert("wrong_schema".into(), 213);
        let read = crate::skill_audit::AuditReadStats {
            total_lines: 440,
            parsed_ok: 440,
            parse_errors: 0,
        };
        let out = format_skill_table(&[row], &read, &Style::plain(), false);
        assert!(
            out.contains("warning: axis emitted zero findings across its last 440 run(s)"),
            "a blackout must be loud, not a column of zeros: {out}"
        );
        assert!(
            out.contains("wrong_schema 213"),
            "parse error classes belong in the view: {out}"
        );
    }

    /// #632: the table says how axes were selected only when something
    /// other than the mode default chose them.
    #[test]
    fn skill_table_reports_selection_sources_only_when_not_all_default() {
        let read = crate::skill_audit::AuditReadStats {
            total_lines: 10,
            parsed_ok: 10,
            parse_errors: 0,
        };
        let mut plain = skill_row("correctness", 10, 5, 0);
        plain.selection_sources.insert("mode_macro".into(), 10);
        let out = format_skill_table(&[plain.clone()], &read, &Style::plain(), false);
        assert!(!out.contains("Axes selected by"), "{out}");

        plain.selection_sources.insert("repo_scope".into(), 3);
        let out = format_skill_table(&[plain], &read, &Style::plain(), false);
        assert!(
            out.contains("Axes selected by:") && out.contains("repo_scope"),
            "{out}"
        );
    }

    #[test]
    fn skill_table_stays_quiet_for_healthy_skills() {
        let read = crate::skill_audit::AuditReadStats {
            total_lines: 10,
            parsed_ok: 10,
            parse_errors: 0,
        };
        let out = format_skill_table(
            &[skill_row("security", 10, 25, 0)],
            &read,
            &Style::plain(),
            false,
        );
        assert!(!out.contains("warning:"), "no warning expected: {out}");
        assert!(out.contains("Rows: 10 parsed, 0 parse errors"), "{out}");
    }

    /// #772: the "Dropped" column summed a count that every writer set to 0,
    /// so it could only ever print 0. It is gone from the table.
    #[test]
    fn skill_table_has_no_dropped_column() {
        let read = crate::skill_audit::AuditReadStats {
            total_lines: 10,
            parsed_ok: 10,
            parse_errors: 0,
        };
        let out = format_skill_table(
            &[skill_row("security", 10, 25, 0)],
            &read,
            &Style::plain(),
            false,
        );
        assert!(out.contains("Clamped"), "header expected: {out}");
        assert!(!out.contains("Dropped"), "dead column still shown: {out}");
    }

    #[test]
    fn skill_table_reports_parse_errors_on_an_empty_read() {
        // A corrupt log that parses to zero rows must not look like an
        // idle install.
        let read = crate::skill_audit::AuditReadStats {
            total_lines: 7,
            parsed_ok: 0,
            parse_errors: 7,
        };
        let out = format_skill_table(&[], &read, &Style::plain(), false);
        assert!(out.contains("0 parsed, 7 parse errors"), "{out}");
        assert!(out.contains("(no skill invocations recorded)"), "{out}");
    }

    // ─── #491 T4: --integrator human rendering ───

    fn int_row(
        decision: &str,
        count: u32,
        share: f64,
        severity_changed: u32,
    ) -> dimensions::IntegratorAuditRow {
        dimensions::IntegratorAuditRow {
            decision: decision.into(),
            count,
            share,
            avg_output_confidence: Some(0.7),
            severity_changed,
            reasons: Default::default(),
            low_sample: count < dimensions::MIN_SAMPLE,
        }
    }

    fn read_stats(n: usize) -> crate::skill_audit::AuditReadStats {
        crate::skill_audit::AuditReadStats {
            total_lines: n,
            parsed_ok: n,
            parse_errors: 0,
        }
    }

    #[test]
    fn integrator_table_warns_when_everything_is_suppressed() {
        let rows = vec![int_row("suppressed", 20, 1.0, 0)];
        let out =
            format_integrator_table(&rows, &Default::default(), &read_stats(20), &Style::plain());
        assert!(
            out.contains("suppressed all 20 decision(s)"),
            "an integrator that ate every finding must say so: {out}"
        );
    }

    #[test]
    fn integrator_table_warns_on_widespread_severity_clamping() {
        let rows = vec![int_row("merged", 10, 1.0, 8)];
        let transitions = std::collections::BTreeMap::from([("high->medium".to_string(), 8u32)]);
        let out = format_integrator_table(&rows, &transitions, &read_stats(10), &Style::plain());
        assert!(
            out.contains("8 of 10 decision(s) changed severity"),
            "{out}"
        );
        assert!(out.contains("high->medium 8"), "{out}");
    }

    #[test]
    fn integrator_table_stays_quiet_on_healthy_output() {
        let rows = vec![
            int_row("pass_through", 10, 0.8, 0),
            int_row("merged", 2, 0.2, 1),
        ];
        let out =
            format_integrator_table(&rows, &Default::default(), &read_stats(12), &Style::plain());
        assert!(!out.contains("warning:"), "no warning expected: {out}");
    }

    // ─── #491: write-only observability guard ───

    /// Every `TelemetryEntry` field must be either consumed by
    /// `compute_report` or explicitly booked as debt with a reason. This is
    /// the only thing in #491 that stops the *next* write-only counter
    /// rather than clearing the current backlog: adding a field to
    /// `TelemetryEntry` fails this test until someone decides who reads it.
    #[test]
    fn every_telemetry_field_is_consumed_or_allowlisted() {
        use std::collections::BTreeSet;

        // Fully populated: any `Option` left `None` would be hidden by
        // `skip_serializing_if` and silently escape the check.
        let entry = crate::telemetry::TelemetryEntry {
            ts: chrono::Utc::now(),
            files: vec!["src/main.rs".into()],
            findings: std::collections::HashMap::from([("high".to_string(), 1usize)]),
            model: "gpt-5.6".into(),
            tokens_in: 1,
            tokens_out: 1,
            duration_ms: 1,
            suppressed: 1,
            context7_resolved: 1,
            context7_resolve_failed: 1,
            context7_query_failed: 1,
            context7_skipped_popular: 1,
            fp_kind_utilization_rate: Some(0.5),
            judge_calls: 1,
            judge_approved: 1,
            judge_rejected: 1,
            judge_uncertain: 1,
            judge_skipped: 1,
            judge_cache_hits: 1,
            judge_latency_ms: 1,
            context7_sections_off_library: 1,
        };

        let value = serde_json::to_value(&entry).expect("TelemetryEntry serializes");
        let serialized: BTreeSet<String> = value
            .as_object()
            .expect("TelemetryEntry is a JSON object")
            .keys()
            .cloned()
            .collect();

        let mut accounted: BTreeSet<String> = BTreeSet::new();
        for field in TELEMETRY_CONSUMED_FIELDS {
            assert!(
                accounted.insert((*field).to_string()),
                "`{field}` appears twice in TELEMETRY_CONSUMED_FIELDS"
            );
        }
        for (field, reason) in TELEMETRY_WRITE_ONLY_ALLOWLIST {
            assert!(
                !reason.trim().is_empty(),
                "allowlist entry `{field}` needs a one-line reason"
            );
            assert!(
                accounted.insert((*field).to_string()),
                "`{field}` is in both TELEMETRY_CONSUMED_FIELDS and \
                 TELEMETRY_WRITE_ONLY_ALLOWLIST (or listed twice)"
            );
        }

        let unaccounted: Vec<&String> = serialized.difference(&accounted).collect();
        assert!(
            unaccounted.is_empty(),
            "TelemetryEntry field(s) {unaccounted:?} are written but neither \
             consumed by compute_report nor booked as debt. Either surface \
             them (add to TELEMETRY_CONSUMED_FIELDS and read them) or add \
             them to TELEMETRY_WRITE_ONLY_ALLOWLIST with a reason. See #491: \
             instrumentation nothing reads back is indistinguishable from \
             health."
        );

        let stale: Vec<&String> = accounted.difference(&serialized).collect();
        assert!(
            stale.is_empty(),
            "field(s) {stale:?} are listed in TELEMETRY_CONSUMED_FIELDS or \
             TELEMETRY_WRITE_ONLY_ALLOWLIST but no longer exist on \
             TelemetryEntry — remove the stale entries"
        );
    }

    // ─── Stats redesign Task 11: section label normalization ───

    #[test]
    fn format_human_uses_normalized_section_labels() {
        // The redesign explicitly states "(7d)" reads as jargon — replace
        // with "(last 7 days)". Same for "Rolling 50 reviews" which is
        // ambiguous about whether 50 is the window size or the count.
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..6).map(|_| rec("alpha", "claude_code", 2)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let out = format_human(&report, &Style::plain());
        assert!(
            !out.contains("(7d)"),
            "old jargon label '(7d)' should be replaced: {out}"
        );
        assert!(
            out.contains("last 7 days"),
            "expected 'last 7 days' label: {out}"
        );
    }

    // ─── Stats redesign Task 12: --full flag ───

    #[test]
    fn format_human_default_omits_by_caller_and_rolling() {
        // The default dashboard hides the dimensional drill-downs (caller,
        // rolling) — they live behind --full.
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..120).map(|_| rec("alpha", "claude_code", 2)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let out = format_human_with_full(&report, &Style::plain(), false);
        assert!(out.contains("By repo"), "By repo stays in default: {out}");
        assert!(
            !out.contains("By caller"),
            "By caller hides without --full: {out}"
        );
        assert!(
            !out.contains("Rolling"),
            "Rolling hides without --full: {out}"
        );
    }

    #[test]
    fn format_human_full_shows_all_dimensional_views() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..120).map(|_| rec("alpha", "claude_code", 2)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let out = format_human_with_full(&report, &Style::plain(), true);
        assert!(out.contains("By repo"));
        assert!(out.contains("By caller"));
        assert!(out.contains("Rolling"));
    }

    /// #967 review: answers without usage leave every token total at zero, and
    /// the tier in an unpriced name is the provider's own text.
    #[test]
    fn cost_caveats_are_shown_without_tokens_and_without_control_characters() {
        let mut report = make_report_for_trend(vec![], 0, 0, false);
        report.cost_7d.calls_without_usage = 2;
        report.cost_7d.unpriced = ["m (\u{1b}[2Jx)".to_string()].into();
        let human = format_human(&report, &Style::plain());
        let compact = format_compact(&report);
        assert!(human.contains("2 calls reported no usage"), "{human}");
        assert!(compact.contains("cost:$0.00@partial-estimate"), "{compact}");
        assert!(compact.contains("unpriced:m("), "{compact}");
        assert!(!human.contains('\u{1b}') && !compact.contains('\u{1b}'));
    }

    // ─── Stats redesign Task 10: headline trend rendering ───

    fn pw(precision: f64, count: usize) -> analytics::PrecisionWindow {
        analytics::PrecisionWindow {
            week_start: chrono::Utc::now(),
            precision,
            count,
            precision_denom: count,
        }
    }

    fn make_report_for_trend(
        trend_per_finding: Vec<analytics::PrecisionWindow>,
        capture_labeled: usize,
        capture_total: usize,
        uses_finding_id: bool,
    ) -> StatsReport {
        StatsReport {
            feedback_count: 0,
            precision: 0.0,
            tp: 0,
            fp: 0,
            partial: 0,
            wontfix: 0,
            precision_trend: vec![],
            reviews_7d: 0,
            findings_per_review: 0.0,
            suppression_rate: 0.0,
            tokens_in_7d: 0,
            tokens_out_7d: 0,
            tokens_cache_read_7d: 0,
            cost_7d: CostEstimate::default(),
            tokens_per_finding: 0.0,
            model: String::new(),
            top_repos: Vec::new(),
            top_callers: Vec::new(),
            rolling_windows: Vec::new(),
            tier_summary: analytics::TierSummary::default(),
            linkage_rate: 0.0,
            linkage_linked: 0,
            linkage_unlinked: 0,
            capture_rate: if capture_total > 0 {
                capture_labeled as f64 / capture_total as f64
            } else {
                0.0
            },
            capture_labeled,
            capture_total,
            headline_trend_uses_finding_id: uses_finding_id,
            external_overlap: analytics::ExternalOverlap::default(),
            found_by: Vec::new(),
            precision_trend_per_finding: trend_per_finding,
            counters: Default::default(),
        }
    }

    #[test]
    fn headline_trend_renders_arrow_chain_with_ci_on_current_window() {
        // 4-window trend, last window n=145 ≥ 30 → Wilson CI shown.
        let report = make_report_for_trend(
            vec![pw(0.77, 30), pw(0.81, 32), pw(0.78, 90), pw(0.76, 145)],
            212,
            1159,
            true,
        );
        let out = format_headline_trend(&report);
        assert!(out.contains("77 → 81"), "trend chain missing: {out}");
        assert!(out.contains("76%"), "current window pct missing: {out}");
        assert!(out.contains("["), "expected CI bracket: {out}");
        assert!(
            out.contains("n=145"),
            "expected sample-size annotation: {out}"
        );
        assert!(
            out.contains("capture"),
            "capture-rate inline missing: {out}"
        );
    }

    #[test]
    fn headline_trend_replaces_low_n_window_with_n_too_low() {
        let report = make_report_for_trend(
            vec![pw(0.77, 8), pw(0.81, 32), pw(0.78, 90), pw(0.76, 145)],
            10,
            100,
            true,
        );
        let out = format_headline_trend(&report);
        assert!(
            out.contains("n<30") || out.contains("n=8"),
            "low-n window must be marked: {out}"
        );
    }

    #[test]
    fn headline_trend_shows_legacy_banner_when_finding_id_unused() {
        let report = make_report_for_trend(vec![], 0, 0, false);
        let out = format_headline_trend(&report);
        assert!(
            out.contains("entry-level") && out.contains("finding-id"),
            "legacy banner should indicate the fallback: {out}"
        );
    }

    // ─── Stats redesign Task 6: extended StatsReport fields ───

    #[test]
    fn compute_report_populates_linkage_and_capture_metadata() {
        // Empty stores still expose the new fields with safe defaults so
        // callers don't have to None-check or panic on missing data.
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let rl = crate::review_log::ReviewLog::new(dir.path().join("reviews.jsonl"));
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert!(report.linkage_rate >= 0.0 && report.linkage_rate <= 1.0);
        assert_eq!(report.linkage_linked, 0);
        assert_eq!(report.linkage_unlinked, 0);
        assert!(report.capture_rate >= 0.0 && report.capture_rate <= 1.0);
        assert_eq!(report.capture_labeled, 0);
        assert_eq!(report.capture_total, 0);
        assert!(!report.headline_trend_uses_finding_id, "no data → false");
        assert!(report.external_overlap.per_agent.is_empty());
    }

    #[test]
    fn headline_trend_uses_finding_id_flips_on_at_85_percent_linkage() {
        // 17 linked + 3 unlinked = 85% — clears the threshold exactly.
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));

        let mut record = rec("alpha", "tty", 1);
        record.finding_ids = (0..17).map(|i| format!("FID-{i}")).collect();
        let rl = make_review_log(&dir, &[record]);

        for i in 0..17 {
            fb.record(&crate::feedback::FeedbackEntry {
                found_by: None,
                file_path: "x.rs".into(),
                finding_title: "t".into(),
                finding_category: "c".into(),
                verdict: crate::feedback::Verdict::Tp,
                reason: "r".into(),
                model: None,
                timestamp: chrono::Utc::now(),
                provenance: crate::feedback::Provenance::Human,
                fp_kind: None,
                finding_id: Some(format!("FID-{i}")),
                rule_id: None,
                in_diff: None,
                skill_name: None,
                skill_version: None,
                manifest_sha256: None,
            })
            .unwrap();
        }
        for _ in 0..3 {
            fb.record(&crate::feedback::FeedbackEntry {
                found_by: None,
                file_path: "y.rs".into(),
                finding_title: "t".into(),
                finding_category: "c".into(),
                verdict: crate::feedback::Verdict::Fp,
                reason: "r".into(),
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
            })
            .unwrap();
        }
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert!((report.linkage_rate - 0.85).abs() < 1e-9);
        assert!(
            report.headline_trend_uses_finding_id,
            "85% must flip the gate"
        );
    }

    #[test]
    fn compute_report_empty_stores() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let rl = crate::review_log::ReviewLog::new(dir.path().join("reviews.jsonl"));
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert_eq!(report.feedback_count, 0);
        assert_eq!(report.reviews_7d, 0);
        assert!((report.precision - 0.0).abs() < f64::EPSILON);
        assert!(report.top_repos.is_empty());
        assert!(report.top_callers.is_empty());
        assert!(report.rolling_windows.is_empty());
    }

    #[test]
    fn compute_report_populates_top_repos_by_volume() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let mut records = Vec::new();
        for _ in 0..5 {
            records.push(rec("alpha", "tty", 2));
        }
        for _ in 0..3 {
            records.push(rec("beta", "tty", 1));
        }
        for _ in 0..1 {
            records.push(rec("gamma", "tty", 1));
        }
        for _ in 0..2 {
            records.push(rec("delta", "tty", 1));
        }
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert_eq!(report.top_repos.len(), 3, "should cap at 3");
        assert_eq!(report.top_repos[0].key, "alpha");
        assert_eq!(report.top_repos[1].key, "beta");
        assert_eq!(report.top_repos[2].key, "delta");
    }

    #[test]
    fn compute_report_populates_top_callers_by_volume() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let mut records = Vec::new();
        for _ in 0..4 {
            records.push(rec("r", "claude_code", 2));
        }
        for _ in 0..2 {
            records.push(rec("r", "tty", 1));
        }
        for _ in 0..1 {
            records.push(rec("r", "codex_ci", 1));
        }
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert_eq!(report.top_callers[0].key, "claude_code");
        assert_eq!(report.top_callers[1].key, "tty");
    }

    /// The cached total covers the same 7 days as `tokens_in_7d`: a review
    /// logged before the window is left out.
    #[test]
    fn compute_report_sums_cached_tokens_of_the_last_seven_days_only() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let mut inside = rec("r", "tty", 1);
        inside.tokens_cache_read = 300;
        let mut also_inside = rec("r", "tty", 1);
        also_inside.timestamp = chrono::Utc::now() - chrono::Duration::days(6);
        also_inside.tokens_cache_read = 40;
        let mut outside = rec("r", "tty", 1);
        outside.timestamp = chrono::Utc::now() - chrono::Duration::days(8);
        outside.tokens_cache_read = 5_000;
        let rl = make_review_log(&dir, &[outside, also_inside, inside]);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert_eq!(report.tokens_cache_read_7d, 340);
    }

    /// Human and compact output name the cached share only when the provider
    /// reported one, like the other "emit only when non-zero" blocks.
    #[test]
    fn cached_tokens_are_shown_only_when_non_zero() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let rl = make_review_log(&dir, &[]);
        let mut report = compute_report(&fb, &tl, &rl).unwrap();
        report.tokens_in_7d = 50_000;
        report.tokens_out_7d = 20_000;

        let human = format_human(&report, &Style::plain());
        assert!(human.contains("Tokens: 50.0k in / 20.0k out"), "{human}");
        assert!(!human.contains("cached"), "{human}");
        let compact = format_compact(&report);
        assert!(!compact.contains("tokens_cached"), "{compact}");

        report.tokens_cache_read_7d = 30_000;
        let human = format_human(&report, &Style::plain());
        assert!(
            human.contains("Tokens: 50.0k in (30.0k cached) / 20.0k out"),
            "{human}"
        );
        let compact = format_compact(&report);
        assert!(compact.contains("tokens_cached:30.0k"), "{compact}");
    }

    /// The cached count comes from the review log and the other totals from
    /// telemetry. When the telemetry totals are zero (its write failed) the
    /// cached count is still printed.
    #[test]
    fn cached_tokens_are_shown_when_the_telemetry_totals_are_zero() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let mut logged = rec("r", "tty", 1);
        logged.tokens_cache_read = 300;
        let rl = make_review_log(&dir, &[logged]);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert_eq!((report.tokens_in_7d, report.tokens_cache_read_7d), (0, 300));

        let human = format_human(&report, &Style::plain());
        assert!(
            human.contains("Tokens: 0 in (300 cached) / 0 out"),
            "{human}"
        );
        let compact = format_compact(&report);
        assert!(compact.contains("tokens_cached:300"), "{compact}");
    }

    #[test]
    fn compute_report_populates_rolling_windows() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..120).map(|_| rec("r", "tty", 1)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        assert!(
            !report.rolling_windows.is_empty(),
            "should produce at least one rolling-50 window"
        );
        assert!(report.rolling_windows.len() <= 4);
    }

    #[test]
    fn format_human_default_includes_by_repo_when_data_present() {
        // After Task 12, default omits By caller / Rolling — only By repo
        // is shown by default.
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..6).map(|_| rec("alpha", "claude_code", 2)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let out = format_human(&report, &Style::plain());
        assert!(out.contains("By repo"), "missing repo section: {}", out);
        assert!(out.contains("alpha"));
    }

    #[test]
    fn format_human_minimal_omits_highlights() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..6).map(|_| rec("alpha", "claude_code", 2)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let out = format_human_minimal(&report, &Style::plain());
        assert!(
            !out.contains("By repo"),
            "minimal output should omit repo block: {}",
            out
        );
        assert!(!out.contains("By caller"));
        assert!(out.contains("Feedback Health"), "minimal keeps core blocks");
    }

    #[test]
    fn format_human_omits_highlights_when_no_review_data() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let rl = crate::review_log::ReviewLog::new(dir.path().join("reviews.jsonl"));
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let out = format_human(&report, &Style::plain());
        assert!(!out.contains("By repo"));
        assert!(!out.contains("By caller"));
    }

    #[test]
    fn format_json_exposes_new_highlight_fields() {
        let dir = TempDir::new().unwrap();
        let fb = FeedbackStore::new(dir.path().join("fb.jsonl"));
        let tl = TelemetryStore::new(dir.path().join("tl.jsonl"));
        let records: Vec<_> = (0..6).map(|_| rec("alpha", "claude_code", 2)).collect();
        let rl = make_review_log(&dir, &records);
        let report = compute_report(&fb, &tl, &rl).unwrap();
        let json = format_json(&report).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["top_repos"].is_array());
        assert!(v["top_callers"].is_array());
        assert!(v["rolling_windows"].is_array());
        assert!(v["linkage_rate"].is_f64());
        assert!(v["capture_rate"].is_f64());
        assert!(v["headline_trend_uses_finding_id"].is_boolean());
        assert!(v["external_overlap"]["agents"].is_array());
        assert!(v["precision_trend_per_finding"].is_array());
    }

    #[test]
    fn format_compact_contains_key_metrics() {
        let report = StatsReport {
            feedback_count: 100,
            precision: 0.75,
            tp: 60,
            fp: 20,
            partial: 10,
            wontfix: 10,
            precision_trend: vec![],
            reviews_7d: 5,
            findings_per_review: 3.2,
            suppression_rate: 0.1,
            tokens_in_7d: 0,
            tokens_out_7d: 0,
            tokens_cache_read_7d: 0,
            cost_7d: CostEstimate::default(),
            tokens_per_finding: 0.0,
            model: String::new(),
            top_repos: Vec::new(),
            top_callers: Vec::new(),
            rolling_windows: Vec::new(),
            tier_summary: analytics::TierSummary::default(),
            linkage_rate: 0.0,
            linkage_linked: 0,
            linkage_unlinked: 0,
            capture_rate: 0.0,
            capture_labeled: 0,
            capture_total: 0,
            headline_trend_uses_finding_id: false,
            external_overlap: analytics::ExternalOverlap::default(),
            found_by: Vec::new(),
            precision_trend_per_finding: Vec::new(),
            counters: Default::default(),
        };
        let out = format_compact(&report);
        assert!(out.contains("feedback:100"));
        assert!(out.contains("precision:75%"));
        assert!(out.contains("tp:60"));
        assert!(out.contains("fp:20"));
        assert!(out.contains("reviews_7d:5"));
        assert!(out.contains("linkage:0%"));
        assert!(out.contains("capture:0%"));
    }

    #[test]
    fn format_compact_includes_external_overlap_when_present() {
        let report = StatsReport {
            found_by: Vec::new(),
            feedback_count: 100,
            precision: 0.75,
            tp: 60,
            fp: 20,
            partial: 10,
            wontfix: 10,
            precision_trend: vec![],
            reviews_7d: 5,
            findings_per_review: 3.2,
            suppression_rate: 0.1,
            tokens_in_7d: 0,
            tokens_out_7d: 0,
            tokens_cache_read_7d: 0,
            cost_7d: CostEstimate::default(),
            tokens_per_finding: 0.0,
            model: String::new(),
            top_repos: Vec::new(),
            top_callers: Vec::new(),
            rolling_windows: Vec::new(),
            tier_summary: analytics::TierSummary::default(),
            linkage_rate: 0.92,
            linkage_linked: 46,
            linkage_unlinked: 4,
            capture_rate: 0.6,
            capture_labeled: 3,
            capture_total: 5,
            headline_trend_uses_finding_id: true,
            external_overlap: analytics::ExternalOverlap {
                per_agent: vec![analytics::AgentOverlap {
                    agent: "pal".into(),
                    findings: 10,
                    overlap: 8,
                    agree: 6,
                }],
            },
            precision_trend_per_finding: Vec::new(),
            counters: Default::default(),
        };
        let out = format_compact(&report);
        assert!(out.contains("linkage:92%"));
        assert!(out.contains("capture:60%"));
        assert!(out.contains("external:pal:6/8"));
    }

    #[test]
    fn format_human_contains_sections() {
        let report = StatsReport {
            feedback_count: 2000,
            precision: 0.74,
            tp: 1200,
            fp: 400,
            partial: 200,
            wontfix: 200,
            precision_trend: vec![],
            reviews_7d: 10,
            findings_per_review: 4.5,
            suppression_rate: 0.15,
            tokens_in_7d: 50000,
            tokens_out_7d: 20000,
            tokens_cache_read_7d: 0,
            cost_7d: CostEstimate {
                usd: 1.5,
                ..Default::default()
            },
            tokens_per_finding: 1500.0,
            model: "gpt-5.4".into(),
            top_repos: Vec::new(),
            top_callers: Vec::new(),
            rolling_windows: Vec::new(),
            tier_summary: analytics::TierSummary::default(),
            linkage_rate: 0.0,
            linkage_linked: 0,
            linkage_unlinked: 0,
            capture_rate: 0.0,
            capture_labeled: 0,
            capture_total: 0,
            headline_trend_uses_finding_id: false,
            external_overlap: analytics::ExternalOverlap::default(),
            found_by: Vec::new(),
            precision_trend_per_finding: Vec::new(),
            counters: Default::default(),
        };
        let out = format_human(&report, &Style::plain());
        assert!(out.contains("Feedback Health"));
        assert!(out.contains("Activity (last 7 days)"));
        assert!(out.contains("Spend (last 7 days)"));
        assert!(out.contains("2.0k")); // feedback count
        assert!(out.contains("74%")); // precision
        assert!(out.contains("Cost: $1.50 (estimate)"), "{out}");
    }

    fn slice(key: &str, n: u32, findings: u32, files: u64, low_sample: bool) -> DimensionSlice {
        DimensionSlice {
            key: key.into(),
            n_reviews: n,
            n_findings: findings,
            files_reviewed: 0,
            findings_per_file: if files == 0 {
                0.0
            } else {
                findings as f64 / files as f64
            },
            findings_per_kloc: None,
            accept_rate: None,
            severity_mix: Default::default(),
            suppression_rate: 0.0,
            avg_duration_ms: 0,
            tokens_in: 0,
            tokens_out: 0,
            tokens_cache_read: 0,
            cache_hit_rate: 0.0,
            sparkline_points: vec![],
            low_sample,
        }
    }

    #[test]
    fn dimension_table_has_header_and_keys() {
        let slices = vec![
            slice("alpha", 10, 20, 10, false),
            slice("beta", 3, 6, 3, true),
        ];
        let out = format_dimension_table("by-repo", &slices, &Style::plain(), true);
        assert!(out.contains("Repo"), "by-repo header should use 'Repo'");
        assert!(out.contains("Reviews"));
        assert!(out.contains("Findings/file"));
        assert!(out.contains("alpha"));
        assert!(out.contains("beta"));
    }

    #[test]
    fn dimension_table_header_matches_mode() {
        let s = vec![slice("claude_code", 10, 5, 10, false)];
        let repo = format_dimension_table("by-repo", &s, &Style::plain(), true);
        let caller = format_dimension_table("by-caller", &s, &Style::plain(), true);
        let rolling = format_dimension_table("rolling", &s, &Style::plain(), true);
        assert!(repo.contains("Repo") && !repo.contains("Caller"));
        assert!(caller.contains("Caller"));
        assert!(rolling.contains("Window"));
    }

    #[test]
    fn dimension_table_marks_low_sample_rows() {
        let slices = vec![slice("tiny", 2, 1, 2, true)];
        let out = format_dimension_table("by-repo", &slices, &Style::plain(), true);
        assert!(out.contains("low sample"), "should tag low-sample rows");
    }

    #[test]
    fn dimension_table_uses_bar_glyph_for_accept_rate() {
        let mut s = slice("r", 10, 5, 10, false);
        s.accept_rate = Some(0.78);
        let out = format_dimension_table("by-repo", &[s], &Style::plain(), true);
        // A 78% bar should have some filled and some empty cells.
        assert!(
            out.contains('█'),
            "unicode bar should contain full-block char, got:\n{}",
            out
        );
    }

    #[test]
    fn dimension_table_ascii_fallback_has_no_unicode_blocks() {
        let mut s = slice("r", 10, 5, 10, false);
        s.accept_rate = Some(0.78);
        let out = format_dimension_table("by-repo", &[s], &Style::plain(), false);
        for c in out.chars() {
            let cp = c as u32;
            assert!(
                !(0x2581..=0x2588).contains(&cp) && cp != 0x00b7,
                "ASCII fallback leaked unicode char {:?}",
                c,
            );
        }
    }

    #[test]
    fn dimension_table_empty_slices_does_not_panic() {
        let out = format_dimension_table("by-repo", &[], &Style::plain(), true);
        assert!(out.contains("no data") || out.is_empty());
    }

    #[test]
    fn truncate_key_handles_zero_width_without_panic() {
        assert_eq!(truncate_key("anything", 0), "");
    }

    #[test]
    fn truncate_key_single_width_does_not_underflow() {
        // width=1 would become take(width-1)=take(0), and we'd still need to return
        // something non-empty or the table layout breaks. Contract: fit exactly in `width`.
        let out = truncate_key("long-name", 1);
        assert_eq!(out.chars().count(), 1);
    }

    #[test]
    fn dimension_compact_single_line_no_glyphs() {
        let slices = vec![
            slice("alpha", 10, 23, 10, false),
            slice("beta", 3, 6, 3, true),
        ];
        let out = format_dimension_compact("by-repo", &slices);
        assert!(
            !out.contains('\n') || out.trim_end().lines().count() == 1,
            "compact mode must be single-line, got: {:?}",
            out
        );
        assert!(!out.contains('█'), "compact mode must not use semigraphics");
        assert!(out.contains("alpha"));
    }

    #[test]
    fn format_json_valid() {
        let report = StatsReport {
            feedback_count: 50,
            precision: 0.8,
            tp: 32,
            fp: 8,
            partial: 5,
            wontfix: 5,
            precision_trend: vec![],
            reviews_7d: 3,
            findings_per_review: 2.0,
            suppression_rate: 0.0,
            tokens_in_7d: 0,
            tokens_out_7d: 0,
            tokens_cache_read_7d: 0,
            cost_7d: CostEstimate::default(),
            tokens_per_finding: 0.0,
            model: String::new(),
            top_repos: Vec::new(),
            top_callers: Vec::new(),
            rolling_windows: Vec::new(),
            tier_summary: analytics::TierSummary::default(),
            linkage_rate: 0.0,
            linkage_linked: 0,
            linkage_unlinked: 0,
            capture_rate: 0.0,
            capture_labeled: 0,
            capture_total: 0,
            headline_trend_uses_finding_id: false,
            external_overlap: analytics::ExternalOverlap::default(),
            found_by: Vec::new(),
            precision_trend_per_finding: Vec::new(),
            counters: Default::default(),
        };
        let json = format_json(&report).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["feedback_count"], 50);
        assert_eq!(parsed["tp"], 32);
    }

    fn hotspot(path: &str, tp: u32, fp: u32, wontfix: u32, partial: u32) -> FileHotspotRow {
        use chrono::TimeZone;
        FileHotspotRow {
            file_path: path.to_string(),
            tp_count: tp,
            fp_count: fp,
            wontfix_count: wontfix,
            partial_count: partial,
            total: tp + fp + wontfix + partial,
            last_seen: chrono::Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap(),
        }
    }

    #[test]
    fn file_hotspots_human_contains_headers_and_values() {
        let rows = vec![
            hotspot("src/a.rs", 5, 2, 1, 0),
            hotspot("src/b.rs", 3, 0, 0, 1),
        ];
        let style = Style::plain();
        let out = format_file_hotspots(&rows, &style, false);
        assert!(out.contains("by-file"), "header should mention by-file");
        assert!(out.contains("TPs"), "header should have TPs column");
        assert!(out.contains("FPs"), "header should have FPs column");
        assert!(out.contains("src/a.rs"), "should contain file path");
        assert!(out.contains("src/b.rs"), "should contain file path");
        assert!(out.contains("2026-01-15"), "should contain last_seen date");
    }

    #[test]
    fn file_hotspots_empty_shows_no_data_message() {
        let style = Style::plain();
        let out = format_file_hotspots(&[], &style, false);
        assert!(out.contains("no file hotspot data"));
    }

    #[test]
    fn file_hotspots_compact_single_line() {
        let rows = vec![
            hotspot("src/a.rs", 5, 2, 0, 0),
            hotspot("src/b.rs", 3, 1, 0, 0),
        ];
        let out = format_file_hotspots_compact(&rows);
        let body = out.trim_end_matches('\n');
        assert!(!body.contains('\n'), "compact must be single-line");
        assert!(body.starts_with("by-file:"));
        assert!(body.contains("src/a.rs:tp=5"));
        assert!(body.contains("src/b.rs:tp=3"));
    }

    #[test]
    fn file_hotspots_compact_empty() {
        let out = format_file_hotspots_compact(&[]);
        assert_eq!(out, "by-file: (no data)");
    }

    // ─── SQLite migration Task 6: targeted-query wiring ───

    /// #980: each of the dashboard's own reads used to become "no data".
    #[test]
    fn a_table_that_cannot_be_read_is_an_error_not_an_empty_report() {
        for table in ["telemetry", "reviews", "review_finding_ids"] {
            let handle = crate::storage::in_memory_handle();
            let log = crate::review_log::ReviewLog::with_storage(handle.clone());
            let telem = crate::telemetry::TelemetryStore::with_storage(handle.clone());
            let dir = tempfile::TempDir::new().unwrap();
            let fb = crate::feedback::FeedbackStore::new(dir.path().join("feedback.jsonl"));
            assert!(compute_report(&fb, &telem, &log).is_ok(), "{table}");
            // Renamed, not dropped: another table may refer to it.
            handle
                .lock()
                .unwrap()
                .execute_batch(&format!("ALTER TABLE {table} RENAME TO gone"))
                .unwrap();
            let e = compute_report(&fb, &telem, &log).err().expect(table);
            assert!(format!("{e:#}").contains("no such table"), "{table}: {e:#}");
        }
    }

    #[test]
    fn compute_report_produces_valid_output_with_mixed_age_records() {
        use crate::storage;

        let handle = storage::in_memory_handle();
        let log = crate::review_log::ReviewLog::with_storage(handle.clone());
        let telem = crate::telemetry::TelemetryStore::with_storage(handle);

        let dir = tempfile::TempDir::new().unwrap();
        let fb_store = crate::feedback::FeedbackStore::new(dir.path().join("feedback.jsonl"));

        // Old review (30 days ago).
        let old = crate::review_log::ReviewRecord {
            run_id: crate::review_log::ReviewRecord::new_ulid(),
            timestamp: chrono::Utc::now() - chrono::Duration::days(30),
            quorum_version: "test".into(),
            repo: Some("old-repo".into()),
            invoked_from: "test".into(),
            model: "gpt-5.4".into(),
            files_reviewed: 1,
            lines_added: None,
            lines_removed: None,
            findings_by_severity: Default::default(),
            suppressed_by_rule: Default::default(),
            tokens_in: 100,
            tokens_out: 50,
            tokens_cache_read: 0,
            duration_ms: 500,
            flags: Default::default(),
            mode: None,
            context: Default::default(),
            finding_ids: vec!["fid-old".into()],
            usage: Vec::new(),
            outcome: None,
        };
        log.record(&old).unwrap();

        // Recent review (today).
        let mut recent = old.clone();
        recent.run_id = crate::review_log::ReviewRecord::new_ulid();
        recent.timestamp = chrono::Utc::now();
        recent.repo = Some("new-repo".into());
        recent.finding_ids = vec!["fid-new".into()];
        log.record(&recent).unwrap();

        let report = compute_report(&fb_store, &telem, &log).unwrap();
        assert!(report.top_repos.len() <= 3);
    }
}
