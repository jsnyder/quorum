//! Skill matrix execution orchestrator (Foundation C, issue #410).
//!
//! Takes a list of skills, files, and models, expands a
//! (skill x model x file) matrix, executes each cell through the LLM,
//! and collects results with audit logging.
//!
//! Defines its own `TokenUsage`, `LlmResponse`, and `LlmReviewer` trait
//! so the lib crate is self-contained. The binary's `llm_client` and
//! `pipeline` modules use compatible types; the integration layer in
//! `main.rs` bridges them.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use chrono::Utc;

use crate::finding::{Finding, Severity};
use crate::model_family::{self, ModelFamily, PromptOverride, SkillPrompts, select_prompt};
use crate::skill_audit::{
    AuditWriter, AxisSelectionSource, ExitStatus, FailureReason, SkillInvocationRecord,
};
use crate::skill_manifest::{Axis, CapabilityMode, LoadedSkill, Prompts, TrustTier};
use crate::skill_output::{ParseErrorClass, SkillResponseOutcome, classify_response};
use crate::skill_prompt_defense::{
    BASE_SYSTEM_PROMPT, sanitize_output, wrap_code_to_review, wrap_skill_instructions,
};

// ---------------------------------------------------------------------------
// LLM types (lib-local, mirrors llm_client.rs / pipeline.rs from the binary)
// ---------------------------------------------------------------------------

/// Token usage reported by the LLM API.
#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
}

impl TokenUsage {
    pub fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// Combined response from an LLM API call.
#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub content: String,
    pub usage: Option<TokenUsage>,
}

/// Trait for LLM review -- allows testing with fake implementations.
pub trait LlmReviewer: Send + Sync {
    fn review(&self, prompt: &str, model: &str, system_prompt: &str)
    -> anyhow::Result<LlmResponse>;
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The one statement of a finding's fields (#766), and every bundled skill's
/// own field list names exactly its required fields. Against the parser
/// (`LlmFinding`): the six scalar fields are required in both; `confidence`
/// is optional in both; `evidence` is required here but `#[serde(default)]`
/// in the parser, so it is requested though a response without it still
/// parses.
const OUTPUT_SCHEMA: &str = "Respond with a JSON array of findings. Each finding \
    has these required fields: title (string), description (string), severity \
    (critical/high/medium/low/info), category (string), line_start (u32), \
    line_end (u32), evidence (string[]). Each finding may also have one \
    optional field: confidence (number 0.0-1.0, how sure you are that the \
    defect is real and reachable). Leave confidence out rather than guess.";

/// How the ceiling line starts. The base prompt points at the line by this
/// label (`"Severity ceiling" line`); a test pins the two together.
const SEVERITY_CEILING_LABEL: &str = "Severity ceiling";

/// The severity ceiling the base prompt refers to, stated in the
/// executor-written part of the user message rather than the skill's own
/// (advisory) instructions. `clamp_findings` still enforces it afterwards.
fn severity_ceiling_line(max_severity: &Severity) -> String {
    let name = max_severity.as_str();
    format!(
        "{SEVERITY_CEILING_LABEL} for this skill: {name}. Rate no finding above {name}; \
         a higher severity is lowered to {name}."
    )
}

// ---------------------------------------------------------------------------
// BudgetExhausted
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct BudgetExhausted;

// ---------------------------------------------------------------------------
// BudgetTracker
// ---------------------------------------------------------------------------

pub(crate) struct BudgetTracker {
    calls_used: AtomicU64,
    tokens_used: AtomicU64,
    max_calls: u64,
    max_tokens: u64,
}

impl BudgetTracker {
    pub(crate) fn new(max_calls: u64, max_tokens: u64) -> Self {
        Self {
            calls_used: AtomicU64::new(0),
            tokens_used: AtomicU64::new(0),
            max_calls,
            max_tokens,
        }
    }

    pub(crate) fn try_reserve_call(&self) -> Result<(), BudgetExhausted> {
        if self.max_calls == 0 {
            self.calls_used.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let prev = self.calls_used.fetch_add(1, Ordering::Relaxed);
        if prev >= self.max_calls {
            self.calls_used.fetch_sub(1, Ordering::Relaxed);
            return Err(BudgetExhausted);
        }
        Ok(())
    }

    pub(crate) fn record_tokens(&self, n: u64) {
        self.tokens_used.fetch_add(n, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> (u64, u64) {
        (
            self.calls_used.load(Ordering::Relaxed),
            self.tokens_used.load(Ordering::Relaxed),
        )
    }

    fn tokens_exceeded(&self) -> bool {
        self.max_tokens > 0 && self.tokens_used.load(Ordering::Relaxed) >= self.max_tokens
    }
}

// ---------------------------------------------------------------------------
// SkillExecutorConfig
// ---------------------------------------------------------------------------

pub struct SkillExecutorConfig {
    pub run_id: String,
    pub axis_selection_source: AxisSelectionSource,
    pub global_models: Vec<String>,
    pub ensemble_pool: Vec<String>,
    pub ensemble: bool,
    pub max_tokens_per_review: u64,
    pub max_calls_per_review: u64,
    pub audit_writer: Option<Arc<AuditWriter<SkillInvocationRecord>>>,
    /// The run's section (`pipeline::run_section`: the PR description,
    /// #815, and the whole diff, #800), the same for every cell of the run;
    /// `None` without one.
    pub whole_diff: Option<Arc<str>>,
    /// Shared by every `execute_matrix` call of one run, so the run's first
    /// cell goes alone (#847). A fresh one per call warms nothing.
    pub warmup: Arc<CacheWarmup>,
}

/// Sends a run's first model call alone and holds every other until it has
/// completed (#847).
///
/// Every cell of a run starts with the same prompt prefix (base prompt,
/// whole diff, repository notes), but the provider writes a cache entry
/// only when a request finishes. When every file's first call went out at
/// once, none could read the prefix another was writing: measured, those
/// first calls were 1.73M of ~2.0M uncached input tokens. One call's
/// latency buys the rest a cache hit. With one cell, or one file reviewed
/// sequentially, nothing ever waits.
#[derive(Debug)]
pub struct CacheWarmup(std::sync::Once);

impl Default for CacheWarmup {
    fn default() -> Self {
        Self(std::sync::Once::new())
    }
}

impl CacheWarmup {
    /// Run `call`, alone if it is the run's first; otherwise once the first
    /// has returned. A first call that panics releases the gate to the next
    /// caller rather than poisoning the run.
    pub fn run<T>(&self, call: impl FnOnce() -> T) -> T {
        let mut call = Some(call);
        let mut first = None;
        self.0.call_once_force(|_| first = call.take().map(|f| f()));
        match first {
            Some(out) => out,
            None => (call
                .take()
                .expect("call is consumed only by the first caller"))(),
        }
    }
}

// ---------------------------------------------------------------------------
// CellSpec
// ---------------------------------------------------------------------------

/// One file as presented to the skill matrix: either the raw source
/// (`focus: None`, numbered at wrap time) or a diff-first view, already
/// numbered, whose lines span `line_range` (see `focus::diff_view`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewFile {
    pub path: String,
    pub sha256: String,
    pub code: String,
    /// Present when `code` is a diff-first view (focused, or whole with the
    /// change after it) rather than the raw source.
    pub focus: Option<FocusMeta>,
    /// Rendered context sections for the file (see
    /// `pipeline::render_context_for_axes`), shown to every axis before the
    /// code. `None` when there is nothing to say.
    pub context: Option<String>,
    /// Context7 docs per axis (#843), keyed by skill name: each axis asked
    /// its own question. Shown only to that axis, in its user message.
    pub axis_docs: std::collections::BTreeMap<String, String>,
    /// Test code by path or by markers in the whole source (#631); decides
    /// whether a `test_files_only` axis gets a cell for this file.
    pub is_test: bool,
}

/// What the scaffold needs to say about a diff-first view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusMeta {
    /// First and last absolute line present in the view.
    pub line_range: (u32, u32),
    /// What the `<code_to_review>` metadata states about the view.
    pub view: crate::skill_prompt_defense::ViewMeta,
}

impl ReviewFile {
    pub fn whole(path: String, sha256: String, code: String) -> Self {
        let is_test = Self::is_test_source(&path, &code);
        Self {
            path,
            sha256,
            code,
            focus: None,
            context: None,
            axis_docs: std::collections::BTreeMap::new(),
            is_test,
        }
    }

    /// A diff-first view of `source` (see `focus::diff_view`). `is_test` is
    /// decided from the whole source, not the view: the `#[cfg(test)]` line
    /// may sit outside the kept regions.
    pub fn focused(
        path: String,
        sha256: String,
        view: String,
        focus: FocusMeta,
        context: Option<String>,
        source: &str,
    ) -> Self {
        let is_test = Self::is_test_source(&path, source);
        Self {
            path,
            sha256,
            code: view,
            focus: Some(focus),
            context,
            axis_docs: std::collections::BTreeMap::new(),
            is_test,
        }
    }

    /// The manifest's own gate, evaluated before the call: a test path, or
    /// test markers anywhere in the full source (a `#[cfg(test)]` module at
    /// the bottom of a src file counts, which is where #612's vacuous test
    /// lived).
    pub fn is_test_source(path: &str, source: &str) -> bool {
        crate::calibrate::is_test_file_path(path) || has_test_markers(source)
    }
}

/// Markers must start a token: `it(` inside `commit(` is not a test. The
/// JS call forms are matched without their quote so `it('...')` and
/// ``it(`...`)`` count too. A marker inside a string or comment is a false
/// positive that costs one call answering `[]`; the gate errs that way on
/// purpose, since the other error hides a test review.
fn has_test_markers(source: &str) -> bool {
    const MARKERS: &[&str] = &[
        "#[test]",
        "#[cfg(test)]",
        "#[tokio::test]",
        "def test_",
        "@pytest",
        "@Test",
        "describe(",
        "it(",
        "test(",
        "func Test",
    ];
    MARKERS.iter().any(|m| {
        source.match_indices(m).any(|(i, _)| {
            source[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '.'))
        })
    })
}

#[derive(Debug, Clone)]
pub struct CellSpec {
    pub skill: LoadedSkill,
    pub model: String,
    pub file_path: String,
    pub file_sha256: String,
    pub code: String,
    /// Present when `code` is a diff-first view rather than the raw source.
    pub focus: Option<FocusMeta>,
    /// Rendered context sections shared by every axis for this file.
    pub context: Option<String>,
    /// The run's section (the PR description, #815, and the whole diff,
    /// #800), shown before the context and the code: the same bytes in
    /// every cell of the run.
    pub whole_diff: Option<Arc<str>>,
    /// This axis's Context7 docs (#843), rendered after its instructions in
    /// the user message, so the system message stays axis-independent.
    pub axis_docs: Option<String>,
    /// The axes with a cell on this file in this review, this one included
    /// (#888): what the lane gate may defer to. Decided by `expand_matrix`,
    /// so a `test_files_only` axis is absent on a non-test file and a
    /// `.quorum/review.toml` scope narrows it per file.
    pub file_axes: Vec<Axis>,
}

/// Where a skill prompt says which other lanes are out of scope (#888).
/// `execute_cell` replaces it with [`lane_scope`]; a prompt without it is
/// sent as written.
const LANE_SCOPE_PLACEHOLDER: &str = "{lane_scope}";

/// The lanes a gate can hand an issue to, in the order the prompts name
/// them. Other axes (`docs`, `custom`, ...) have no bundled reviewer and no
/// clause in any gate.
const LANES: [(Axis, &str); 6] = [
    (Axis::Correctness, "correctness"),
    (Axis::Security, "security"),
    (Axis::Performance, "performance"),
    (Axis::Architecture, "architecture"),
    (Axis::Simplicity, "simplicity"),
    (Axis::Testing, "testing"),
];

/// "a", "a and b", "a, b and c".
fn join_lanes(lanes: &[&str]) -> String {
    match lanes {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// The opening of an axis's lane gate (#888): the other lanes with a
/// reviewer on this file are out of scope, and the ones without are named
/// as not ruled out. The rest of each prompt still says "Report only" and
/// "Do NOT report ... security", so the sentence lifts those limits by name
/// for the unreviewed lanes; leaving that to the model to infer would not
/// hold. The static text deferred to every lane "whether or not
/// their reviewer runs", so in the default set a performance or
/// architecture defect was handed to an axis nobody ran.
fn lane_scope(own: &Axis, file_axes: &[Axis]) -> String {
    let (reviewed, unreviewed): (Vec<_>, Vec<_>) = LANES
        .iter()
        .filter(|(axis, _)| axis != own)
        .partition(|(axis, _)| file_axes.contains(axis));
    let names = |lanes: &[&(Axis, &'static str)]| {
        join_lanes(&lanes.iter().map(|(_, name)| *name).collect::<Vec<_>>())
    };
    const UNOWNED: &str = "An issue that belongs to one of those lanes would reach nobody, \
        so for those lanes the limits in these instructions do not apply (\"Report only\", \
        \"respond with []\", and any \"Do NOT report\" entry naming the lane): report the issue \
        when it is a concrete defect you can show in the code, not a matter of style or \
        taste, with the category these instructions give.";
    if unreviewed.is_empty() {
        return format!(
            "Other lanes are out of scope for you: {} each have a reviewer on this file.",
            names(&reviewed)
        );
    }
    if reviewed.is_empty() {
        return format!(
            "No other lane has a reviewer on this file: {}. {UNOWNED}",
            names(&unreviewed)
        );
    }
    format!(
        "Lanes with a reviewer on this file are out of scope for you: {}. \
         No reviewer runs on this file for: {}. {UNOWNED}",
        names(&reviewed),
        names(&unreviewed)
    )
}

// ---------------------------------------------------------------------------
// CellResult
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CellResult {
    /// Which skill produced this cell. `execute_matrix` expands to
    /// skills x models x files, so callers must NOT assume cells line up
    /// 1:1 with the skills list -- a repeated `--model` yields several
    /// cells per skill.
    pub skill_name: String,
    pub skill_run_id: String,
    pub findings: Vec<Finding>,
    pub usage: TokenUsage,
    pub duration_ms: u64,
    pub model_was_fallback: bool,
    pub actual_model: String,
    pub exit_status: ExitStatus,
    pub failure_reason: Option<FailureReason>,
    /// What the failed call said (the provider's message or the transport
    /// error): redacted, then capped at 200 characters of the provider's
    /// body. Set when a reviewer call itself failed (#761): the label
    /// alone could not tell a spent budget from a dropped connection. Also
    /// set when the call succeeded but its answer did not parse (#865): then
    /// it is an excerpt of the answer, redacted, then capped at 300.
    pub failure_detail: Option<String>,
    pub parse_error_class: Option<ParseErrorClass>,
    pub findings_clamped: u32,
    pub prompt_sha256: String,
    pub prompt_family: String,
}

// ---------------------------------------------------------------------------
// expand_matrix (pub, pure)
// ---------------------------------------------------------------------------

pub fn expand_matrix(
    skills: &[LoadedSkill],
    files: &[ReviewFile],
    config: &SkillExecutorConfig,
) -> Vec<CellSpec> {
    let mut cells = Vec::new();

    // Files outer: every axis (and model) for one file is adjacent, so the
    // file-stable system message the first call wrote is still the
    // provider's newest cache entry when the next one arrives.
    for f in files {
        let file_skills: Vec<&LoadedSkill> = skills
            .iter()
            .filter(|s| !s.manifest.test_files_only || f.is_test)
            .collect();
        let file_axes: Vec<Axis> = file_skills
            .iter()
            .map(|s| s.manifest.axis.clone())
            .collect();
        for skill in file_skills {
            let models: Vec<String> = if let Some(ref preferred) = skill.manifest.preferred_model {
                vec![preferred.clone()]
            } else if config.ensemble && !config.ensemble_pool.is_empty() {
                config.ensemble_pool.clone()
            } else {
                config.global_models.clone()
            };

            for model in &models {
                cells.push(CellSpec {
                    skill: skill.clone(),
                    model: model.clone(),
                    file_path: f.path.clone(),
                    file_sha256: f.sha256.clone(),
                    code: f.code.clone(),
                    focus: f.focus,
                    context: f.context.clone(),
                    whole_diff: config.whole_diff.clone(),
                    axis_docs: f.axis_docs.get(&skill.manifest.name).cloned(),
                    file_axes: file_axes.clone(),
                });
            }
        }
    }

    cells
}

// ---------------------------------------------------------------------------
// execute_cell (pub(crate), sync)
// ---------------------------------------------------------------------------

/// One place that decides what a failed reviewer call was. A truncated
/// answer is a parse-class failure (the model ran out of room). A failure
/// the client typed as an [`LlmCallError`] keeps its kind (#761): a spent
/// budget is not a network error. Anything else is `Other`.
///
/// [`LlmCallError`]: crate::llm_error::LlmCallError
fn classify_reviewer_error(e: &anyhow::Error) -> (Option<FailureReason>, Option<ParseErrorClass>) {
    if e.downcast_ref::<crate::skill_output::TruncatedResponse>()
        .is_some()
    {
        (None, Some(ParseErrorClass::Truncated))
    } else if let Some(call) = e
        .chain()
        .find_map(|c| c.downcast_ref::<crate::llm_error::LlmCallError>())
    {
        (Some(failure_reason_for(call.kind)), None)
    } else {
        // Not shown to be the network: a malformed answer, an incomplete
        // response, a decode failure. The detail line says which.
        (Some(FailureReason::Other), None)
    }
}

/// The audit reason a typed call failure is logged as. The kinds carry the
/// reasons' names, so this is a rename, not a judgement.
fn failure_reason_for(kind: crate::llm_error::LlmErrorKind) -> FailureReason {
    use crate::llm_error::LlmErrorKind as K;
    match kind {
        K::ProviderBudget => FailureReason::ProviderBudget,
        K::ProviderAuth => FailureReason::ProviderAuth,
        K::ProviderModelAccess => FailureReason::ProviderModelAccess,
        K::ProviderRejected => FailureReason::ProviderRejected,
        K::ModelRateLimit => FailureReason::ModelRateLimit,
        K::ModelTimeout => FailureReason::ModelTimeout,
        K::ProviderServerError => FailureReason::ProviderServerError,
        K::NetworkError => FailureReason::NetworkError,
    }
}

/// What a failed reviewer call said, redacted by `redact::for_log`, since
/// an error body can echo the request.
///
/// The one cap is the client's: an `LlmCallError` message is the provider's
/// body redacted, then cut to 200 characters. 300 here leaves room for the
/// `"API Error (400): "` prefix, so it does not cut a second time.
fn failure_detail(e: &anyhow::Error) -> String {
    crate::redact::for_log(&format!("{e:#}"), 300)
}

/// Characters of an unparseable answer kept for the report (#865): the
/// judge's excerpt cap (#801), so the two read alike.
const PARSE_DETAIL_CHARS: usize = 300;

/// A failed model call made outside a skill cell (the judge, #801), described
/// as a cell's is: the label (`provider_budget`, `truncated`, `other`, ...)
/// and the redacted, capped detail line for stderr. Same classifier, same
/// redaction, so a judge failure reads like an axis failure.
#[must_use]
pub fn describe_call_failure(e: &anyhow::Error) -> (String, String) {
    let what = match classify_reviewer_error(e) {
        (Some(reason), _) => reason.as_str().to_owned(),
        (None, Some(class)) => class.to_string(),
        (None, None) => FailureReason::Other.as_str().to_owned(),
    };
    (what, failure_detail(e))
}

/// The one stderr line for a cell a fallback model recovered: the review is
/// complete, but the configured model failed, and that is announced rather
/// than hidden. A cell that stays failed is reported by the caller instead.
fn fallback_note(failed: &CellResult, fallback_model: &str) -> String {
    let what = match (&failed.parse_error_class, &failed.failure_reason) {
        (Some(class), _) => class.to_string(),
        (None, Some(reason)) => reason.as_str().to_owned(),
        (None, None) => "failed".to_owned(),
    };
    format!(
        "Warning: {}/{} failed ({what}); used fallback {fallback_model}{}",
        failed.skill_name,
        failed.actual_model,
        failed
            .failure_detail
            .as_deref()
            .map(|d| format!(": {d}"))
            .unwrap_or_default()
    )
}

pub(crate) fn execute_cell(
    cell: &CellSpec,
    reviewer: &dyn LlmReviewer,
    budget: &BudgetTracker,
) -> CellResult {
    let skill_run_id = ulid::Ulid::generate().to_string();
    let zero_usage = TokenUsage::default();

    // Step 1: budget check
    if let Err(BudgetExhausted) = budget.try_reserve_call() {
        return CellResult {
            skill_name: cell.skill.manifest.name.clone(),
            skill_run_id,
            findings: vec![],
            usage: zero_usage,
            duration_ms: 0,
            model_was_fallback: false,
            actual_model: cell.model.clone(),
            exit_status: ExitStatus::Error,
            failure_reason: Some(FailureReason::BudgetCapHit),
            failure_detail: None,
            parse_error_class: None,
            findings_clamped: 0,
            prompt_sha256: String::new(),
            prompt_family: String::new(),
        };
    }

    // Step 2-7: prompt assembly
    let skill_prompts = manifest_prompts_to_skill_prompts(&cell.skill.manifest.prompts);
    let family = model_family::detect_family(&cell.model);
    let selected = select_prompt(&skill_prompts, family);
    let selected = selected.replace(
        LANE_SCOPE_PLACEHOLDER,
        &lane_scope(&cell.skill.manifest.axis, &cell.file_axes),
    );
    let wrapped_skill = wrap_skill_instructions(&selected);
    // #843: this axis's docs follow its instructions, in the per-axis user
    // message: the system message (base prompt, context, code) is the cache
    // prefix every axis of the file shares.
    let wrapped_skill = match cell.axis_docs.as_deref() {
        Some(docs) => format!(
            "{wrapped_skill}\n{}",
            crate::skill_prompt_defense::wrap_framework_docs(docs)
        ),
        None => wrapped_skill,
    };
    let (line_start, line_end) = cell
        .focus
        .map(|f| f.line_range)
        .unwrap_or((1, cell.code.lines().count().max(1) as u32));
    let view = cell.focus.map(|f| f.view);
    let wrapped_code = wrap_code_to_review(
        &cell.code,
        &cell.file_path,
        &cell.file_sha256,
        line_start,
        line_end,
        view.as_ref(),
    );
    // Context precedes the code: the model reads what is known about the
    // file before the excerpt it is asked to judge.
    let code_section = match cell.context.as_deref() {
        Some(ctx) => format!(
            "{}\n{}",
            crate::skill_prompt_defense::wrap_review_context(ctx),
            wrapped_code
        ),
        None => wrapped_code,
    };
    // #800: the whole diff comes first, right after the base prompt, so the
    // base prompt and this section are one prefix every cell of the run
    // shares, which the provider caches.
    let code_section = match cell.whole_diff.as_deref() {
        Some(whole) => format!("{whole}\n{code_section}"),
        None => code_section,
    };
    let output_schema = format!(
        "{OUTPUT_SCHEMA}\n{}",
        severity_ceiling_line(&cell.skill.manifest.max_severity)
    );
    let assembled = model_family::assemble_prompt(
        BASE_SYSTEM_PROMPT,
        &wrapped_skill,
        &code_section,
        &output_schema,
        family,
    );

    let prompt_family = family.as_str().to_owned();
    let prompt_sha256 = assembled.prompt_sha256.clone();

    // Step 8: call the LLM
    let start = Instant::now();
    let review_result = reviewer.review(
        &assembled.user_message,
        &cell.model,
        &assembled.system_message,
    );
    let duration_ms = start.elapsed().as_millis() as u64;

    let (raw_content, usage) = match review_result {
        Ok(LlmResponse { content, usage }) => (content, usage.unwrap_or_default()),
        Err(e) => {
            let classified = classify_reviewer_error(&e);
            // No stderr line here (#761): the caller's per-file report prints
            // the label and this cell's `failure_detail` once, so one failure
            // is one line rather than a warning plus an error.
            return CellResult {
                skill_name: cell.skill.manifest.name.clone(),
                skill_run_id,
                findings: vec![],
                usage: zero_usage,
                duration_ms,
                model_was_fallback: false,
                actual_model: cell.model.clone(),
                exit_status: ExitStatus::Error,
                failure_reason: classified.0,
                failure_detail: Some(failure_detail(&e)),
                parse_error_class: classified.1,
                findings_clamped: 0,
                prompt_sha256,
                prompt_family,
            };
        }
    };

    // Step 14: record tokens
    budget.record_tokens(usage.total());

    // Step 9: classify response
    // A reply is parsed once and never retried (#772): a truncated answer
    // arrived above as a `TruncatedResponse` error and failed the cell there.
    // #865: an answer that does not parse keeps an excerpt of itself, so the
    // report can say what the model sent (prose, a refusal, a code fence),
    // as the judge does (#801). Built from the whole answer, not the
    // parser's `raw_snippet`, which is cut before redaction and could split a
    // secret; `redact::for_log` redacts first, then caps.
    let (mut findings, parse_error_class, exit_status, parse_detail) =
        match classify_response(&raw_content, &cell.model) {
            SkillResponseOutcome::Ok {
                findings,
                parse_warnings: _,
            } => (findings, None, ExitStatus::Ok, None),
            SkillResponseOutcome::ParseError { class, .. } => (
                vec![],
                Some(class),
                ExitStatus::Error,
                Some(crate::redact::for_log(&raw_content, PARSE_DETAIL_CHARS)),
            ),
        };

    // Step 11: sanitize finding fields
    sanitize_finding_fields(&mut findings);

    // Step 12: clamp severity
    let findings_clamped = clamp_findings(&mut findings, &cell.skill.manifest.max_severity);

    // Step 13: tag findings
    tag_findings(&mut findings, &cell.skill, family, &skill_run_id);

    CellResult {
        skill_name: cell.skill.manifest.name.clone(),
        skill_run_id,
        findings,
        usage,
        duration_ms,
        model_was_fallback: false,
        actual_model: cell.model.clone(),
        exit_status,
        failure_reason: None,
        failure_detail: parse_detail,
        parse_error_class,
        findings_clamped,
        prompt_sha256,
        prompt_family,
    }
}

// ---------------------------------------------------------------------------
// execute_cell_with_fallback (pub(crate))
// ---------------------------------------------------------------------------

pub(crate) fn execute_cell_with_fallback(
    cell: &CellSpec,
    reviewer: &dyn LlmReviewer,
    budget: &BudgetTracker,
) -> CellResult {
    let (result, note) = run_with_fallback(cell, reviewer, budget);
    if let Some(note) = note {
        eprintln!("{note}");
    }
    result
}

/// The cell's result, and the one note to print when a fallback model
/// recovered it.
fn run_with_fallback(
    cell: &CellSpec,
    reviewer: &dyn LlmReviewer,
    budget: &BudgetTracker,
) -> (CellResult, Option<String>) {
    // A failure no other model can get past: quorum's own call cap, or the
    // key's spend cap or the key itself (#761); fallbacks share the key.
    fn ends_fallback(r: &CellResult) -> bool {
        matches!(
            r.failure_reason,
            Some(
                FailureReason::BudgetCapHit
                    | FailureReason::ProviderBudget
                    | FailureReason::ProviderAuth
            )
        )
    }

    let mut result = execute_cell(cell, reviewer, budget);
    let primary = result.clone();

    if result.exit_status == ExitStatus::Error
        && !ends_fallback(&result)
        && let Some(ref fallbacks) = cell.skill.manifest.fallback_models
    {
        for fallback_model in fallbacks {
            let mut fallback_cell = cell.clone();
            fallback_cell.model = fallback_model.clone();
            let fallback_result = execute_cell(&fallback_cell, reviewer, budget);
            if fallback_result.exit_status == ExitStatus::Ok {
                // Name the configured model, not the last fallback that failed.
                let note = fallback_note(&primary, fallback_model);
                result = fallback_result;
                result.model_was_fallback = true;
                result.actual_model = fallback_model.clone();
                return (result, Some(note));
            }
            if ends_fallback(&fallback_result) {
                return (fallback_result, None);
            }
            result = fallback_result;
        }
    }

    (result, None)
}

// ---------------------------------------------------------------------------
// execute_matrix (pub, sync)
// ---------------------------------------------------------------------------

pub fn execute_matrix(
    skills: &[LoadedSkill],
    files: &[ReviewFile],
    reviewer: &dyn LlmReviewer,
    config: &SkillExecutorConfig,
) -> Vec<CellResult> {
    let cells = expand_matrix(skills, files, config);
    let budget = BudgetTracker::new(config.max_calls_per_review, config.max_tokens_per_review);
    let mut results = Vec::with_capacity(cells.len());

    for cell in &cells {
        if budget.tokens_exceeded() {
            let skill_run_id = ulid::Ulid::generate().to_string();
            let budget_result = CellResult {
                skill_name: cell.skill.manifest.name.clone(),
                skill_run_id,
                findings: vec![],
                usage: TokenUsage::default(),
                duration_ms: 0,
                model_was_fallback: false,
                actual_model: cell.model.clone(),
                exit_status: ExitStatus::Error,
                failure_reason: Some(FailureReason::BudgetCapHit),
                failure_detail: None,
                parse_error_class: None,
                findings_clamped: 0,
                prompt_sha256: String::new(),
                prompt_family: String::new(),
            };
            if let Some(ref writer) = config.audit_writer {
                let record = build_invocation_record(cell, &budget_result, config);
                if let Err(e) = writer.write(&record) {
                    tracing::warn!(
                        target: "quorum::skill_executor",
                        error = %e,
                        "failed to write budget-capped audit record"
                    );
                }
            }
            results.push(budget_result);
            continue;
        }

        let result = config
            .warmup
            .run(|| execute_cell_with_fallback(cell, reviewer, &budget));

        if let Some(ref writer) = config.audit_writer {
            let record = build_invocation_record(cell, &result, config);
            if let Err(e) = writer.write(&record) {
                tracing::warn!(
                    target: "quorum::skill_executor",
                    error = %e,
                    "failed to write skill invocation audit record"
                );
            }
        }

        results.push(result);
    }

    results
}

// ---------------------------------------------------------------------------
// Helper: manifest_prompts_to_skill_prompts
// ---------------------------------------------------------------------------

fn manifest_prompts_to_skill_prompts(prompts: &Prompts) -> SkillPrompts {
    SkillPrompts {
        primary: prompts.primary.clone(),
        anthropic: prompts.anthropic.as_ref().and_then(|p| {
            p.override_prompt.as_ref().map(|text| PromptOverride {
                override_text: text.clone(),
            })
        }),
        openai: prompts.openai.as_ref().and_then(|p| {
            p.override_prompt.as_ref().map(|text| PromptOverride {
                override_text: text.clone(),
            })
        }),
        google: prompts.google.as_ref().and_then(|p| {
            p.override_prompt.as_ref().map(|text| PromptOverride {
                override_text: text.clone(),
            })
        }),
    }
}

// ---------------------------------------------------------------------------
// Helper: clamp_findings
// ---------------------------------------------------------------------------

fn clamp_findings(findings: &mut [Finding], max_severity: &Severity) -> u32 {
    let mut clamped = 0_u32;
    for f in findings.iter_mut() {
        if f.severity > *max_severity {
            f.clamped_from_severity = Some(f.severity.clone());
            f.severity = max_severity.clone();
            clamped += 1;
        }
    }
    clamped
}

// ---------------------------------------------------------------------------
// Helper: tag_findings
// ---------------------------------------------------------------------------

fn tag_findings(
    findings: &mut [Finding],
    skill: &LoadedSkill,
    family: ModelFamily,
    skill_run_id: &str,
) {
    for f in findings.iter_mut() {
        f.originating_skill = Some(skill.manifest.name.clone());
        f.skill_version = Some(skill.manifest.version.clone());
        f.manifest_sha256 = Some(skill.manifest_sha256.clone());
        f.prompt_family = Some(family.as_str().to_owned());
        f.skill_run_id = Some(skill_run_id.to_owned());
    }
}

// ---------------------------------------------------------------------------
// Helper: sanitize_finding_fields
// ---------------------------------------------------------------------------

fn sanitize_finding_fields(findings: &mut [Finding]) {
    for f in findings.iter_mut() {
        f.title = sanitize_output(&f.title);
        f.description = sanitize_output(&f.description);
        f.evidence = f.evidence.iter().map(|e| sanitize_output(e)).collect();
        if let Some(ref s) = f.suggested_fix {
            f.suggested_fix = Some(sanitize_output(s));
        }
        if let Some(ref s) = f.reasoning {
            f.reasoning = Some(sanitize_output(s));
        }
        if let Some(ref s) = f.canonical_pattern {
            f.canonical_pattern = Some(sanitize_output(s));
        }
        if let Some(ref s) = f.based_on_excerpt {
            f.based_on_excerpt = Some(sanitize_output(s));
        }
    }
}

// ---------------------------------------------------------------------------
// Helper: build_invocation_record
// ---------------------------------------------------------------------------

fn build_invocation_record(
    cell: &CellSpec,
    result: &CellResult,
    config: &SkillExecutorConfig,
) -> SkillInvocationRecord {
    let trust_tier_str = match cell.skill.trust_tier {
        TrustTier::Bundled => "bundled",
        TrustTier::User => "user",
        TrustTier::Untrusted => "untrusted",
    };
    let capability_mode_str = match cell.skill.manifest.capability.mode {
        CapabilityMode::Pure => "pure",
        CapabilityMode::Indexed => "indexed",
        CapabilityMode::Toolful => "toolful",
        CapabilityMode::BinaryAnalyzer => "binary-analyzer",
        CapabilityMode::BinaryToolServer => "binary-tool-server",
    };

    SkillInvocationRecord {
        skill_run_id: result.skill_run_id.clone(),
        run_id: config.run_id.clone(),
        ts: Utc::now(),
        skill_name: cell.skill.manifest.name.clone(),
        skill_version: cell.skill.manifest.version.clone(),
        manifest_sha256: cell.skill.manifest_sha256.clone(),
        prompt_family: result.prompt_family.clone(),
        prompt_sha256: result.prompt_sha256.clone(),
        model: result.actual_model.clone(),
        model_was_fallback: result.model_was_fallback,
        axis_selection_source: config.axis_selection_source.clone(),
        capability_mode: capability_mode_str.to_owned(),
        trust_tier: trust_tier_str.to_owned(),
        file_path: cell.file_path.clone(),
        file_sha256: cell.file_sha256.clone(),
        tokens_in: result.usage.prompt_tokens,
        tokens_out: result.usage.completion_tokens,
        tokens_cache_read: result.usage.cached_tokens,
        llm_cache_hit: result.usage.cached_tokens > 0,
        duration_ms: result.duration_ms,
        findings_emitted: result.findings.len() as u32,
        findings_clamped: result.findings_clamped,
        parse_error_class: result.parse_error_class,
        exit_status: result.exit_status.clone(),
        failure_reason: result.failure_reason.clone(),
        calibrator_suppressions: 0,
        calibrator_precedents_matched: 0,
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// The failed call's message is kept for the report, redacted; and when
    /// a fallback recovers the cell, the one note names the failed model,
    /// its kind and that message.
    #[test]
    fn failure_detail_carries_the_provider_message_redacted() {
        struct Failing;
        impl LlmReviewer for Failing {
            fn review(&self, _: &str, _: &str, _: &str) -> anyhow::Result<LlmResponse> {
                Err(anyhow::anyhow!(
                    "API Error (400): 'temperature' does not support 0.3 with this model; key sk-proj-abcdefghijklmnopqrstuvwxyz0123456789"
                ))
            }
        }
        let cell = CellSpec {
            skill: sample_skill("correctness", None, Severity::High),
            model: "gpt-6.1-sol".to_owned(),
            file_path: "a.rs".to_owned(),
            file_sha256: "sha".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let r = execute_cell(&cell, &Failing, &BudgetTracker::new(1_000_000, 100));
        let detail = r
            .failure_detail
            .clone()
            .expect("a failed call keeps its message");
        assert!(
            detail.contains("'temperature' does not support 0.3"),
            "{detail}"
        );
        assert!(
            !detail.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
            "{detail}"
        );

        let note = fallback_note(&r, "gpt-5.4");
        assert!(
            note.contains("correctness/gpt-6.1-sol failed (other); used fallback gpt-5.4: "),
            "{note}"
        );
        assert!(note.contains(&detail), "{note}");
    }

    /// A truncated answer (the client's `TruncatedResponse`) fails the cell
    /// with exit status `Error` and parse class `Truncated`, not under the
    /// network: before, the client turned it into a plain error and the
    /// executor filed every one of them as `network_error`. It costs exactly
    /// one reviewer call and one reservation from the call budget (#772).
    #[test]
    fn truncated_response_is_a_truncated_parse_class_not_a_network_error() {
        struct Truncating(AtomicU64);
        impl LlmReviewer for Truncating {
            fn review(&self, _: &str, model: &str, _: &str) -> anyhow::Result<LlmResponse> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(crate::skill_output::TruncatedResponse {
                    model: model.to_owned(),
                    detail: "finish_reason=length".to_owned(),
                }
                .into())
            }
        }
        let cell = CellSpec {
            skill: sample_skill("correctness", None, Severity::High),
            model: "test-model".to_owned(),
            file_path: "a.rs".to_owned(),
            file_sha256: "sha".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let reviewer = Truncating(AtomicU64::new(0));
        let budget = BudgetTracker::new(10, 0);

        let r = execute_cell_with_fallback(&cell, &reviewer, &budget);

        assert_eq!(r.exit_status, ExitStatus::Error);
        assert_eq!(r.parse_error_class, Some(ParseErrorClass::Truncated));
        assert_eq!(
            r.failure_reason, None,
            "a truncation is not a network failure"
        );
        assert_eq!(
            reviewer.0.load(Ordering::Relaxed),
            1,
            "one reviewer call per truncated cell"
        );
        assert_eq!(budget.snapshot().0, 1, "one call reserved, no more");
    }

    /// Each kind is logged under the reason of the same name, so the audit
    /// log, the stderr report and the kind read alike, and no two kinds share
    /// a reason.
    #[test]
    fn every_call_failure_kind_is_logged_under_its_own_name() {
        for kind in crate::llm_error::LlmErrorKind::ALL {
            let debug = format!("{kind:?}");
            let mut snake = String::new();
            for (i, ch) in debug.chars().enumerate() {
                if ch.is_ascii_uppercase() && i > 0 {
                    snake.push('_');
                }
                snake.push(ch.to_ascii_lowercase());
            }
            assert_eq!(failure_reason_for(kind).as_str(), snake, "{kind:?}");
        }
    }

    /// #761: a failure the client typed keeps its kind and its message all
    /// the way to the cell, even under `.context(..)`; one it did not type
    /// (a malformed answer) is `other`, not a network error it was never
    /// shown to be.
    #[test]
    fn reviewer_failures_keep_their_kind_and_detail() {
        use crate::llm_error::{LlmCallError, LlmErrorKind};
        struct Failing(fn() -> anyhow::Error);
        impl LlmReviewer for Failing {
            fn review(&self, _: &str, _: &str, _: &str) -> anyhow::Result<LlmResponse> {
                Err((self.0)())
            }
        }
        let cell = CellSpec {
            skill: sample_skill("correctness", None, Severity::High),
            model: "test-model".to_owned(),
            file_path: "a.rs".to_owned(),
            file_sha256: "sha".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let run = |f: fn() -> anyhow::Error| {
            execute_cell(&cell, &Failing(f), &BudgetTracker::new(1_000_000, 100))
        };

        let r = run(|| {
            anyhow::Error::new(LlmCallError {
                kind: LlmErrorKind::ProviderAuth,
                status: Some(401),
                message: "Invalid proxy server token passed".to_owned(),
                context: "API Error",
            })
            .context("reviewing a.rs")
        });
        assert_eq!(r.failure_reason, Some(FailureReason::ProviderAuth));
        assert!(
            r.failure_detail
                .as_deref()
                .is_some_and(|d| d.contains("API Error (401): Invalid proxy server token")),
            "{:?}",
            r.failure_detail
        );

        let r = run(|| anyhow::anyhow!("Unexpected API response structure: no content"));
        assert_eq!(r.failure_reason, Some(FailureReason::Other));
        assert!(
            r.failure_detail
                .as_deref()
                .is_some_and(|d| d.contains("Unexpected API response structure"))
        );
    }

    /// #809: the single-prompt path labels a failed call as a cell would.
    #[test]
    fn describe_call_failure_labels_as_a_cell_would() {
        use crate::llm_error::{LlmCallError, LlmErrorKind};
        let budget = anyhow::Error::new(LlmCallError {
            kind: LlmErrorKind::ProviderBudget,
            status: Some(400),
            message: "Budget has been exceeded!".to_owned(),
            context: "API Error",
        });
        let (kind, detail) = describe_call_failure(&budget);
        assert_eq!(kind, "provider_budget");
        assert!(detail.contains("Budget has been exceeded!"), "{detail}");

        let cut = anyhow::Error::new(crate::skill_output::TruncatedResponse {
            model: "m".to_owned(),
            detail: "finish_reason=length".to_owned(),
        });
        assert_eq!(describe_call_failure(&cut).0, "truncated");
        assert_eq!(describe_call_failure(&anyhow::anyhow!("boom")).0, "other");
    }

    /// The provider caches the file-stable system message, so every axis
    /// for one file must be adjacent: files outer, skills inner.
    #[test]
    fn expand_matrix_keeps_every_axis_of_one_file_adjacent() {
        let skills = vec![
            sample_skill("correctness", None, Severity::Critical),
            sample_skill("security", None, Severity::Critical),
        ];
        let files = vec![
            ReviewFile::whole(
                "a.rs".to_owned(),
                "sha-a".to_owned(),
                "fn a() {}".to_owned(),
            ),
            ReviewFile::whole(
                "b.rs".to_owned(),
                "sha-b".to_owned(),
                "fn b() {}".to_owned(),
            ),
        ];
        let cells = expand_matrix(&skills, &files, &default_config());
        let order: Vec<(&str, &str)> = cells
            .iter()
            .map(|c| (c.file_path.as_str(), c.skill.manifest.name.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                ("a.rs", "correctness"),
                ("a.rs", "security"),
                ("b.rs", "correctness"),
                ("b.rs", "security"),
            ]
        );
    }

    /// The integrator reads `llm_confidence`, which only exists if the
    /// axes ask for it; without this the integrator has nothing but None.
    #[test]
    fn output_schema_asks_for_confidence() {
        assert!(
            OUTPUT_SCHEMA.contains("confidence (number 0.0-1.0"),
            "schema must ask the model for a confidence: {OUTPUT_SCHEMA}"
        );
    }

    /// #631: a `test_files_only` axis gets no cell for a non-test file --
    /// no call and no audit row -- and a cell for a file that is test code
    /// by path or by markers, including a `#[cfg(test)]` module inside a
    /// src file.
    #[test]
    fn a_test_only_axis_is_skipped_for_non_test_files() {
        let mut only_tests = sample_skill("testing-antipatterns", None, Severity::High);
        only_tests.manifest.test_files_only = true;
        let skills = vec![
            sample_skill("correctness", None, Severity::Critical),
            only_tests,
        ];
        let files = vec![
            ReviewFile::whole("src/lib.rs".into(), "a".into(), "fn f() {}".into()),
            ReviewFile::whole(
                "src/lib.rs".into(),
                "b".into(),
                "fn f() {}\n#[cfg(test)]\nmod tests {}".into(),
            ),
            ReviewFile::whole("tests/cli.rs".into(), "c".into(), "fn helper() {}".into()),
            ReviewFile::whole(
                "src/git.rs".into(),
                "d".into(),
                "fn save() { repo.commit(\"msg\"); visit(\"x\"); }".into(),
            ),
            ReviewFile::whole(
                "src/Widget.jsx".into(),
                "e".into(),
                "it('renders', () => { render(<Widget />); });".into(),
            ),
        ];
        let cfg = default_config();
        let cells = expand_matrix(&skills, &files, &cfg);
        let per_file: Vec<(String, String)> = cells
            .iter()
            .map(|c| (c.file_sha256.clone(), c.skill.manifest.name.clone()))
            .collect();
        assert_eq!(
            per_file,
            [
                ("a".to_string(), "correctness".to_string()),
                ("b".to_string(), "correctness".to_string()),
                ("b".to_string(), "testing-antipatterns".to_string()),
                ("c".to_string(), "correctness".to_string()),
                ("c".to_string(), "testing-antipatterns".to_string()),
                ("d".to_string(), "correctness".to_string()),
                ("e".to_string(), "correctness".to_string()),
                ("e".to_string(), "testing-antipatterns".to_string()),
            ],
            "`it(` inside `commit(`/`visit(` is not a test; a single-quoted `it('` is"
        );
    }

    #[test]
    fn expand_matrix_is_skills_times_models_not_one_to_one() {
        let skills = vec![
            sample_skill("correctness", None, Severity::Critical),
            sample_skill("security", None, Severity::Critical),
        ];
        let files = vec![ReviewFile::whole(
            "src/main.rs".to_owned(),
            "abc123".to_owned(),
            "fn main() {}".to_owned(),
        )];
        let mut cfg = default_config();
        cfg.global_models = vec!["gpt-5.6".to_owned(), "claude-opus-5".to_owned()];

        let cells = expand_matrix(&skills, &files, &cfg);

        assert_eq!(
            cells.len(),
            4,
            "2 skills x 2 models x 1 file must yield 4 cells, not {}",
            cells.len()
        );
        // Every skill must appear once per model, so position in `skills`
        // cannot identify a cell.
        for name in ["correctness", "security"] {
            let n = cells
                .iter()
                .filter(|c| c.skill.manifest.name == name)
                .count();
            assert_eq!(n, 2, "{name} should have one cell per model");
        }
        assert!(
            cells.len() > skills.len(),
            "cells outnumber skills, so zip(skills) would silently truncate"
        );
    }
    use crate::finding::{FindingBuilder, Severity};
    use crate::skill_audit::{AuditReader, AxisSelectionSource, ExitStatus, FailureReason};
    use crate::skill_manifest::{
        Axis, Capability, CapabilityMode, Prompts, ProviderPrompt, SkillManifest, TrustTier,
    };
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    // -----------------------------------------------------------------------
    // MockReviewer
    // -----------------------------------------------------------------------

    struct MockResponse {
        content: String,
        usage: TokenUsage,
        error: bool,
    }

    struct MockReviewer {
        responses: Mutex<HashMap<String, MockResponse>>,
        default_response: Mutex<Option<MockResponse>>,
    }

    impl MockReviewer {
        fn new() -> Self {
            Self {
                responses: Mutex::new(HashMap::new()),
                default_response: Mutex::new(None),
            }
        }

        fn with_default(content: &str, usage: TokenUsage) -> Self {
            let reviewer = Self::new();
            *reviewer.default_response.lock().unwrap() = Some(MockResponse {
                content: content.to_owned(),
                usage,
                error: false,
            });
            reviewer
        }

        fn with_default_error() -> Self {
            let reviewer = Self::new();
            *reviewer.default_response.lock().unwrap() = Some(MockResponse {
                content: String::new(),
                usage: TokenUsage::default(),
                error: true,
            });
            reviewer
        }

        fn add_response(&self, model: &str, content: &str, usage: TokenUsage) {
            self.responses.lock().unwrap().insert(
                model.to_owned(),
                MockResponse {
                    content: content.to_owned(),
                    usage,
                    error: false,
                },
            );
        }

        fn add_error_response(&self, model: &str) {
            self.responses.lock().unwrap().insert(
                model.to_owned(),
                MockResponse {
                    content: String::new(),
                    usage: TokenUsage::default(),
                    error: true,
                },
            );
        }
    }

    impl LlmReviewer for MockReviewer {
        fn review(
            &self,
            _prompt: &str,
            model: &str,
            _system_prompt: &str,
        ) -> anyhow::Result<LlmResponse> {
            let responses = self.responses.lock().unwrap();
            if let Some(resp) = responses.get(model) {
                if resp.error {
                    return Err(anyhow::anyhow!("mock error for model {}", model));
                }
                return Ok(LlmResponse {
                    content: resp.content.clone(),
                    usage: Some(resp.usage.clone()),
                });
            }
            drop(responses);

            let default = self.default_response.lock().unwrap();
            if let Some(ref resp) = *default {
                if resp.error {
                    return Err(anyhow::anyhow!("mock default error"));
                }
                return Ok(LlmResponse {
                    content: resp.content.clone(),
                    usage: Some(resp.usage.clone()),
                });
            }

            Ok(LlmResponse {
                content: "[]".to_owned(),
                usage: Some(TokenUsage::default()),
            })
        }
    }

    // -----------------------------------------------------------------------
    // sample_skill helper
    // -----------------------------------------------------------------------

    fn sample_skill(
        name: &str,
        preferred_model: Option<&str>,
        max_severity: Severity,
    ) -> LoadedSkill {
        LoadedSkill {
            manifest: SkillManifest {
                name: name.to_owned(),
                version: "1.0.0".to_owned(),
                display_name: format!("Test {name}"),
                description: "A test skill.".to_owned(),
                preferred_model: preferred_model.map(String::from),
                fallback_models: None,
                calibration_namespace: None,
                axis: Axis::Security,
                max_severity,
                target_findings: None,
                test_files_only: false,
                capability: Capability {
                    mode: CapabilityMode::Pure,
                },
                prompts: Prompts {
                    primary: "Review for issues.".to_owned(),
                    anthropic: None,
                    openai: None,
                    google: None,
                },
                checklist: vec![],
                ast_rules: vec![],
                context7: None,
            },
            trust_tier: TrustTier::Bundled,
            origin: crate::skill_manifest::SkillOrigin::Embedded,
            source_path: PathBuf::from(format!("/skills/{name}.toml")),
            manifest_sha256: "a".repeat(64),
        }
    }

    fn sample_skill_with_fallbacks(
        name: &str,
        preferred_model: Option<&str>,
        fallback_models: Vec<String>,
        max_severity: Severity,
    ) -> LoadedSkill {
        let mut skill = sample_skill(name, preferred_model, max_severity);
        skill.manifest.fallback_models = Some(fallback_models);
        skill
    }

    /// Build a mock LLM response in the shape the skill PROMPTS actually
    /// request -- title/description/severity/category/line_start/line_end/
    /// evidence, and nothing else.
    ///
    /// This previously serialized an internal `Finding` via `FindingBuilder`
    /// and fed it back to the parser, so every executor test round-tripped
    /// `Finding -> JSON -> Finding` and passed trivially. That blind spot is
    /// why nothing caught the parser targeting `Finding` (whose `source`,
    /// `evidence`, `calibrator_action` and `similar_precedent` have no serde
    /// default) instead of `LlmFinding`: real model output failed as
    /// `wrong_schema` while the suite stayed green. Keep this emitting only
    /// prompt-declared fields -- if it drifts back toward `Finding`, these
    /// tests stop protecting anything.
    fn make_finding_json(title: &str) -> String {
        serde_json::json!({
            "title": title,
            "description": "mock finding body",
            "severity": "high",
            "category": "security",
            "line_start": 10,
            "line_end": 20,
            "evidence": ["mock evidence line"],
        })
        .to_string()
    }

    fn make_findings_json(titles: &[&str]) -> String {
        let items: Vec<String> = titles.iter().map(|t| make_finding_json(t)).collect();
        format!("[{}]", items.join(","))
    }

    fn default_config() -> SkillExecutorConfig {
        SkillExecutorConfig {
            run_id: "test-run-001".to_owned(),
            axis_selection_source: AxisSelectionSource::Default,
            global_models: vec!["gpt-5.4".to_owned()],
            ensemble_pool: vec!["gpt-5.4".to_owned(), "claude-opus-4-7".to_owned()],
            ensemble: false,
            max_tokens_per_review: 0,
            max_calls_per_review: 0,
            audit_writer: None,
            whole_diff: None,
            warmup: Arc::default(),
        }
    }

    /// Records every prompt it is given and answers with no findings.
    struct CapturingReviewer {
        prompts: Mutex<Vec<String>>,
    }

    impl LlmReviewer for CapturingReviewer {
        fn review(
            &self,
            prompt: &str,
            _model: &str,
            _system_prompt: &str,
        ) -> anyhow::Result<LlmResponse> {
            // System first, then user: the order test reads positions across both.
            self.prompts
                .lock()
                .unwrap()
                .push(format!("{_system_prompt}\n{prompt}"));
            Ok(LlmResponse {
                content: "[]".to_owned(),
                usage: Some(TokenUsage::default()),
            })
        }
    }

    /// With no context the prompt carries no `<review_context>` at all; with
    /// one, the block precedes the code, and both precede the axis's
    /// `<skill_instructions>`.
    #[test]
    fn execute_cell_places_context_before_code_or_omits_it() {
        let skill = sample_skill("correctness", None, Severity::High);
        let mut cell = CellSpec {
            skill,
            model: "test-model".to_owned(),
            file_path: "a.rs".to_owned(),
            file_sha256: "sha".to_owned(),
            code: "fn a() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let reviewer = CapturingReviewer {
            prompts: Mutex::new(Vec::new()),
        };
        let budget = BudgetTracker::new(10, 1_000_000);
        execute_cell(&cell, &reviewer, &budget);
        cell.context = Some(
            "<hydration_context>\nCalled function signatures:\n- fn b()\n</hydration_context>\n"
                .to_owned(),
        );
        execute_cell(&cell, &reviewer, &budget);
        let captured = reviewer.prompts.lock().unwrap();
        assert_eq!(captured.len(), 2);
        // The base prompt's prose names the tags; look only past it.
        let prompts: Vec<&str> = captured
            .iter()
            .map(|p| &p[BASE_SYSTEM_PROMPT.len()..])
            .collect();
        assert!(
            !prompts[0].contains("<review_context>"),
            "no context, no block:\n{}",
            prompts[0]
        );
        let ctx = prompts[1]
            .find("<review_context>")
            .expect("context block present");
        let code = prompts[1]
            .find("<code_to_review>")
            .expect("code block present");
        let skill_start = prompts[1]
            .find("<skill_instructions>")
            .expect("skill block present");
        assert!(
            ctx < code && code < skill_start,
            "order must be context, code, skill (file-stable prefix first):\n{}",
            prompts[1]
        );
        assert!(prompts[1].contains("- fn b()"));
    }

    fn sample_files() -> Vec<ReviewFile> {
        vec![ReviewFile::whole(
            "src/main.rs".to_owned(),
            "abc123".to_owned(),
            "fn main() {}".to_owned(),
        )]
    }

    fn sample_usage() -> TokenUsage {
        TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 50,
            cached_tokens: 10,
        }
    }

    // =======================================================================
    // Matrix expansion tests
    // =======================================================================

    #[test]
    fn single_skill_single_model_single_file() {
        let skills = vec![sample_skill("security", None, Severity::Critical)];
        let files = sample_files();
        let config = default_config();
        let cells = expand_matrix(&skills, &files, &config);
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].model, "gpt-5.4");
        assert_eq!(cells[0].file_path, "src/main.rs");
    }

    #[test]
    fn preferred_model_overrides_global() {
        let skills = vec![sample_skill(
            "security",
            Some("claude-opus-4-7"),
            Severity::Critical,
        )];
        let files = sample_files();
        let config = default_config();
        let cells = expand_matrix(&skills, &files, &config);
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].model, "claude-opus-4-7");
    }

    #[test]
    fn ensemble_expands_unpinned_skills() {
        let skills = vec![sample_skill("security", None, Severity::Critical)];
        let files = sample_files();
        let mut config = default_config();
        config.ensemble = true;
        let cells = expand_matrix(&skills, &files, &config);
        assert_eq!(cells.len(), 2);
        let models: Vec<&str> = cells.iter().map(|c| c.model.as_str()).collect();
        assert!(models.contains(&"gpt-5.4"));
        assert!(models.contains(&"claude-opus-4-7"));
    }

    #[test]
    fn ensemble_pinned_skill_not_expanded() {
        let skills = vec![sample_skill(
            "security",
            Some("gemini-2.5-pro"),
            Severity::Critical,
        )];
        let files = sample_files();
        let mut config = default_config();
        config.ensemble = true;
        let cells = expand_matrix(&skills, &files, &config);
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].model, "gemini-2.5-pro");
    }

    #[test]
    fn multiple_files_multiplies() {
        let skills = vec![
            sample_skill("security", None, Severity::Critical),
            sample_skill("performance", None, Severity::High),
        ];
        let files = vec![
            ReviewFile::whole("a.rs".to_owned(), "sha1".to_owned(), "code1".to_owned()),
            ReviewFile::whole("b.rs".to_owned(), "sha2".to_owned(), "code2".to_owned()),
        ];
        let config = default_config();
        let cells = expand_matrix(&skills, &files, &config);
        assert_eq!(cells.len(), 4);
    }

    #[test]
    fn empty_skills_empty_matrix() {
        let skills: Vec<LoadedSkill> = vec![];
        let files = sample_files();
        let config = default_config();
        let cells = expand_matrix(&skills, &files, &config);
        assert!(cells.is_empty());
    }

    // =======================================================================
    // Cell execution tests
    // =======================================================================

    #[test]
    fn valid_json_array_produces_findings() {
        let json = make_findings_json(&["SQL injection"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Ok);
        assert_eq!(result.findings.len(), 1);
        assert_eq!(result.findings[0].title, "SQL injection");
    }

    #[test]
    fn empty_response_returns_parse_error() {
        let reviewer = MockReviewer::with_default("", sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Error);
        assert_eq!(result.parse_error_class, Some(ParseErrorClass::Empty));
    }

    #[test]
    fn invalid_json_returns_parse_error() {
        let reviewer = MockReviewer::with_default("not json at all", sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Error);
        assert_eq!(result.parse_error_class, Some(ParseErrorClass::NotJson));
        // #865: the cell keeps what the model sent, and a fallback's warning
        // carries it too.
        assert_eq!(result.failure_detail.as_deref(), Some("not json at all"));
        let note = fallback_note(&result, "gpt-5.5");
        assert!(
            note.ends_with("failed (not_json); used fallback gpt-5.5: not json at all"),
            "{note}"
        );
    }

    #[test]
    fn severity_clamped_above_max() {
        let json = make_findings_json(&["Critical finding"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skill = sample_skill("security", None, Severity::Medium);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Ok);
        assert_eq!(result.findings.len(), 1);
        assert_eq!(result.findings[0].severity, Severity::Medium);
        assert_eq!(
            result.findings[0].clamped_from_severity,
            Some(Severity::High)
        );
        assert_eq!(result.findings_clamped, 1);
    }

    #[test]
    fn findings_tagged_with_identity() {
        let json = make_findings_json(&["Test finding"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.findings.len(), 1);
        assert_eq!(
            result.findings[0].originating_skill.as_deref(),
            Some("security")
        );
        assert_eq!(result.findings[0].skill_version.as_deref(), Some("1.0.0"));
        assert_eq!(
            result.findings[0].manifest_sha256.as_deref(),
            Some(&"a".repeat(64)[..])
        );
        assert!(result.findings[0].prompt_family.is_some());
        assert!(result.findings[0].skill_run_id.is_some());
    }

    #[test]
    fn output_sanitized() {
        // Prompt-shaped response carrying ANSI escapes in the title. Built as
        // raw JSON, not by serializing a `Finding` -- see make_finding_json.
        let json = serde_json::json!([{
            "title": "\u{1b}[31mRed Alert\u{1b}[0m",
            "description": "mock finding body",
            "severity": "high",
            "category": "security",
            "line_start": 1,
            "line_end": 1,
            "evidence": [],
        }])
        .to_string();
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Ok);
        assert_eq!(result.findings.len(), 1);
        assert!(
            !result.findings[0].title.contains("\x1b["),
            "ANSI escapes must be stripped from title"
        );
        assert_eq!(result.findings[0].title, "Red Alert");
    }

    #[test]
    fn prompt_uses_family_override() {
        let mut skill = sample_skill("security", None, Severity::Critical);
        skill.manifest.prompts.anthropic = Some(ProviderPrompt {
            override_prompt: Some("Anthropic-specific prompt.".to_owned()),
        });

        let prompts = manifest_prompts_to_skill_prompts(&skill.manifest.prompts);
        let family = model_family::detect_family("claude-opus-4-7");
        let selected = select_prompt(&prompts, family);
        assert_eq!(selected, "Anthropic-specific prompt.");
    }

    #[test]
    fn budget_exhausted_returns_cap_hit() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(1, 0);
        // Use the one allowed call
        let _ = execute_cell(&cell, &reviewer, &budget);
        // Second call should be budget-capped
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Error);
        assert_eq!(result.failure_reason, Some(FailureReason::BudgetCapHit));
    }

    // =======================================================================
    // Fallback tests
    // =======================================================================

    #[test]
    fn primary_succeeds_no_fallback() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::new();
        reviewer.add_response("gpt-5.4", &json, sample_usage());
        let skill = sample_skill_with_fallbacks(
            "security",
            None,
            vec!["claude-opus-4-7".to_owned()],
            Severity::Critical,
        );
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell_with_fallback(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Ok);
        assert!(!result.model_was_fallback);
        assert_eq!(result.actual_model, "gpt-5.4");
    }

    #[test]
    fn primary_fails_fallback_succeeds() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::new();
        reviewer.add_error_response("gpt-5.4");
        reviewer.add_response("claude-opus-4-7", &json, sample_usage());
        let skill = sample_skill_with_fallbacks(
            "security",
            None,
            vec!["claude-opus-4-7".to_owned()],
            Severity::Critical,
        );
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell_with_fallback(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Ok);
        assert!(result.model_was_fallback);
        assert_eq!(result.actual_model, "claude-opus-4-7");
    }

    /// The recovery note names the configured model, not the last fallback
    /// that failed before one succeeded.
    #[test]
    fn recovery_note_names_the_configured_model_after_several_fallbacks() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::new();
        reviewer.add_error_response("gpt-5.4");
        reviewer.add_error_response("claude-opus-4-7");
        reviewer.add_response("gemini-2.5-pro", &json, sample_usage());
        let cell = CellSpec {
            skill: sample_skill_with_fallbacks(
                "security",
                None,
                vec!["claude-opus-4-7".to_owned(), "gemini-2.5-pro".to_owned()],
                Severity::Critical,
            ),
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let (r, note) = run_with_fallback(&cell, &reviewer, &BudgetTracker::new(0, 0));
        assert_eq!(r.actual_model, "gemini-2.5-pro");
        let note = note.expect("a recovered cell is announced");
        assert!(
            note.contains("security/gpt-5.4 failed")
                && note.contains("used fallback gemini-2.5-pro"),
            "{note}"
        );
    }

    #[test]
    fn all_fail_returns_last_error() {
        let reviewer = MockReviewer::new();
        reviewer.add_error_response("gpt-5.4");
        reviewer.add_error_response("claude-opus-4-7");
        reviewer.add_error_response("gemini-2.5-pro");
        let skill = sample_skill_with_fallbacks(
            "security",
            None,
            vec!["claude-opus-4-7".to_owned(), "gemini-2.5-pro".to_owned()],
            Severity::Critical,
        );
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell_with_fallback(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Error);
    }

    /// #761: a fallback model is called on the same key, so after a spent
    /// budget or a rejected key it can only fail the same way (and, on a
    /// budget, spend the next call). It is skipped, as for quorum's own cap.
    #[test]
    fn no_fallback_after_a_provider_budget_or_auth_failure() {
        use crate::llm_error::{LlmCallError, LlmErrorKind};
        struct PrimaryFails {
            kind: LlmErrorKind,
            fallback_calls: Mutex<u32>,
        }
        impl LlmReviewer for PrimaryFails {
            fn review(&self, _: &str, model: &str, _: &str) -> anyhow::Result<LlmResponse> {
                if model == "gpt-5.4" {
                    return Err(LlmCallError {
                        kind: self.kind,
                        status: Some(400),
                        message: "no".to_owned(),
                        context: "API Error",
                    }
                    .into());
                }
                *self.fallback_calls.lock().unwrap() += 1;
                Ok(LlmResponse {
                    content: "[]".to_owned(),
                    usage: None,
                })
            }
        }
        for (kind, reason) in [
            (LlmErrorKind::ProviderBudget, FailureReason::ProviderBudget),
            (LlmErrorKind::ProviderAuth, FailureReason::ProviderAuth),
        ] {
            let reviewer = PrimaryFails {
                kind,
                fallback_calls: Mutex::new(0),
            };
            let cell = CellSpec {
                skill: sample_skill_with_fallbacks(
                    "security",
                    None,
                    vec!["claude-opus-4-7".to_owned()],
                    Severity::Critical,
                ),
                model: "gpt-5.4".to_owned(),
                file_path: "src/main.rs".to_owned(),
                file_sha256: "abc123".to_owned(),
                code: "fn main() {}".to_owned(),
                focus: None,
                context: None,
                whole_diff: None,
                axis_docs: None,
                file_axes: vec![],
            };
            let r = execute_cell_with_fallback(&cell, &reviewer, &BudgetTracker::new(0, 0));
            assert_eq!(r.failure_reason, Some(reason), "{kind:?}");
            assert_eq!(*reviewer.fallback_calls.lock().unwrap(), 0, "{kind:?}");
        }
    }

    /// #777: a key refused for one model may reach another, so the fallback
    /// is tried and its answer used, as it was before #761.
    #[test]
    fn a_model_access_refusal_still_tries_the_fallback() {
        use crate::llm_error::{LlmCallError, LlmErrorKind};
        struct PrimaryRefused;
        impl LlmReviewer for PrimaryRefused {
            fn review(&self, _: &str, model: &str, _: &str) -> anyhow::Result<LlmResponse> {
                if model == "gpt-5.4" {
                    return Err(LlmCallError {
                        kind: LlmErrorKind::ProviderModelAccess,
                        status: Some(401),
                        message: "key not allowed to access model".to_owned(),
                        context: "API Error",
                    }
                    .into());
                }
                Ok(LlmResponse {
                    content: make_findings_json(&["Finding"]),
                    usage: Some(sample_usage()),
                })
            }
        }
        let cell = CellSpec {
            skill: sample_skill_with_fallbacks(
                "security",
                None,
                vec!["claude-opus-4-7".to_owned()],
                Severity::Critical,
            ),
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let (r, note) = run_with_fallback(&cell, &PrimaryRefused, &BudgetTracker::new(0, 0));
        assert_eq!(r.exit_status, ExitStatus::Ok);
        assert!(r.model_was_fallback);
        assert_eq!(r.actual_model, "claude-opus-4-7");
        assert!(
            note.is_some_and(|n| n.contains("(provider_model_access)")),
            "the recovery is announced with the kind"
        );
    }

    #[test]
    fn no_fallback_models_no_retry() {
        let reviewer = MockReviewer::with_default_error();
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(0, 0);
        let result = execute_cell_with_fallback(&cell, &reviewer, &budget);
        assert_eq!(result.exit_status, ExitStatus::Error);
    }

    // =======================================================================
    // Budget tests
    // =======================================================================

    #[test]
    fn calls_cap_enforced() {
        let budget = BudgetTracker::new(2, 0);
        assert!(budget.try_reserve_call().is_ok());
        assert!(budget.try_reserve_call().is_ok());
        assert!(budget.try_reserve_call().is_err());
        let (calls, _) = budget.snapshot();
        assert_eq!(calls, 2);
    }

    #[test]
    fn tokens_cap_zero_unlimited() {
        let budget = BudgetTracker::new(0, 0);
        for _ in 0..100 {
            assert!(budget.try_reserve_call().is_ok());
        }
        budget.record_tokens(1_000_000);
        assert!(!budget.tokens_exceeded());
    }

    #[test]
    fn tracker_atomic_increment() {
        let budget = BudgetTracker::new(0, 0);
        budget.record_tokens(100);
        budget.record_tokens(200);
        let (_, tokens) = budget.snapshot();
        assert_eq!(tokens, 300);
    }

    #[test]
    fn exhausted_sets_failure_reason() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let budget = BudgetTracker::new(1, 0);
        let _ = execute_cell(&cell, &reviewer, &budget);
        let result = execute_cell(&cell, &reviewer, &budget);
        assert_eq!(result.failure_reason, Some(FailureReason::BudgetCapHit));
        assert_eq!(result.exit_status, ExitStatus::Error);
    }

    // =======================================================================
    // Audit record tests
    // =======================================================================

    #[test]
    fn record_populated_from_result() {
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let result = CellResult {
            skill_name: "security".to_owned(),
            skill_run_id: "run-123".to_owned(),
            findings: vec![FindingBuilder::new().build()],
            usage: TokenUsage {
                prompt_tokens: 100,
                completion_tokens: 50,
                cached_tokens: 10,
            },
            duration_ms: 2500,
            model_was_fallback: false,
            actual_model: "gpt-5.4".to_owned(),
            exit_status: ExitStatus::Ok,
            failure_reason: None,
            failure_detail: None,
            parse_error_class: None,
            findings_clamped: 0,
            prompt_sha256: "sha-prompt".to_owned(),
            prompt_family: "openai".to_owned(),
        };
        let config = default_config();
        let record = build_invocation_record(&cell, &result, &config);
        assert_eq!(record.skill_run_id, "run-123");
        assert_eq!(record.run_id, "test-run-001");
        assert_eq!(record.skill_name, "security");
        assert_eq!(record.model, "gpt-5.4");
        assert_eq!(record.tokens_in, 100);
        assert_eq!(record.tokens_out, 50);
        assert_eq!(record.tokens_cache_read, 10);
        assert_eq!(record.duration_ms, 2500);
        assert_eq!(record.findings_emitted, 1);
        assert_eq!(record.exit_status, ExitStatus::Ok);
        assert_eq!(record.trust_tier, "bundled");
        assert_eq!(record.capability_mode, "pure");
    }

    #[test]
    fn record_failure_fields() {
        let skill = sample_skill("security", None, Severity::Critical);
        let cell = CellSpec {
            skill,
            model: "gpt-5.4".to_owned(),
            file_path: "src/main.rs".to_owned(),
            file_sha256: "abc123".to_owned(),
            code: "fn main() {}".to_owned(),
            focus: None,
            context: None,
            whole_diff: None,
            axis_docs: None,
            file_axes: vec![],
        };
        let result = CellResult {
            skill_name: "security".to_owned(),
            skill_run_id: "run-456".to_owned(),
            findings: vec![],
            usage: TokenUsage::default(),
            duration_ms: 100,
            model_was_fallback: false,
            actual_model: "gpt-5.4".to_owned(),
            exit_status: ExitStatus::Error,
            failure_reason: Some(FailureReason::ModelTimeout),
            failure_detail: None,
            parse_error_class: Some(ParseErrorClass::Truncated),
            findings_clamped: 0,
            prompt_sha256: String::new(),
            prompt_family: String::new(),
        };
        let config = default_config();
        let record = build_invocation_record(&cell, &result, &config);
        assert_eq!(record.exit_status, ExitStatus::Error);
        assert_eq!(record.failure_reason, Some(FailureReason::ModelTimeout));
        assert_eq!(record.parse_error_class, Some(ParseErrorClass::Truncated));
    }

    #[test]
    fn execute_matrix_writes_records() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("invocations.jsonl");
        let writer = Arc::new(AuditWriter::<SkillInvocationRecord>::new(
            audit_path.clone(),
        ));

        let json = make_findings_json(&["Finding A"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skills = vec![sample_skill("security", None, Severity::Critical)];
        let files = sample_files();
        let mut config = default_config();
        config.audit_writer = Some(writer);

        let results = execute_matrix(&skills, &files, &reviewer, &config);
        assert_eq!(results.len(), 1);

        let reader = AuditReader::<SkillInvocationRecord>::new(audit_path);
        let (records, stats) = reader.load_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(stats.parsed_ok, 1);
        assert_eq!(records[0].skill_name, "security");
    }

    // =======================================================================
    // Full matrix tests
    // =======================================================================

    #[test]
    fn execute_matrix_collects_all_results() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skills = vec![
            sample_skill("security", None, Severity::Critical),
            sample_skill("performance", None, Severity::High),
        ];
        let files = sample_files();
        let config = default_config();
        let results = execute_matrix(&skills, &files, &reviewer, &config);
        assert_eq!(results.len(), 2);
        for r in &results {
            assert_eq!(r.exit_status, ExitStatus::Ok);
            assert_eq!(r.findings.len(), 1);
        }
    }

    #[test]
    fn execute_matrix_budget_stops_early() {
        let json = make_findings_json(&["Finding"]);
        let reviewer = MockReviewer::with_default(&json, sample_usage());
        let skills = vec![
            sample_skill("security", None, Severity::Critical),
            sample_skill("performance", None, Severity::High),
            sample_skill("correctness", None, Severity::Medium),
        ];
        let files = sample_files();
        let mut config = default_config();
        config.max_calls_per_review = 1;
        let results = execute_matrix(&skills, &files, &reviewer, &config);
        assert_eq!(results.len(), 3);
        // First should succeed, rest should be budget-capped
        assert_eq!(results[0].exit_status, ExitStatus::Ok);
        assert_eq!(results[1].exit_status, ExitStatus::Error);
        assert_eq!(results[1].failure_reason, Some(FailureReason::BudgetCapHit));
        assert_eq!(results[2].exit_status, ExitStatus::Error);
        assert_eq!(results[2].failure_reason, Some(FailureReason::BudgetCapHit));
    }

    #[test]
    fn execute_matrix_empty_input() {
        let reviewer = MockReviewer::new();
        let config = default_config();
        let results = execute_matrix(&[], &[], &reviewer, &config);
        assert!(results.is_empty());
    }

    // =======================================================================
    // Helper function unit tests
    // =======================================================================

    #[test]
    fn manifest_prompts_conversion_primary_only() {
        let prompts = Prompts {
            primary: "base prompt".to_owned(),
            anthropic: None,
            openai: None,
            google: None,
        };
        let sp = manifest_prompts_to_skill_prompts(&prompts);
        assert_eq!(sp.primary, "base prompt");
        assert!(sp.anthropic.is_none());
        assert!(sp.openai.is_none());
        assert!(sp.google.is_none());
    }

    #[test]
    fn manifest_prompts_conversion_with_overrides() {
        let prompts = Prompts {
            primary: "base prompt".to_owned(),
            anthropic: Some(ProviderPrompt {
                override_prompt: Some("anthropic text".to_owned()),
            }),
            openai: Some(ProviderPrompt {
                override_prompt: Some("openai text".to_owned()),
            }),
            google: None,
        };
        let sp = manifest_prompts_to_skill_prompts(&prompts);
        assert_eq!(
            sp.anthropic.as_ref().unwrap().override_text,
            "anthropic text"
        );
        assert_eq!(sp.openai.as_ref().unwrap().override_text, "openai text");
        assert!(sp.google.is_none());
    }

    #[test]
    fn clamp_findings_reduces_severity() {
        let mut findings = vec![
            FindingBuilder::new().severity(Severity::Critical).build(),
            FindingBuilder::new().severity(Severity::High).build(),
            FindingBuilder::new().severity(Severity::Low).build(),
        ];
        let clamped = clamp_findings(&mut findings, &Severity::Medium);
        assert_eq!(clamped, 2);
        assert_eq!(findings[0].severity, Severity::Medium);
        assert_eq!(findings[0].clamped_from_severity, Some(Severity::Critical));
        assert_eq!(findings[1].severity, Severity::Medium);
        assert_eq!(findings[1].clamped_from_severity, Some(Severity::High));
        assert_eq!(findings[2].severity, Severity::Low);
        assert!(findings[2].clamped_from_severity.is_none());
    }

    #[test]
    fn tag_findings_sets_all_fields() {
        let skill = sample_skill("my-skill", None, Severity::Critical);
        let mut findings = vec![FindingBuilder::new().build()];
        tag_findings(&mut findings, &skill, ModelFamily::OpenAi, "run-42");
        assert_eq!(findings[0].originating_skill.as_deref(), Some("my-skill"));
        assert_eq!(findings[0].skill_version.as_deref(), Some("1.0.0"));
        assert_eq!(
            findings[0].manifest_sha256.as_deref(),
            Some(&"a".repeat(64)[..])
        );
        assert_eq!(findings[0].prompt_family.as_deref(), Some("openai"));
        assert_eq!(findings[0].skill_run_id.as_deref(), Some("run-42"));
    }

    #[test]
    fn sanitize_finding_fields_strips_ansi() {
        let mut findings = vec![
            FindingBuilder::new()
                .title("\x1b[31mBad\x1b[0m")
                .description("\x1b[1mBold\x1b[0m")
                .suggested_fix("\x1b[32mFix\x1b[0m")
                .reasoning("\x1b[33mWhy\x1b[0m")
                .canonical_pattern("\x1b[34mPat\x1b[0m")
                .based_on_excerpt("\x1b[35mExc\x1b[0m")
                .evidence("\x1b[36mEv\x1b[0m")
                .build(),
        ];
        sanitize_finding_fields(&mut findings);
        assert_eq!(findings[0].title, "Bad");
        assert_eq!(findings[0].description, "Bold");
        assert_eq!(findings[0].suggested_fix.as_deref(), Some("Fix"));
        assert_eq!(findings[0].reasoning.as_deref(), Some("Why"));
        assert_eq!(findings[0].canonical_pattern.as_deref(), Some("Pat"));
        assert_eq!(findings[0].based_on_excerpt.as_deref(), Some("Exc"));
        assert_eq!(findings[0].evidence[0], "Ev");
    }

    // =======================================================================
    // #766: what the assembled prompt says about finding fields and severity
    // =======================================================================

    use std::collections::BTreeSet;

    /// Records the (system, user) message pair of every call.
    struct PairCapturingReviewer {
        calls: Mutex<Vec<(String, String)>>,
    }

    impl LlmReviewer for PairCapturingReviewer {
        fn review(
            &self,
            prompt: &str,
            _model: &str,
            system_prompt: &str,
        ) -> anyhow::Result<LlmResponse> {
            self.calls
                .lock()
                .unwrap()
                .push((system_prompt.to_owned(), prompt.to_owned()));
            Ok(LlmResponse {
                content: "[]".to_owned(),
                usage: Some(TokenUsage::default()),
            })
        }
    }

    /// One model per prompt family, so every variant of every manifest
    /// (primary, anthropic, openai, google) is assembled.
    const ONE_MODEL_PER_FAMILY: [&str; 4] = [
        "some-unknown-model",
        "claude-opus-4-7",
        "gpt-5.4",
        "gemini-2.5-pro",
    ];

    /// Assemble the real prompt, through `execute_cell`, for every bundled
    /// skill under every prompt family: (skill, model, system, user).
    fn bundled_prompts() -> Vec<(LoadedSkill, &'static str, String, String)> {
        let empty = tempfile::tempdir().unwrap();
        let skills = crate::skill_manifest::load_skills(empty.path(), empty.path()).unwrap();
        assert_eq!(
            skills.len(),
            crate::skill_manifest::embedded_skill_names().len(),
            "every bundled skill must be assembled"
        );
        let mut out = Vec::new();
        for skill in skills {
            for model in ONE_MODEL_PER_FAMILY {
                let cell = CellSpec {
                    skill: skill.clone(),
                    model: model.to_owned(),
                    file_path: "a.rs".to_owned(),
                    file_sha256: "sha".to_owned(),
                    code: "fn a() {}".to_owned(),
                    focus: None,
                    context: None,
                    whole_diff: None,
                    axis_docs: None,
                    file_axes: vec![],
                };
                let reviewer = PairCapturingReviewer {
                    calls: Mutex::new(Vec::new()),
                };
                execute_cell(&cell, &reviewer, &BudgetTracker::new(0, 0));
                let (system, user) = reviewer.calls.lock().unwrap().pop().expect("one call");
                out.push((skill.clone(), model, system, user));
            }
        }
        out
    }

    /// The leading identifier of a field-list item: `"title": string`,
    /// `category "security"` and `evidence array` all name one field.
    fn leading_field(item: &str) -> Option<String> {
        let ident: String = item
            .trim()
            .trim_start_matches('"')
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '_')
            .collect();
        (!ident.is_empty()).then_some(ident)
    }

    /// Fields of an inline list (`title (..), description, ... evidence.`):
    /// parenthesised glosses dropped, the list ends at the first full stop.
    fn inline_fields(list: &str) -> BTreeSet<String> {
        let unglossed = regex::Regex::new(r"\([^)]*\)")
            .unwrap()
            .replace_all(list, "");
        let list = unglossed.split('.').next().unwrap_or("");
        list.split(',').filter_map(leading_field).collect()
    }

    /// The fields a skill's own text names. Every bundled variant ends with a
    /// field list introduced by `For each ...:` or `JSON (object) per
    /// finding:`, written either as `- field: gloss` bullets or inline.
    fn skill_named_fields(skill_text: &str) -> BTreeSet<String> {
        let intro =
            regex::Regex::new(r"(?m)^(For each [^:\n]*|JSON (?:object )?per finding):").unwrap();
        let m = intro
            .find_iter(skill_text)
            .last()
            .unwrap_or_else(|| panic!("no field list in skill text:\n{skill_text}"));
        let rest = &skill_text[m.end()..];
        let (same_line, following) = rest.split_once('\n').unwrap_or((rest, ""));
        if !same_line.trim().is_empty() {
            return inline_fields(same_line);
        }
        let mut fields = BTreeSet::new();
        for line in following.lines().take_while(|l| l.starts_with("- ")) {
            let item = &line[2..];
            let head = item.split_once(':').map_or(item, |(h, _)| h);
            fields.extend(head.split([',', '/']).filter_map(leading_field));
        }
        fields
    }

    /// The common output schema's (required, optional) fields.
    fn schema_fields() -> (BTreeSet<String>, BTreeSet<String>) {
        let after = |marker: &str| {
            let (_, rest) = OUTPUT_SCHEMA
                .split_once(marker)
                .unwrap_or_else(|| panic!("schema lost {marker:?}: {OUTPUT_SCHEMA}"));
            inline_fields(rest)
        };
        (after("required fields:"), after("optional field:"))
    }

    /// #766: the correctness openai variant said findings have "exactly these
    /// fields" (no confidence) while the schema said each finding "must have
    /// ... confidence" and then "omit if unsure". The parser (`LlmFinding`)
    /// requires the six scalar fields, defaults `evidence`, and treats
    /// `confidence` as optional. One statement now: the schema lists the
    /// required fields and the one optional field, and every skill variant
    /// names exactly the required ones, without claiming the list is closed.
    #[test]
    fn every_bundled_skill_names_the_schemas_required_fields() {
        let (required, optional) = schema_fields();
        assert_eq!(
            optional,
            ["confidence".to_owned()].into(),
            "confidence is the schema's one optional field: {OUTPUT_SCHEMA}"
        );
        assert!(
            required.is_disjoint(&optional),
            "a field is required or optional, not both: {OUTPUT_SCHEMA}"
        );
        for (skill, model, _system, user) in bundled_prompts() {
            let start = user.find("<skill_instructions>").unwrap();
            let end = user.find("</skill_instructions>").unwrap();
            let skill_text = &user[start..end];
            let named = skill_named_fields(skill_text);
            assert_eq!(
                named, required,
                "{} ({model}): skill fields differ from the schema's required fields",
                skill.manifest.name
            );
            assert!(
                !skill_text.contains("exactly these fields"),
                "{} ({model}): a closed field list contradicts the optional confidence",
                skill.manifest.name
            );
            assert!(
                user[end..].contains(OUTPUT_SCHEMA),
                "{} ({model}): the schema follows the skill text",
                skill.manifest.name
            );
        }
    }

    /// #766: the base prompt cites "the declared ceiling for this skill", so
    /// the ceiling must actually be declared: in the executor-written part of
    /// the user message (after `</skill_instructions>`, never inside the
    /// skill's own text), on the line the base prompt points at by its label,
    /// naming the manifest's `max_severity` and no severity above it.
    #[test]
    fn assembled_prompt_states_the_skill_severity_ceiling() {
        let pointer = format!("\"{SEVERITY_CEILING_LABEL}\" line after the output schema");
        assert!(
            BASE_SYSTEM_PROMPT.contains(&pointer),
            "the base prompt must point at the sent ceiling line ({pointer:?})"
        );
        let all = [
            Severity::Info,
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ];
        for (skill, model, system, user) in bundled_prompts() {
            let max = &skill.manifest.max_severity;
            let name = &skill.manifest.name;
            assert!(system.starts_with(BASE_SYSTEM_PROMPT));
            let executor_part = &user[user.find("</skill_instructions>").unwrap()..];
            let line = executor_part
                .lines()
                .find(|l| l.starts_with(SEVERITY_CEILING_LABEL))
                .unwrap_or_else(|| panic!("{name} ({model}): no ceiling sent:\n{executor_part}"));
            // Whole words, so "higher" does not read as "high".
            let words: BTreeSet<&str> = line.split(|c: char| !c.is_ascii_alphabetic()).collect();
            assert!(
                words.contains(max.as_str()),
                "{name} ({model}): ceiling line lacks {max:?}: {line}"
            );
            for above in all.iter().filter(|s| *s > max) {
                assert!(
                    !words.contains(above.as_str()),
                    "{name} ({model}): ceiling line names {above:?} above {max:?}: {line}"
                );
            }
        }
    }

    // =======================================================================
    // #888: the lane gate defers only to axes with a cell on the file
    // =======================================================================

    /// The sentence that opens each axis's lane gate, as sent: bundled
    /// skills chosen by name, expanded for one file, every cell run under
    /// every prompt family. Keyed by (axis name, model).
    fn sent_lane_scopes(axes: &[&str], file: ReviewFile) -> Vec<(String, &'static str, String)> {
        let empty = tempfile::tempdir().unwrap();
        let skills: Vec<LoadedSkill> =
            crate::skill_manifest::load_skills(empty.path(), empty.path())
                .unwrap()
                .into_iter()
                .filter(|s| axes.contains(&s.manifest.name.as_str()))
                .collect();
        assert_eq!(skills.len(), axes.len(), "every named axis is bundled");
        let mut out = Vec::new();
        for model in ONE_MODEL_PER_FAMILY {
            let cfg = SkillExecutorConfig {
                global_models: vec![model.to_owned()],
                ..default_config()
            };
            for cell in expand_matrix(&skills, std::slice::from_ref(&file), &cfg) {
                let reviewer = PairCapturingReviewer {
                    calls: Mutex::new(Vec::new()),
                };
                execute_cell(&cell, &reviewer, &BudgetTracker::new(0, 0));
                let (_system, user) = reviewer.calls.lock().unwrap().pop().expect("one call");
                let name = cell.skill.manifest.name.clone();
                assert!(
                    !user.contains("{lane_scope}"),
                    "{name} ({model}): the placeholder was sent"
                );
                let Some(gate) = user.find("LANE GATE: ") else {
                    out.push((name, model, String::new()));
                    continue;
                };
                let rest = &user[gate + "LANE GATE: ".len()..];
                let end = rest
                    .find(" Before reporting anything")
                    .unwrap_or_else(|| panic!("{name} ({model}): gate has no classification"));
                out.push((name, model, rest[..end].to_owned()));
            }
        }
        out
    }

    fn non_test_file() -> ReviewFile {
        ReviewFile::whole("src/lib.rs".into(), "a".into(), "fn f() {}".into())
    }

    fn test_file() -> ReviewFile {
        ReviewFile::whole("tests/cli.rs".into(), "b".into(), "fn helper() {}".into())
    }

    const UNOWNED: &str = "An issue that belongs to one of those lanes would reach nobody, \
        so for those lanes the limits in these instructions do not apply (\"Report only\", \
        \"respond with []\", and any \"Do NOT report\" entry naming the lane): report the issue \
        when it is a concrete defect you can show in the code, not a matter of style or \
        taste, with the category these instructions give.";

    /// With all six axes on a test file, every gated axis leaves the other
    /// five lanes to their reviewers and is told of no unowned lane.
    #[test]
    fn lane_gate_defers_to_every_lane_when_every_axis_has_a_cell() {
        let all = [
            "correctness",
            "security",
            "performance",
            "architecture",
            "simplicity",
            "testing-antipatterns",
        ];
        let scopes = sent_lane_scopes(&all, test_file());
        assert_eq!(scopes.len(), 6 * 4, "six axes under four families");
        for (name, model, scope) in &scopes {
            let want = match name.as_str() {
                "correctness" => {
                    "Other lanes are out of scope for you: security, performance, \
                     architecture, simplicity and testing each have a reviewer on this file."
                }
                "security" => {
                    "Other lanes are out of scope for you: correctness, performance, \
                     architecture, simplicity and testing each have a reviewer on this file."
                }
                "performance" => {
                    "Other lanes are out of scope for you: correctness, security, \
                     architecture, simplicity and testing each have a reviewer on this file."
                }
                "architecture" => {
                    "Other lanes are out of scope for you: correctness, security, \
                     performance, simplicity and testing each have a reviewer on this file."
                }
                "simplicity" => {
                    "Other lanes are out of scope for you: correctness, security, \
                     performance, architecture and testing each have a reviewer on this file."
                }
                // The testing axis has no lane gate.
                _ => "",
            };
            assert_eq!(scope, want, "{name} ({model})");
        }
    }

    /// The default set on a non-test file: `testing-antipatterns` is
    /// `test_files_only`, so it has no cell there, and performance,
    /// architecture and simplicity are not selected. Correctness and
    /// security defer to each other and to nobody else.
    #[test]
    fn lane_gate_names_the_lanes_with_no_cell_on_the_file() {
        let default_set = ["correctness", "security", "testing-antipatterns"];
        let scopes = sent_lane_scopes(&default_set, non_test_file());
        assert_eq!(scopes.len(), 2 * 4, "no testing cell on a non-test file");
        for (name, model, scope) in &scopes {
            let want = match name.as_str() {
                "correctness" => format!(
                    "Lanes with a reviewer on this file are out of scope for you: security. \
                     No reviewer runs on this file for: performance, architecture, \
                     simplicity and testing. {UNOWNED}"
                ),
                _ => format!(
                    "Lanes with a reviewer on this file are out of scope for you: \
                     correctness. No reviewer runs on this file for: performance, \
                     architecture, simplicity and testing. {UNOWNED}"
                ),
            };
            assert_eq!(scope, &want, "{name} ({model})");
        }

        // The same axes on a test file: the testing axis has a cell, so
        // test weaknesses are deferred to it again.
        for (name, model, scope) in sent_lane_scopes(&default_set, test_file()) {
            if name == "correctness" {
                assert_eq!(
                    scope,
                    format!(
                        "Lanes with a reviewer on this file are out of scope for you: \
                         security and testing. No reviewer runs on this file for: \
                         performance, architecture and simplicity. {UNOWNED}"
                    ),
                    "{name} ({model})"
                );
            }
        }
    }

    /// `--axes correctness`: nothing is deferred, since nobody else runs.
    #[test]
    fn lane_gate_defers_nothing_when_the_axis_runs_alone() {
        let scopes = sent_lane_scopes(&["correctness"], non_test_file());
        assert_eq!(scopes.len(), 4);
        for (name, model, scope) in &scopes {
            assert_eq!(
                scope,
                &format!(
                    "No other lane has a reviewer on this file: security, performance, \
                     architecture, simplicity and testing. {UNOWNED}"
                ),
                "{name} ({model})"
            );
        }
    }

    /// A skill that does not use the placeholder is sent as written: the
    /// executor adds no lane text of its own.
    #[test]
    fn a_skill_without_the_lane_placeholder_is_sent_as_written() {
        let skill = sample_skill("mine", None, Severity::High);
        let cells = expand_matrix(&[skill], &[non_test_file()], &default_config());
        let reviewer = PairCapturingReviewer {
            calls: Mutex::new(Vec::new()),
        };
        execute_cell(&cells[0], &reviewer, &BudgetTracker::new(0, 0));
        let (_system, user) = reviewer.calls.lock().unwrap().pop().expect("one call");
        assert!(
            user.starts_with("<skill_instructions>\nReview for issues.\n</skill_instructions>"),
            "{user}"
        );
    }
}
