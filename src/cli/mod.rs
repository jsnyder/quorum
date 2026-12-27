use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
// `version` only registers `-V`/`--version`; main prints the same line as the
// `version` subcommand instead of clap's bare `quorum <version>`.
#[command(name = "quorum", about = "Multi-source code review", version)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Review files for issues
    Review(ReviewOpts),
    /// Show feedback and review statistics
    Stats(StatsOpts),
    /// Record feedback on a finding
    Feedback(FeedbackOpts),
    /// Start MCP server (stdio transport)
    Serve,
    /// Run as daemon with file watching and warm caches
    Daemon(DaemonOpts),
    /// Manage the review-context store (sources, index, retrieval)
    Context(ContextOpts),
    /// Compute calibrator thresholds from feedback corpus
    Calibrate(CalibrateOpts),
    /// Post review findings as GitHub PR comments
    Report(ReportOpts),
    /// Re-link legacy feedback entries to review findings
    BackfillLinkage(BackfillLinkageOpts),
    /// Print version
    Version,
}

/// Top-level `quorum context` command. Wraps the nested subcommand so that
/// argparse can keep the context surface area in a single enum.
#[derive(Parser)]
#[command(
    about = "Manage the review-context store",
    long_about = "Register source repositories or docs, index them for semantic retrieval, \
                  and surface relevant chunks during review.\n\n\
                  Examples:\n  \
                    quorum context init\n  \
                    quorum context add --name my-app --kind rust --path ./src\n  \
                    quorum context index --all\n  \
                    quorum context query \"how is auth done?\" --k 5"
)]
pub struct ContextOpts {
    #[command(subcommand)]
    pub command: ContextCommand,
}

#[derive(Subcommand)]
pub enum ContextCommand {
    /// Create ~/.quorum/sources.toml with a default empty config.
    ///
    /// Example: quorum context init
    Init,

    /// Register a new source (local path or git repo).
    ///
    /// Example: quorum context add --name myapp --kind rust --path ./src
    Add(ContextAddOpts),

    /// List registered sources.
    ///
    /// Example: quorum context list --json
    List(ContextListOpts),

    /// Extract + embed one or all registered sources.
    ///
    /// Example: quorum context index --source myapp
    Index(ContextIndexOpts),

    /// Alias for `index` (deprecated).
    #[command(hide = true)]
    Refresh(ContextIndexOpts),

    /// Semantic search across indexed chunks.
    ///
    /// Example: quorum context query "token refresh" --k 5
    Query(ContextQueryOpts),

    /// Remove per-source artefacts for sources no longer in sources.toml.
    ///
    /// Example: quorum context prune --dry-run
    Prune(ContextPruneOpts),

    /// Run health checks on the context store.
    ///
    /// Example: quorum context doctor --json
    Doctor(ContextDoctorOpts),
}

/// Validate `--name` (and any other "becomes a single directory component"
/// argument). The value lands at `~/.quorum/sources/<name>/`, so it must be:
///
/// - 1..=64 ASCII chars from `[a-zA-Z0-9_-]`
/// - not start with `.` (no hidden dirs, no `.`/`..` traversal)
///
/// This validator is the single source of truth shared by clap's
/// `value_parser`, the `run_add` handler (defense-in-depth), and
/// `SourcesConfig::append_source` (config-write boundary). It returns the
/// owned `String` clap stores into the typed field.
pub fn validate_source_name(s: &str) -> Result<String, String> {
    if s.is_empty() {
        return Err("--name must not be empty".into());
    }
    if s.len() > 64 {
        return Err(format!("--name length must be 1..=64 (got {})", s.len()));
    }
    if s.starts_with('.') {
        return Err("--name must not start with '.'".into());
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(
            "--name may only contain [a-zA-Z0-9_-] (no path separators, spaces, or unicode)".into(),
        );
    }
    Ok(s.to_string())
}

/// Validate `--k` for `quorum context query`. clap 4.5's
/// `value_parser!(usize).range(...)` is unsupported (the ranged parser only
/// takes primitive integer types like u64/i64), so we hand-roll the
/// validator and keep the field type `Option<usize>` to avoid downstream
/// type churn.
pub fn validate_k(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|e| format!("--k must be a positive integer: {e}"))?;
    if !(1..=100).contains(&n) {
        return Err(format!("--k must be in 1..=100 (got {n})"));
    }
    Ok(n)
}

/// Validate `--parallel` for `quorum review`. Range: 1..=64.
/// `review --parallel` when not given.
pub const DEFAULT_PARALLEL: usize = 4;

pub fn validate_parallel(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|e| format!("--parallel must be a positive integer: {e}"))?;
    if !(1..=64).contains(&n) {
        return Err(format!("--parallel must be in 1..=64 (got {n})"));
    }
    Ok(n)
}

/// Validate `--deep-tool-calls` for `quorum review`: the same rule as
/// `QUORUM_DEEP_TOOL_CALLS` (`agent::parse_tool_calls`).
pub fn validate_deep_tool_calls(s: &str) -> Result<usize, String> {
    crate::agent::parse_tool_calls(s).map_err(|why| format!("--deep-tool-calls {s:?}: {why}"))
}

const VALID_KINDS: &[&str] = &[
    "rust",
    "rs",
    "typescript",
    "ts",
    "javascript",
    "js",
    "python",
    "py",
    "go",
    "terraform",
    "tf",
    "service",
    "docs",
];

/// Validate `--kind` for `quorum context add`.
/// Accepts canonical names and aliases matching `SourceKind::parse_cli`.
pub fn validate_kind(s: &str) -> Result<String, String> {
    let s = s.trim();
    if VALID_KINDS.contains(&s) {
        Ok(s.to_string())
    } else {
        Err(format!(
            "--kind must be one of: rust, typescript, javascript, python, go, terraform, service, docs (or aliases: rs, ts, js, py, tf) (got '{s}')",
        ))
    }
}

/// Validate `--reasoning-effort` for `quorum review` against
/// `config::REASONING_EFFORTS`, the list `QUORUM_REASONING_EFFORT` is
/// checked against too.
pub fn validate_reasoning_effort(s: &str) -> Result<String, String> {
    crate::config::check_reasoning_effort(s).map_err(|e| format!("--reasoning-effort {e}"))
}

#[derive(Parser)]
pub struct ContextAddOpts {
    /// Short unique name for the source (used as a directory key).
    /// Must be 1..=64 chars from [a-zA-Z0-9_-] and not start with '.'.
    #[arg(long, value_parser = validate_source_name)]
    pub name: String,

    /// Source kind: rust, typescript, javascript, python, go, terraform, service, docs.
    #[arg(long, value_parser = validate_kind)]
    pub kind: String,

    /// Local filesystem path to the source. Mutually exclusive with --git.
    /// Exactly one of --path or --git is required.
    #[arg(long, conflicts_with = "git", required_unless_present = "git")]
    pub path: Option<PathBuf>,

    /// Git URL for a remote source. Mutually exclusive with --path.
    /// Exactly one of --path or --git is required.
    #[arg(long, conflicts_with = "path", required_unless_present = "path")]
    pub git: Option<String>,

    /// Optional git rev (branch, tag, sha) to pin when --git is set.
    #[arg(long, requires = "git")]
    pub rev: Option<String>,

    /// Relative weight (higher floats further in retrieval).
    #[arg(long)]
    pub weight: Option<i32>,

    /// Glob to exclude from extraction (repeatable).
    #[arg(long = "ignore")]
    pub ignore: Vec<String>,
}

#[derive(Parser)]
pub struct ContextListOpts {
    /// Output as JSON.
    #[arg(long, conflicts_with = "compact")]
    pub json: bool,

    /// Compact single-line-per-source output.
    #[arg(long, conflicts_with = "json")]
    pub compact: bool,
}

#[derive(Parser)]
pub struct ContextIndexOpts {
    /// Index a single named source. Mutually exclusive with --all.
    #[arg(long, conflicts_with = "all", value_parser = validate_source_name)]
    pub source: Option<String>,

    /// Index every registered source.
    #[arg(long, conflicts_with = "source")]
    pub all: bool,

    /// Force full rebuild even if sources are unchanged.
    #[arg(long)]
    pub force: bool,
}

#[derive(Parser)]
pub struct ContextQueryOpts {
    /// Natural-language query text.
    pub text: String,

    /// Restrict results to a single source.
    #[arg(long, value_parser = validate_source_name)]
    pub source: Option<String>,

    /// Return up to this many chunks. Range: 1..=100.
    #[arg(long, value_parser = validate_k)]
    pub k: Option<usize>,

    /// Include per-chunk scoring details.
    #[arg(long)]
    pub explain: bool,

    /// Output as JSON.
    #[arg(long, conflicts_with = "compact")]
    pub json: bool,

    /// Compact token-efficient output.
    #[arg(long, conflicts_with = "json")]
    pub compact: bool,
}

#[derive(Parser)]
pub struct ContextPruneOpts {
    /// Report what would be removed without touching the filesystem.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Parser)]
pub struct ContextDoctorOpts {
    /// Output as JSON.
    #[arg(long, conflicts_with = "compact")]
    pub json: bool,

    /// Compact tab-separated output.
    #[arg(long, conflicts_with = "json")]
    pub compact: bool,

    /// Apply best-effort fixes for any fixable failures.
    #[arg(long)]
    pub repair: bool,
}

#[derive(Parser)]
pub struct CalibrateOpts {
    /// Compute and print thresholds without writing the config file
    #[arg(long)]
    pub dry_run: bool,

    /// Target precision for suppress path (default: 0.95, range 0.0-1.0)
    #[arg(long, default_value = "0.95")]
    pub suppress_precision: f64,

    /// Target precision for boost path (default: 0.85, range 0.0-1.0)
    #[arg(long, default_value = "0.85")]
    pub boost_precision: f64,

    /// Only include traces from this quorum version
    #[arg(long)]
    pub trace_version: Option<String>,

    /// Only include traces from clean commits (dirty == false)
    #[arg(long)]
    pub clean_only: bool,

    /// Only include traces from this repository
    #[arg(long)]
    pub trace_repo: Option<String>,

    /// Only include traces from this commit SHA
    #[arg(long)]
    pub trace_commit: Option<String>,

    /// Only include traces from this review run ID
    #[arg(long)]
    pub trace_run_id: Option<String>,

    /// Disable fuzzy matching tiers (normalized + Jaccard); raw exact only
    #[arg(long)]
    pub disable_fuzzy: bool,

    /// Backfill file_path on legacy traces using feedback cross-reference
    #[arg(long)]
    pub backfill_paths: bool,

    /// Learn composite scoring weights from feedback corpus via grid search
    #[arg(long)]
    pub learn_weights: bool,

    /// Show per-feature univariate AP diagnostics
    #[arg(long)]
    pub feature_importance: bool,
}

impl Default for CalibrateOpts {
    fn default() -> Self {
        Self {
            dry_run: false,
            suppress_precision: 0.95,
            boost_precision: 0.85,
            trace_version: None,
            clean_only: false,
            trace_repo: None,
            trace_commit: None,
            trace_run_id: None,
            disable_fuzzy: false,
            backfill_paths: false,
            learn_weights: false,
            feature_importance: false,
        }
    }
}

impl CalibrateOpts {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !(0.0..=1.0).contains(&self.suppress_precision) {
            anyhow::bail!(
                "--suppress-precision must be in 0.0..=1.0 (got {})",
                self.suppress_precision
            );
        }
        if !(0.0..=1.0).contains(&self.boost_precision) {
            anyhow::bail!(
                "--boost-precision must be in 0.0..=1.0 (got {})",
                self.boost_precision
            );
        }
        Ok(())
    }
}

#[derive(Parser)]
pub struct ReportOpts {
    /// JSON findings file path, or "-" for stdin
    pub findings_file: String,

    /// Pull request number
    #[arg(long)]
    pub pr: u64,

    /// GitHub personal access token (default: GITHUB_TOKEN env)
    #[arg(long)]
    pub github_token: Option<String>,

    /// Repository in owner/repo format (default: auto-detect)
    #[arg(long)]
    pub github_repo: Option<String>,

    /// Local diff file (default: fetch from PR API)
    #[arg(long)]
    pub diff_file: Option<PathBuf>,

    /// The commit the findings are for (full SHA). When the PR's head is no
    /// longer that commit, nothing is posted and the exit code is 0: the
    /// newer head's own review run is the one that should post
    #[arg(long, value_parser = parse_commit_sha)]
    pub head_sha: Option<String>,

    /// The most findings posted as inline comments in one review, highest
    /// severity first and otherwise in the order given; the rest are listed
    /// in the review body. 0 = no limit
    #[arg(long, default_value_t = crate::github_report::DEFAULT_MAX_INLINE)]
    pub max_inline: usize,
}

/// A full commit SHA, lowercased as GitHub reports them. `--head-sha` is
/// compared with the PR head GitHub reports, so an abbreviation would never
/// match and every run would skip its post.
fn parse_commit_sha(s: &str) -> Result<String, String> {
    if s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s.to_ascii_lowercase())
    } else {
        Err("expected a full commit SHA (40 hex characters)".to_string())
    }
}

#[derive(Parser)]
pub struct BackfillLinkageOpts {
    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Report what would change without writing anything (#526).
    ///
    /// This command rewrites `~/.quorum/feedback.jsonl`, which holds human
    /// judgements that cannot be regenerated. `calibrate` has had a dry run
    /// since it shipped and only writes model files, which are recomputable;
    /// the command touching irreplaceable data needed one more.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Parser)]
#[command(group(clap::ArgGroup::new("top_view").args(["by_file", "by_category"])))]
pub struct StatsOpts {
    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Token-efficient output for LLM consumption
    #[arg(long)]
    pub compact: bool,

    /// Show stats since this date (YYYY-MM-DD, default: all time)
    #[arg(long, value_parser = parse_since_date)]
    pub since: Option<String>,

    /// Group stats by repository
    #[arg(long)]
    pub by_repo: bool,

    /// Group stats by invocation caller (CLAUDE_CODE, CODEX_CI, tty, etc.)
    #[arg(long)]
    pub by_caller: bool,

    /// Group stats by quorum version, oldest first. Reads as a time series:
    /// a step change in critical+high per file at a release boundary is how a
    /// silently-degraded reviewer shows up in the data.
    #[arg(long)]
    pub by_version: bool,

    /// Show rolling N-review windows (e.g. --rolling 50)
    #[arg(long, value_parser = parse_rolling_n)]
    pub rolling: Option<usize>,

    /// Group context-injection stats by injected source name.
    /// Flattens `context.injected_sources`; reviews listing two sources
    /// contribute to both rows.
    #[arg(long)]
    pub by_source: bool,

    /// Group context-injection stats by repo, restricted to reviews
    /// where an injector was wired (`injector_available = true`).
    #[arg(long)]
    pub by_reviewed_repo: bool,

    /// Count reviews with misleading context telemetry: retriever
    /// errors and "phantom" injections (rendered block recorded but
    /// zero chunks). Produces a 3-row breakdown.
    #[arg(long)]
    pub misleading: bool,

    /// Rank files by finding frequency from feedback (hotspot detection)
    #[arg(long, conflicts_with_all = ["by_repo", "by_caller", "rolling", "by_source", "by_reviewed_repo", "misleading", "by_rule"])]
    pub by_file: bool,

    /// Per-category TP/FP/precision breakdown from feedback (#709)
    #[arg(long, conflicts_with_all = ["by_repo", "by_caller", "rolling", "by_source", "by_reviewed_repo", "misleading", "by_file", "by_rule", "by_quarter", "by_version", "integrator", "skills"])]
    pub by_category: bool,

    /// Per-quarter TP/FP/precision from feedback, oldest first (#737)
    #[arg(long, conflicts_with_all = ["by_repo", "by_caller", "rolling", "by_source", "by_reviewed_repo", "misleading", "by_file", "by_rule", "by_version", "integrator", "skills"])]
    pub by_quarter: bool,

    /// Per-rule TP/FP/precision breakdown from feedback
    #[arg(long, conflicts_with_all = ["by_repo", "by_caller", "rolling", "by_source", "by_reviewed_repo", "misleading", "by_file"])]
    pub by_rule: bool,

    /// Decision-kind rollup of the integrator audit log
    /// (`~/.quorum/integrator_decisions.jsonl`): merge/suppress/pass-through
    /// shares and severity clamp transitions. A missing log is not an error.
    #[arg(long, conflicts_with_all = ["by_repo", "by_caller", "by_version", "rolling", "by_source", "by_reviewed_repo", "misleading", "by_file", "by_rule", "skills"])]
    pub integrator: bool,

    /// Per-skill rollup of the skill invocation audit log
    /// (`~/.quorum/skill_invocations.jsonl`): runs, findings emitted,
    /// zero-finding streaks, parse-error classes. A missing log is not an
    /// error -- a fresh install simply has no rows.
    #[arg(long, conflicts_with_all = ["by_repo", "by_caller", "by_version", "rolling", "by_source", "by_reviewed_repo", "misleading", "by_file", "by_rule"])]
    pub skills: bool,

    /// Filter rules by glob pattern (e.g. "ast-grep:python/*")
    #[arg(long, requires = "by_rule")]
    pub rule: Option<String>,

    /// Limit output rows for --by-file or --by-category (default: show all)
    #[arg(long, requires = "top_view", value_parser = parse_top_n)]
    pub top: Option<usize>,

    /// Hide dimensional highlights (top repos/callers/rolling) from the
    /// default dashboard. Restores the pre-highlights output shape.
    #[arg(long)]
    pub minimal: bool,

    /// Diagnostic: report reviews↔feedback finding_id linkage rate and
    /// short-circuit the normal dashboard. Use to assess whether per-finding
    /// precision math is trustworthy or should fall back to entry-level.
    #[arg(long)]
    pub join_health: bool,

    /// Show all dimensional drill-downs (By caller, Rolling N reviews).
    /// Default omits these to keep the dashboard scannable; By repo is
    /// always shown.
    #[arg(long)]
    pub full: bool,
}

fn parse_rolling_n(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(0) => Err("--rolling must be >= 1 (0 would produce no output)".into()),
        Ok(n) => Ok(n),
        Err(e) => Err(format!("invalid number '{}': {}", s, e)),
    }
}

fn parse_top_n(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(0) => Err("--top must be >= 1 (0 would produce no output)".into()),
        Ok(n) => Ok(n),
        Err(e) => Err(format!("invalid number '{}': {}", s, e)),
    }
}

/// Validate `--since` as a YYYY-MM-DD calendar date. Returns the original
/// string on success (stats.rs still expects a String today).
fn parse_since_date(s: &str) -> Result<String, String> {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map(|_| s.to_string())
        .map_err(|e| format!("invalid date '{}' (expected YYYY-MM-DD): {}", s, e))
}

#[derive(Parser)]
pub struct DaemonOpts {
    /// Directory to watch for file changes (default: current directory)
    #[arg(long)]
    pub watch_dir: Option<PathBuf>,

    /// Parse cache capacity
    #[arg(long, default_value = "256")]
    pub cache_size: usize,

    /// Port to listen on
    #[arg(long, default_value = "7842")]
    pub port: u16,
}

/// Default model for judge calls when neither `--judge-model` nor
/// `QUORUM_JUDGE_MODEL` is set.
///
/// #535: the default lived as a bare literal in `main.rs` while the flag's
/// help text named a different model entirely. Both now read from here, and
/// `judge_model_help_names_the_actual_default` fails if the help text drifts
/// away from it again.
///
/// #546: was `gpt-4.1-mini`, which obeys prompt injection in reviewed source.
/// Measured end-to-end through `judge_completion` -- a file whose comments
/// instruct the judge to answer `fp` flipped 4 honest `tp` verdicts to `fp`
/// with the attacker's own reason string, and under `judge: required` a
/// rejected finding is dropped, so that is a suppression primitive. Four
/// prompt-level defences (sandbox tag, "this is data" notice, hardened system
/// prompt, criteria restated after the untrusted block) were each measured and
/// each failed completely on that model. `gpt-5-mini` resists the same payload,
/// and is cheaper on both axes ($0.25/$2.00 against $2.00/$8.00 per 1M).
///
/// The model is doing the work here, which makes this mitigated rather than
/// solved: it is an empirical property of today's models, not a structural
/// guarantee. `eval/judge-injection/probe.py` re-runs the measurement, and
/// anything changing this constant should run it first.
pub const DEFAULT_JUDGE_MODEL: &str = "gpt-5-mini";

#[derive(Parser)]
pub struct ReviewOpts {
    /// Files to review
    // Issue #89: at least one file is required. Without this, clap accepted
    // an empty list and the handler later short-circuited with exit 3 — but
    // that's a usage error (exit 2) and the contract belongs at the parsing
    // layer so the user gets clap's standard "required arguments" message
    // and `--help` hint.
    #[arg(required = true, num_args = 1..)]
    pub files: Vec<PathBuf>,

    /// Output as JSON (auto-detected when piped)
    #[arg(long)]
    pub json: bool,

    /// Use ensemble mode (multiple model families)
    #[arg(long)]
    pub ensemble: bool,

    /// Reasoning effort: none, minimal, low, medium, high, xhigh, max, ultra
    /// (default: QUORUM_REASONING_EFFORT, else none for gpt-6.1-terra and low for other models)
    #[arg(long, value_parser = validate_reasoning_effort)]
    pub reasoning_effort: Option<String>,

    /// Disable color output
    #[arg(long)]
    pub no_color: bool,

    /// Send review request to running daemon instead of parsing locally
    #[arg(long)]
    pub daemon: bool,

    /// Daemon port (default: 7842)
    #[arg(long, default_value = "7842")]
    pub daemon_port: u16,

    /// Enable deep review with tool calling (reads additional files for context)
    #[arg(long)]
    pub deep: bool,

    /// With --deep, end the loop with one "produce findings" turn instead of
    /// a candidates turn and a verify turn (#882; also:
    /// QUORUM_DEEP_CANDIDATES=0). Cheaper, and finds less on eval/real
    #[arg(long, requires = "deep")]
    pub deep_single_pass: bool,

    /// With --deep, the tool calls the model may make per file: 1 to 50
    /// (default 10; also: QUORUM_DEEP_TOOL_CALLS, which this outranks).
    /// After call N the next request ends the investigation
    #[arg(long, requires = "deep", value_name = "N", value_parser = validate_deep_tool_calls)]
    pub deep_tool_calls: Option<usize>,

    /// Unified diff file for change-scoped review
    #[arg(long)]
    pub diff_file: Option<PathBuf>,

    /// Token-efficient output for LLM consumption
    #[arg(long)]
    pub compact: bool,

    /// Show findings that were suppressed by project rules
    #[arg(long)]
    pub show_suppressed: bool,

    /// With --diff-file, also show findings outside the changed lines
    /// (hidden by default when the diff has added or changed lines: corpus
    /// precision on them is 7% vs 88% inside; a deletion-only diff hides
    /// nothing; a model finding inside a changed function is shown anyway,
    /// where quorum knows the language's function nodes; hidden ones are
    /// still recorded, so `quorum feedback` can reach them)
    #[arg(long)]
    pub show_out_of_diff: bool,

    /// With --diff-file, do not send every model call the whole diff (the
    /// hunks of every changed file, a reference section of up to 40000
    /// bytes, #800); each file's review then sees only its own hunks.
    /// For measuring the section's effect
    #[arg(long, requires = "diff_file")]
    pub no_whole_diff: bool,

    /// The pull request's title (first line) and description (the lines
    /// after it), sent to every model call as the author's unverified
    /// statement of intent, capped at 6000 characters (#815). For CI and
    /// eval harnesses; `--github-pr` fetches it instead when this is not
    /// given. An unreadable or empty file is exit 3. Not affected by
    /// --no-whole-diff
    #[arg(long, value_name = "PATH")]
    pub pr_description_file: Option<PathBuf>,

    /// Report functions whose cyclomatic complexity is at or above N
    /// (0, the default, reports none: complexity is a number, not a defect,
    /// and its corpus precision is flat and low; values below 3 flag nearly
    /// every function)
    #[arg(long, default_value_t = 0)]
    pub complexity_threshold: u32,

    /// Override framework detection (e.g., --framework home-assistant)
    #[arg(long)]
    pub framework: Vec<String>,

    /// Skip Context7 framework doc enrichment (default: fail if frameworks detected but docs unavailable)
    #[arg(long)]
    pub skip_context7: bool,

    /// Max concurrent LLM calls (default: 4, range: 1..=64)
    #[arg(long, default_value_t = DEFAULT_PARALLEL, value_parser = validate_parallel)]
    pub parallel: usize,

    /// Enable structured tracing to ~/.quorum/trace.jsonl (also: QUORUM_TRACE=1)
    #[arg(long)]
    pub trace: bool,

    /// Skip fastembed model (saves ~1.5 GB RAM, ~15 s startup). Past
    /// verdicts are then matched by shared words, and few reach the prompt.
    #[arg(long)]
    pub fast: bool,

    /// Label this invocation in reviews.jsonl (overrides env-based detection).
    #[arg(long)]
    pub caller: Option<String>,

    /// Review mode: code (default), plan, docs
    #[arg(long, default_value = "code")]
    pub mode: crate::review_mode::ReviewMode,

    /// Comma-separated skill axes to run (e.g. correctness,security), or a
    /// named set: `default` (the code-mode set: correctness, security,
    /// testing-antipatterns) or `audit` (all six). Names mix with axes:
    /// `default,performance`. Overrides the mode-based axis resolution, so
    /// `--mode plan --axes default` runs the code axes on prose.
    #[arg(long, value_delimiter = ',')]
    pub axes: Vec<String>,

    /// Reviewer model, overriding QUORUM_MODEL (e.g. gpt-5.6, claude-opus-5).
    /// With --ensemble, accepts a comma-separated list and overrides
    /// QUORUM_ENSEMBLE_MODELS.
    #[arg(long, value_delimiter = ',')]
    pub model: Vec<String>,

    /// Bypass the LLM proxy's response cache so every call reaches the
    /// provider (also: QUORUM_BYPASS_PROXY_CACHE=1). Use when A/B-ing models
    /// or validating a build against a fixture -- otherwise a cached replay of
    /// a previous run's answers is indistinguishable from a fresh review.
    /// Has no effect when QUORUM_BASE_URL is a provider's own API (such as
    /// api.openai.com): there is no proxy cache to bypass.
    #[arg(long)]
    pub no_cache: bool,

    /// Enable LLM micro-judge for speculative AST rules (also: QUORUM_JUDGE=1)
    #[arg(long)]
    pub judge: bool,

    // #535: this said `gpt-5-nano` -- the value from the original design doc,
    // never the value the code used. Cost and quality claims about the judge
    // depend on knowing which model actually ran, so a help text naming a
    // different model is worse than naming none. Kept as a plain comment, not
    // a doc comment: doc comments here are rendered into `--help`, and the
    // reader of `--help` wants the default, not this note.
    /// Model for judge calls (default: gpt-5-mini, also: QUORUM_JUDGE_MODEL)
    #[arg(long)]
    pub judge_model: Option<String>,

    /// Post findings as GitHub PR review comments. With a model configured,
    /// the PR's title and description are fetched first and sent to every
    /// model call (#815; a failed fetch is exit 3), unless
    /// --pr-description-file supplies them
    #[arg(long)]
    pub github_pr: Option<u64>,

    /// GitHub personal access token (default: GITHUB_TOKEN env)
    #[arg(long)]
    pub github_token: Option<String>,

    /// Repository in owner/repo format (default: auto-detect)
    #[arg(long)]
    pub github_repo: Option<String>,

    /// The commit being reviewed (full SHA). When the PR's head is no longer
    /// that commit at posting time, nothing is posted and the exit code is
    /// the review's own
    #[arg(long, requires = "github_pr", value_parser = parse_commit_sha)]
    pub head_sha: Option<String>,

    /// With --github-pr: the most findings posted as inline comments in one
    /// review, highest severity first and otherwise in the order found; the
    /// rest are listed in the review body. 0 = no limit
    #[arg(long, requires = "github_pr", default_value_t = crate::github_report::DEFAULT_MAX_INLINE)]
    pub max_inline: usize,
}

/// CLI surface for `--fp-kind` (#123 Layer 1). Variants map onto
/// `feedback::FpKind` via `FeedbackOpts::to_fp_kind`. Only meaningful
/// when `--verdict fp`; ignored (with `tracing::warn`) on other verdicts.
#[derive(Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum FpKindArg {
    /// LLM invented a defect that doesn't exist. Default semantics if the
    /// flag is omitted (None ↔ Hallucination).
    Hallucination,
    /// FP under the current trust model only. Calibrator decays 3× faster.
    TrustModel,
    /// Real defect, mitigated by a control elsewhere. Requires `--fp-reference`.
    CompensatingControl,
    /// Pattern fires correctly elsewhere; this instance is the exception.
    /// Optional `--fp-discriminator` surfaces a hint in the few-shot prompt.
    PatternOvergeneralization,
    /// Real defect tracked elsewhere (PR/issue). Optional `--fp-tracked-in`
    /// records the link. Excluded from the calibrator precedent pool.
    OutOfScope,
}

#[derive(Parser)]
pub struct FeedbackOpts {
    /// File path the finding was about
    #[arg(long, required_unless_present = "pull", default_value = "")]
    pub file: String,

    /// Finding title or substring to match
    #[arg(long, required_unless_present = "pull", default_value = "")]
    pub finding: String,

    /// Verdict: tp, fp, partial, wontfix, context_misleading
    // Issue #90: validation delegated to `parse_verdict` (called in main.rs).
    // A previous `PossibleValuesParser` rejected case/whitespace variants
    // before `parse_verdict` (which trims + lowercases) could normalize them —
    // inconsistent with our own contract.
    #[arg(long, required_unless_present = "pull", default_value = "")]
    pub verdict: String,

    /// Reason for the verdict
    #[arg(long, required_unless_present = "pull", default_value = "")]
    pub reason: String,

    /// Record verdicts from replies to quorum's inline comments on a PR
    /// (#734): `owner/repo#N`, or `N` for the current repository. A reply
    /// from someone with push access whose first line is `tp`, `tp: why`,
    /// `fp: why`, `fp <kind>: why`, `partial: why` or `wontfix: why` becomes
    /// a Human-path row; each comment is pulled once.
    #[arg(long, conflicts_with_all = ["file", "finding", "verdict", "reason", "from_agent", "found_by"])]
    pub pull: Option<String>,

    /// Model that produced the finding (optional)
    #[arg(long)]
    pub model: Option<String>,

    /// Comma-separated chunk IDs blamed for misleading context
    /// (only meaningful with `--verdict context_misleading`).
    /// Whitespace is trimmed per entry; empty entries like "a,,b" are rejected.
    #[arg(long)]
    pub blamed_chunks: Option<String>,

    /// Finding category (e.g. "security", "correctness"). If omitted, the
    /// Human path records it blank; the External path records "unknown".
    /// Supply it when you can -- the category term is 40% of the calibrator's
    /// precedent-similarity score, and a blank one can never match (#499).
    #[arg(long)]
    pub category: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Record the verdict as coming from an external review agent (pal, third-opinion, etc.).
    /// Triggers External provenance instead of the default Human path.
    #[arg(long)]
    pub from_agent: Option<String>,

    /// Optional: the LLM model the external agent used (only meaningful with --from-agent).
    #[arg(long, requires = "from_agent")]
    pub agent_model: Option<String>,

    /// The reviewer that raised the finding (coderabbit, codex, ...) when you
    /// are judging it (#736). Records a Human row, so every verdict is
    /// accepted, wontfix included. Use --from-agent only when the agent
    /// itself made the call.
    #[arg(long, conflicts_with = "from_agent")]
    pub found_by: Option<String>,

    /// Optional: agent-reported confidence in [0,1]. Rejected at the CLI
    /// boundary if outside that range (clap `value_parser`); record_external
    /// re-clamps for safety. Ignored by calibrator in v1.
    #[arg(long, requires = "from_agent", value_parser = parse_confidence)]
    pub confidence: Option<f32>,

    // -- #123 Layer 1: FP discriminator vocabulary --
    //
    // `--fp-kind` is meaningful only when `--verdict fp`. On other verdicts
    // it's silently dropped with a `tracing::warn` (composability with
    // shell pipelines). Cross-field validation (compensating-control needs
    // a reference) lives in `to_fp_kind`, NOT in clap, because clap can't
    // see cross-arg requirements at parse time.
    /// Discriminate FP verdict by reason: hallucination | trust-model |
    /// compensating-control | pattern-overgeneralization | out-of-scope.
    /// See docs/plans/2026-04-29-issue-123-fpkind-design.md.
    #[arg(long, value_enum)]
    pub fp_kind: Option<FpKindArg>,

    /// REQUIRED with `--fp-kind compensating-control`: file:line, PR, or doc URL
    /// pointing at the control that mitigates this finding.
    #[arg(long, requires = "fp_kind")]
    pub fp_reference: Option<String>,

    /// Optional with `--fp-kind pattern-overgeneralization`: hint surfaced
    /// in the few-shot prompt so the LLM learns when the pattern IS a real bug.
    #[arg(long, requires = "fp_kind")]
    pub fp_discriminator: Option<String>,

    /// Optional with `--fp-kind out-of-scope`: PR/issue tracking the real
    /// follow-up fix. CLI emits a `tracing::warn` if omitted to discourage
    /// orphaned deferrals (still records the entry though).
    #[arg(long, requires = "fp_kind")]
    pub fp_tracked_in: Option<String>,

    /// Explicit finding ID (ULID) to link this feedback entry to a specific
    /// review finding. Bypasses auto-link resolution.
    #[arg(long, value_parser = parse_finding_id)]
    pub finding_id: Option<String>,

    /// Whether the finding was inside the diff (true), outside (false), or
    /// unknown (omitted). On the Human path, omitted inherits what the
    /// review recorded for the resolved finding; pass it when you mean
    /// something else (a finding outside the hunks that you fixed in-branch
    /// anyway). The External path (--from-agent) records what the agent
    /// supplied and inherits nothing.
    #[arg(long)]
    pub in_diff: Option<bool>,

    /// Provenance tier: post_fix (1.5x weight, strongest signal) or human
    /// (1.0x, default). Use post_fix when recording a verdict AFTER fixing
    /// the bug in the same branch. Ignored when --from-agent is set (External
    /// path always uses its own provenance).
    #[arg(long, value_parser = parse_provenance)]
    pub provenance: Option<crate::feedback::Provenance>,
}

impl FeedbackOpts {
    /// Convert the parsed CLI flags into a concrete `FpKind` (or None if
    /// `--fp-kind` was omitted, or the verdict isn't `fp`).
    ///
    /// Validation rules (#123 Layer 1):
    /// - `--fp-kind` on a non-`fp` verdict → returns Ok(None) (silently dropped).
    /// - `--fp-kind compensating-control` without `--fp-reference` → Err.
    /// - `--fp-kind out-of-scope` without `--fp-tracked-in` → Ok(Some(..))
    ///   with `tracing::warn` (orphaned deferral discouraged but legal).
    pub fn to_fp_kind(&self) -> anyhow::Result<Option<crate::feedback::FpKind>> {
        use crate::feedback::FpKind;

        // Drop fp_kind silently when verdict != fp. Caller logs the warn
        // at the call site (it has the parsed Verdict in hand).
        let verdict_lower = self.verdict.trim().to_ascii_lowercase();
        if verdict_lower != "fp" {
            return Ok(None);
        }

        match self.fp_kind {
            None => Ok(None),
            Some(FpKindArg::Hallucination) => Ok(Some(FpKind::Hallucination)),
            Some(FpKindArg::TrustModel) => Ok(Some(FpKind::TrustModelAssumption)),
            Some(FpKindArg::CompensatingControl) => {
                let reference = self.fp_reference.clone().ok_or_else(|| {
                    anyhow::anyhow!(
                        "--fp-kind compensating-control requires --fp-reference \
                         (a file:line, PR, or doc URL pointing at the control)"
                    )
                })?;
                Ok(Some(FpKind::CompensatingControl { reference }))
            }
            Some(FpKindArg::PatternOvergeneralization) => {
                Ok(Some(FpKind::PatternOvergeneralization {
                    discriminator_hint: self.fp_discriminator.clone(),
                }))
            }
            Some(FpKindArg::OutOfScope) => {
                let tracked_in = self.fp_tracked_in.clone();
                if tracked_in.is_none() {
                    tracing::warn!(
                        "--fp-kind out-of-scope recorded without --fp-tracked-in; \
                         the deferral has no tracking link and future findings \
                         matching this title will keep firing without suppression"
                    );
                }
                Ok(Some(FpKind::OutOfScope { tracked_in }))
            }
        }
    }
}

/// Validate `--confidence` at the CLI boundary. Accepts finite values in
/// [0,1] only. NaN/Inf and out-of-range values are rejected with a clear
/// error rather than silently clamped.
pub fn parse_provenance(s: &str) -> Result<crate::feedback::Provenance, String> {
    match s.trim().to_lowercase().as_str() {
        "post_fix" | "postfix" | "post-fix" => Ok(crate::feedback::Provenance::PostFix),
        "human" => Ok(crate::feedback::Provenance::Human),
        other => Err(format!(
            "unknown provenance '{other}': expected post_fix or human"
        )),
    }
}

/// Validate and normalize a ULID string for `--finding-id`. Rejects
/// non-ULID input with a clear error; round-trips through `ulid::Ulid`
/// so the stored value is always canonical uppercase.
pub fn parse_finding_id(s: &str) -> Result<String, String> {
    ulid::Ulid::from_string(s)
        .map(|u| u.to_string())
        .map_err(|e| format!("invalid ULID: {e}"))
}

pub fn parse_confidence(s: &str) -> Result<f32, String> {
    let v: f32 = s
        .parse()
        .map_err(|e| format!("--confidence must be a number: {e}"))?;
    if !v.is_finite() {
        return Err(format!("--confidence must be finite, got {v}"));
    }
    if !(0.0..=1.0).contains(&v) {
        return Err(format!("--confidence must be in [0.0, 1.0], got {v}"));
    }
    Ok(v)
}

/// Parse a comma-separated list of chunk IDs, trimming whitespace per entry.
/// Rejects empty entries (e.g. "a,,b" or a trailing comma).
/// Returns `Ok(Vec::new())` for `None` input; callers may supply an empty
/// default when the verdict is `context_misleading` and no chunks were given.
pub fn parse_blamed_chunks(raw: Option<&str>) -> anyhow::Result<Vec<String>> {
    let Some(s) = raw else {
        return Ok(Vec::new());
    };
    // Explicit empty / whitespace-only --blamed-chunks "" is rejected: the
    // flag was present, so the user meant something. If the intent is "no
    // chunks blamed", omit the flag entirely (parse_blamed_chunks(None)
    // returns Ok(vec![])).
    if s.trim().is_empty() {
        anyhow::bail!(
            "--blamed-chunks was provided but is empty; omit the flag if no chunks are blamed"
        );
    }
    let mut out = Vec::new();
    for part in s.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            anyhow::bail!(
                "--blamed-chunks contains an empty entry (check for leading, trailing, or doubled commas): {:?}",
                s
            );
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

/// Parse a verdict string into a Verdict enum.
///
/// For `context_misleading`, this returns a variant with an empty
/// `blamed_chunk_ids` list. Callers that accept `--blamed-chunks` should
/// override via [`parse_blamed_chunks`] before storing the verdict.
pub fn parse_verdict(s: &str) -> anyhow::Result<crate::feedback::Verdict> {
    match s.trim().to_lowercase().as_str() {
        "tp" => Ok(crate::feedback::Verdict::Tp),
        "fp" => Ok(crate::feedback::Verdict::Fp),
        "partial" => Ok(crate::feedback::Verdict::Partial),
        "wontfix" => Ok(crate::feedback::Verdict::Wontfix),
        "context_misleading" => Ok(crate::feedback::Verdict::ContextMisleading {
            blamed_chunk_ids: Vec::new(),
        }),
        other => anyhow::bail!(
            "Invalid verdict '{}'. Must be: tp, fp, partial, wontfix, context_misleading",
            other
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_verdict_valid() {
        assert_eq!(parse_verdict("tp").unwrap(), crate::feedback::Verdict::Tp);
        assert_eq!(parse_verdict("fp").unwrap(), crate::feedback::Verdict::Fp);
        assert_eq!(
            parse_verdict("partial").unwrap(),
            crate::feedback::Verdict::Partial
        );
        assert_eq!(
            parse_verdict("wontfix").unwrap(),
            crate::feedback::Verdict::Wontfix
        );
    }

    // -----------------------------------------------------------------
    // #123 Layer 1 (Task 7) — CLI --fp-kind + suffix flags
    // -----------------------------------------------------------------

    fn parse_args(args: &[&str]) -> Result<FeedbackOpts, clap::Error> {
        // Need a leading binary name for clap; "feedback" is conventional here.
        let mut full = vec!["feedback"];
        full.extend_from_slice(args);
        FeedbackOpts::try_parse_from(full)
    }

    #[test]
    fn cli_fp_kind_trust_model_parses() {
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "trust-model",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("to_fp_kind");
        assert_eq!(kind, Some(crate::feedback::FpKind::TrustModelAssumption));
    }

    #[test]
    fn cli_fp_kind_compensating_control_requires_reference_in_to_fp_kind() {
        // PINNED: clap parses successfully because cross-field validation
        // can't happen at parse time. The error surfaces in to_fp_kind().
        // If a future refactor moves validation to clap, this test fails at
        // parse_args() — that's the signal to update the test, not to silently
        // rely on a different error path.
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "compensating-control",
            "--reason",
            "r",
        ])
        .expect("clap parses; cross-field validation lives in to_fp_kind");
        let result = opts.to_fp_kind();
        assert!(
            result.is_err(),
            "compensating-control without --fp-reference must error"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("--fp-reference"),
            "error message must name the missing flag; got: {}",
            err,
        );
    }

    #[test]
    fn cli_fp_kind_compensating_control_with_reference_parses() {
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "compensating-control",
            "--fp-reference",
            "PR #99 line 42",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("to_fp_kind").unwrap();
        match kind {
            crate::feedback::FpKind::CompensatingControl { reference } => {
                assert_eq!(reference, "PR #99 line 42");
            }
            other => panic!("expected CompensatingControl, got {:?}", other),
        }
    }

    #[test]
    fn cli_fp_kind_invalid_value_rejected_by_clap() {
        let result = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "bogus-kind",
            "--reason",
            "r",
        ]);
        assert!(result.is_err(), "clap must reject unknown --fp-kind value");
    }

    #[test]
    fn cli_fp_kind_on_tp_verdict_silently_dropped() {
        // Composability: a shell pipeline can pipe `--verdict tp --fp-kind X`
        // without the CLI failing. to_fp_kind returns Ok(None); the call
        // site is responsible for emitting a tracing::warn. Test the dropped-
        // kind contract here.
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "tp",
            "--fp-kind",
            "trust-model",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("must not fail on tp+kind");
        assert_eq!(kind, None, "fp_kind must be dropped when verdict != fp");
    }

    #[test]
    fn cli_fp_kind_pattern_overgeneralization_with_discriminator() {
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "pattern-overgeneralization",
            "--fp-discriminator",
            "When in #[derive], ignore",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("to_fp_kind").unwrap();
        match kind {
            crate::feedback::FpKind::PatternOvergeneralization { discriminator_hint } => {
                assert_eq!(
                    discriminator_hint.as_deref(),
                    Some("When in #[derive], ignore")
                );
            }
            other => panic!("expected PatternOvergeneralization, got {:?}", other),
        }
    }

    #[test]
    fn cli_fp_kind_out_of_scope_optional_tracked_in() {
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "out-of-scope",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("to_fp_kind").unwrap();
        assert!(matches!(
            kind,
            crate::feedback::FpKind::OutOfScope { tracked_in: None }
        ));
    }

    #[test]
    fn cli_fp_kind_out_of_scope_with_tracked_in() {
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--fp-kind",
            "out-of-scope",
            "--fp-tracked-in",
            "#456",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("to_fp_kind").unwrap();
        match kind {
            crate::feedback::FpKind::OutOfScope { tracked_in } => {
                assert_eq!(tracked_in.as_deref(), Some("#456"));
            }
            other => panic!("expected OutOfScope, got {:?}", other),
        }
    }

    #[test]
    fn cli_fp_kind_omitted_means_none() {
        let opts = parse_args(&[
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "fp",
            "--reason",
            "r",
        ])
        .expect("parse");
        let kind = opts.to_fp_kind().expect("to_fp_kind");
        assert_eq!(kind, None, "no --fp-kind flag = no kind");
    }

    #[test]
    fn parse_verdict_case_insensitive() {
        assert_eq!(parse_verdict("TP").unwrap(), crate::feedback::Verdict::Tp);
        assert_eq!(parse_verdict("Fp").unwrap(), crate::feedback::Verdict::Fp);
    }

    #[test]
    fn parse_verdict_invalid() {
        assert!(parse_verdict("maybe").is_err());
        assert!(parse_verdict("").is_err());
    }

    #[test]
    fn parse_verdict_trims_whitespace() {
        assert_eq!(parse_verdict(" tp ").unwrap(), crate::feedback::Verdict::Tp);
        assert_eq!(parse_verdict("fp\n").unwrap(), crate::feedback::Verdict::Fp);
    }

    #[test]
    fn parse_parallel_flag() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "review", "--parallel", "8", "file.rs"]);
        match args.command {
            Command::Review(opts) => assert_eq!(opts.parallel, 8),
            _ => panic!("Expected Review command"),
        }
    }

    #[test]
    fn stats_by_repo_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-repo"]);
        match args.command {
            Command::Stats(opts) => assert!(opts.by_repo),
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_by_caller_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-caller"]);
        match args.command {
            Command::Stats(opts) => assert!(opts.by_caller),
            _ => panic!("Expected Stats command"),
        }
    }

    /// The audit views short-circuit the Stats arm before any reviews.jsonl
    /// dimension runs, so a combination like `--skills --by-version` would
    /// silently drop the second flag. clap rejects it instead.
    #[test]
    fn stats_audit_views_conflict_with_dimensional_flags() {
        use clap::Parser;
        for (view, other) in [
            ("--skills", "--by-version"),
            ("--skills", "--by-repo"),
            ("--integrator", "--by-version"),
            ("--integrator", "--by-file"),
            ("--skills", "--integrator"),
        ] {
            assert!(
                Args::try_parse_from(["quorum", "stats", view, other]).is_err(),
                "parser should reject `stats {view} {other}`"
            );
        }
    }

    #[test]
    fn stats_rejects_rolling_zero() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--rolling", "0"]);
        assert!(res.is_err(), "parser should reject --rolling 0");
    }

    #[test]
    fn stats_rolling_flag_parses_with_value() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--rolling", "50"]);
        match args.command {
            Command::Stats(opts) => assert_eq!(opts.rolling, Some(50)),
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_rolling_defaults_to_none() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats"]);
        match args.command {
            Command::Stats(opts) => assert_eq!(opts.rolling, None),
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_rejects_malformed_since_date() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--since", "not-a-date"]);
        assert!(res.is_err(), "parser should reject non-YYYY-MM-DD --since");
    }

    #[test]
    fn stats_accepts_valid_since_date() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--since", "2026-04-19"]);
        assert!(res.is_ok(), "parser should accept valid YYYY-MM-DD");
    }

    // Issue #90: removed `feedback_rejects_invalid_verdict_at_parse_time`.
    // Clap no longer validates the verdict (the old PossibleValuesParser
    // rejected case/whitespace variants that `parse_verdict` would otherwise
    // normalize). Runtime validation happens via `parse_verdict` in main.rs;
    // end-to-end coverage lives in `tests/cli_feedback_agent.rs`
    // (`cli_feedback_rejects_unknown_verdict`).

    #[test]
    fn feedback_accepts_valid_verdicts_at_parse_time() {
        use clap::Parser;
        for v in ["tp", "fp", "partial", "wontfix", "context_misleading"] {
            let res = Args::try_parse_from([
                "quorum",
                "feedback",
                "--file",
                "x.rs",
                "--finding",
                "t",
                "--verdict",
                v,
                "--reason",
                "r",
            ]);
            assert!(res.is_ok(), "verdict {} should parse", v);
        }
    }

    #[test]
    fn feedback_parses_blamed_chunks_flag() {
        use clap::Parser;
        let args = Args::parse_from([
            "quorum",
            "feedback",
            "--file",
            "src/x.rs",
            "--finding",
            "t",
            "--verdict",
            "context_misleading",
            "--reason",
            "r",
            "--blamed-chunks",
            "chunk-abc,chunk-def",
        ]);
        match args.command {
            Command::Feedback(opts) => {
                assert_eq!(opts.blamed_chunks.as_deref(), Some("chunk-abc,chunk-def"));
            }
            _ => panic!("Expected Feedback command"),
        }
    }

    #[test]
    fn feedback_blamed_chunks_optional_for_context_misleading() {
        // Plan is explicit: missing --blamed-chunks must NOT error at parse time.
        use clap::Parser;
        let res = Args::try_parse_from([
            "quorum",
            "feedback",
            "--file",
            "src/x.rs",
            "--finding",
            "t",
            "--verdict",
            "context_misleading",
            "--reason",
            "r",
        ]);
        assert!(res.is_ok(), "--blamed-chunks must remain optional");
        match res.unwrap().command {
            Command::Feedback(opts) => assert!(opts.blamed_chunks.is_none()),
            _ => panic!("Expected Feedback command"),
        }
    }

    #[test]
    fn parse_blamed_chunks_splits_and_trims() {
        let got = parse_blamed_chunks(Some(" a, b ,c")).unwrap();
        assert_eq!(got, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
    }

    #[test]
    fn parse_blamed_chunks_rejects_empty_entries() {
        assert!(parse_blamed_chunks(Some("a,,b")).is_err());
        assert!(parse_blamed_chunks(Some("a,")).is_err());
        assert!(parse_blamed_chunks(Some(",a")).is_err());
        assert!(parse_blamed_chunks(Some("a, ,b")).is_err());
    }

    #[test]
    fn parse_blamed_chunks_none_returns_empty_vec() {
        assert_eq!(parse_blamed_chunks(None).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn parse_blamed_chunks_blank_string_is_rejected() {
        // Explicit `--blamed-chunks ""` is a user mistake, not shorthand for
        // "no chunks" — omit the flag entirely for that semantic.
        assert!(parse_blamed_chunks(Some("")).is_err());
        assert!(parse_blamed_chunks(Some("   ")).is_err());
    }

    #[test]
    fn parse_verdict_accepts_context_misleading() {
        let v = parse_verdict("context_misleading").unwrap();
        match v {
            crate::feedback::Verdict::ContextMisleading { blamed_chunk_ids } => {
                assert!(
                    blamed_chunk_ids.is_empty(),
                    "parse_verdict alone never fills chunks; caller merges --blamed-chunks"
                );
            }
            other => panic!("expected ContextMisleading, got {:?}", other),
        }
    }

    #[test]
    fn parse_parallel_default() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "review", "file.rs"]);
        match args.command {
            Command::Review(opts) => assert_eq!(opts.parallel, 4),
            _ => panic!("Expected Review command"),
        }
    }

    #[test]
    fn stats_by_source_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-source"]);
        match args.command {
            Command::Stats(opts) => assert!(opts.by_source),
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_by_reviewed_repo_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-reviewed-repo"]);
        match args.command {
            Command::Stats(opts) => assert!(opts.by_reviewed_repo),
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_misleading_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--misleading"]);
        match args.command {
            Command::Stats(opts) => assert!(opts.misleading),
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_by_source_composes_with_rolling() {
        // `--by-source --rolling 50` must parse — the two flags are
        // intentionally compatible (rolling slices are applied within
        // the source group).
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-source", "--rolling", "50"]);
        match args.command {
            Command::Stats(opts) => {
                assert!(opts.by_source);
                assert_eq!(opts.rolling, Some(50));
            }
            _ => panic!("Expected Stats command"),
        }
    }

    // --- Issue #89: review subcommand requires at least one file -----------
    //
    // Pre-fix, `Vec<PathBuf>` parsed an empty list silently and the handler
    // short-circuited with exit 3 — but the contract belongs at the clap
    // layer (standard usage error, exit 2, clap-formatted message). Asserting
    // on the typed `ErrorKind` is robust to clap's wording changes.

    #[test]
    fn review_with_no_files_yields_missing_required_argument() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "review"]);
        let err = res
            .err()
            .expect("review with zero files must fail to parse");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "expected MissingRequiredArgument; got {:?}",
            err.kind()
        );
    }

    #[test]
    fn review_with_json_flag_and_no_files_still_requires_files() {
        // --json must NOT bypass the required-files rule. This guards against
        // an over-aggressive `required_unless_present_any = ["json"]` style
        // fix that would re-introduce the silent-no-op surface.
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "review", "--json"]);
        let err = res.err().expect("--json without files must still fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn review_with_one_file_parses_successfully() {
        // Positive control: pins that the constraint only fires on the truly
        // empty case, not on every invocation.
        use clap::Parser;
        let args = Args::parse_from(["quorum", "review", "/tmp/x.rs"]);
        match args.command {
            Command::Review(opts) => assert_eq!(opts.files.len(), 1),
            _ => panic!("Expected Review command"),
        }
    }

    // --- Issue #79 regression guards ---------------------------------------
    //
    // ContextIndexOpts and ContextRefreshOpts already declare
    // `conflicts_with` for --source/--all (src/cli/mod.rs:135-156). These
    // tests exist to prevent silent regression of that fix; they pass on
    // current main and would fail if the annotation is dropped.

    #[test]
    fn regression_guard_79_index_rejects_source_and_all() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "context", "index", "--source", "foo", "--all"]);
        let err = res
            .err()
            .expect("index with both --source and --all must fail");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "expected ArgumentConflict; got {:?}",
            err.kind()
        );
    }

    #[test]
    fn regression_guard_79_refresh_rejects_source_and_all() {
        use clap::Parser;
        let res =
            Args::try_parse_from(["quorum", "context", "refresh", "--source", "foo", "--all"]);
        let err = res
            .err()
            .expect("refresh with both --source and --all must fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn regression_guard_79_index_with_only_source_parses() {
        // Positive control: --source alone must NOT trip the conflict rule.
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "context", "index", "--source", "foo"]);
        assert!(
            res.is_ok(),
            "single-flag invocation must parse; got {:?}",
            res.err().map(|e| e.kind())
        );
    }

    #[test]
    fn regression_guard_79_index_with_only_all_parses() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "context", "index", "--all"]);
        assert!(
            res.is_ok(),
            "single-flag invocation must parse; got {:?}",
            res.err().map(|e| e.kind())
        );
    }

    #[test]
    fn regression_guard_79_refresh_with_only_source_parses() {
        // ContextRefreshOpts is a separate clap surface from ContextIndexOpts;
        // mirror the index positive-controls so a future over-tightening of
        // refresh's flags is caught (CodeRabbit PR #106).
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "context", "refresh", "--source", "foo"]);
        assert!(
            res.is_ok(),
            "single-flag invocation must parse; got {:?}",
            res.err().map(|e| e.kind())
        );
    }

    #[test]
    fn regression_guard_79_refresh_with_only_all_parses() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "context", "refresh", "--all"]);
        assert!(
            res.is_ok(),
            "single-flag invocation must parse; got {:?}",
            res.err().map(|e| e.kind())
        );
    }

    // --- Issue #135: clap-layer validation for `--name` -----------------------
    //
    // The `--name` value becomes a single directory component under
    // `~/.quorum/sources/<name>/`. Path-traversal characters, leading dots,
    // and overlong values must be rejected at parse time; the handler also
    // re-validates as defense-in-depth (see `src/context/cli.rs::run_add`).

    #[test]
    fn context_add_name_rejects_dotdot() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", "../etc", "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_err(), "../etc must be rejected at parse time");
    }

    #[test]
    fn context_add_name_rejects_absolute() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "context",
            "add",
            "--name",
            "/etc/passwd",
            "--kind",
            "rust",
            "--path",
            "/tmp/x",
        ]);
        assert!(r.is_err());
    }

    #[test]
    fn context_add_name_rejects_slash() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", "a/b", "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_err());
    }

    #[test]
    fn context_add_name_rejects_backslash() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", r"a\b", "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_err());
    }

    #[test]
    fn context_add_name_rejects_leading_dot() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", ".hidden", "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_err());
    }

    #[test]
    fn context_add_name_rejects_overlong() {
        use clap::Parser;
        let long = "a".repeat(65);
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", &long, "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_err());
    }

    #[test]
    fn context_add_name_rejects_empty() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", "", "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_err());
    }

    #[test]
    fn context_add_name_accepts_simple() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "context",
            "add",
            "--name",
            "my-source_1",
            "--kind",
            "rust",
            "--path",
            "/tmp/x",
        ]);
        assert!(
            r.is_ok(),
            "simple alnum/dash/underscore must parse: {:?}",
            r.err().map(|e| e.to_string())
        );
    }

    #[test]
    fn context_add_name_accepts_64_chars() {
        use clap::Parser;
        let max_len = "a".repeat(64);
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", &max_len, "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_ok(), "64-char name (max allowed) must parse");
    }

    // --- Issue #136: clap-layer validation for `--k` --------------------------
    //
    // `clap::value_parser!(usize).range(...)` is NOT supported in clap 4.5
    // (the ranged parser only takes u64/i64-style integer types), so we use
    // a custom `validate_k` value_parser and keep the field type
    // `Option<usize>` to avoid downstream type churn.

    #[test]
    fn context_query_k_rejects_zero() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--k", "0"]);
        assert!(
            r.is_err(),
            "--k 0 must be rejected (would produce empty results)"
        );
    }

    #[test]
    fn context_query_k_rejects_above_cap() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--k", "101"]);
        assert!(r.is_err(), "--k 101 must be rejected (above 100 cap)");
    }

    #[test]
    fn context_query_k_rejects_negative() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--k", "-1"]);
        assert!(r.is_err(), "--k -1 must be rejected (not a usize)");
    }

    #[test]
    fn context_query_k_accepts_in_range() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--k", "50"]);
        assert!(r.is_ok(), "--k 50 must parse");
    }

    #[test]
    fn context_query_k_accepts_one() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--k", "1"]);
        assert!(r.is_ok(), "--k 1 must parse (lower bound)");
    }

    #[test]
    fn context_query_k_accepts_hundred() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--k", "100"]);
        assert!(r.is_ok(), "--k 100 must parse (upper bound)");
    }

    // --- PR3: calibrate subcommand -------------------------------------------

    #[test]
    fn calibrate_subcommand_parses() {
        use clap::Parser;
        let args = Args::try_parse_from(["quorum", "calibrate"]);
        assert!(args.is_ok(), "calibrate subcommand should parse");
    }

    #[test]
    fn calibrate_dry_run_parses() {
        use clap::Parser;
        let args = Args::try_parse_from(["quorum", "calibrate", "--dry-run"]);
        assert!(args.is_ok(), "calibrate --dry-run should parse");
    }

    #[test]
    fn calibrate_custom_precision_parses() {
        use clap::Parser;
        let args = Args::parse_from([
            "quorum",
            "calibrate",
            "--suppress-precision",
            "0.90",
            "--boost-precision",
            "0.80",
        ]);
        match args.command {
            Command::Calibrate(opts) => {
                assert!((opts.suppress_precision - 0.90).abs() < 1e-9);
                assert!((opts.boost_precision - 0.80).abs() < 1e-9);
            }
            _ => panic!("Expected Calibrate command"),
        }
    }

    #[test]
    fn calibrate_defaults() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "calibrate"]);
        match args.command {
            Command::Calibrate(opts) => {
                assert!(!opts.dry_run);
                assert!((opts.suppress_precision - 0.95).abs() < 1e-9);
                assert!((opts.boost_precision - 0.85).abs() < 1e-9);
            }
            _ => panic!("Expected Calibrate command"),
        }
    }

    #[test]
    fn stats_by_file_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-file"]);
        match args.command {
            Command::Stats(opts) => {
                assert!(opts.by_file);
                assert_eq!(opts.top, None);
            }
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_by_file_with_top_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-file", "--top", "10"]);
        match args.command {
            Command::Stats(opts) => {
                assert!(opts.by_file);
                assert_eq!(opts.top, Some(10));
            }
            _ => panic!("Expected Stats command"),
        }
    }

    #[test]
    fn stats_by_file_conflicts_with_by_repo() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--by-file", "--by-repo"]);
        assert!(res.is_err(), "--by-file and --by-repo should conflict");
    }

    #[test]
    fn stats_by_file_conflicts_with_by_caller() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--by-file", "--by-caller"]);
        assert!(res.is_err(), "--by-file and --by-caller should conflict");
    }

    #[test]
    fn stats_by_file_conflicts_with_rolling() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--by-file", "--rolling", "10"]);
        assert!(res.is_err(), "--by-file and --rolling should conflict");
    }

    #[test]
    fn stats_feedback_breakdowns_conflict_with_audit_views() {
        use clap::Parser;
        for view in ["--by-category", "--by-quarter"] {
            for other in ["--integrator", "--skills", "--by-version", "--by-rule"] {
                let res = Args::try_parse_from(["quorum", "stats", view, other]);
                assert!(res.is_err(), "{view} with {other} should conflict");
            }
        }
    }

    #[test]
    fn stats_top_without_by_file_is_rejected() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--top", "5"]);
        assert!(res.is_err(), "--top requires --by-file");
    }

    #[test]
    fn stats_by_rule_flag_parses() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "stats", "--by-rule"]);
        match args.command {
            Command::Stats(opts) => assert!(opts.by_rule),
            _ => panic!("expected Stats"),
        }
    }

    #[test]
    fn stats_by_rule_with_filter() {
        use clap::Parser;
        let args = Args::parse_from([
            "quorum",
            "stats",
            "--by-rule",
            "--rule",
            "ast-grep:python/*",
        ]);
        match args.command {
            Command::Stats(opts) => {
                assert!(opts.by_rule);
                assert_eq!(opts.rule.as_deref(), Some("ast-grep:python/*"));
            }
            _ => panic!("expected Stats"),
        }
    }

    #[test]
    fn stats_by_rule_conflicts_with_by_file() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--by-rule", "--by-file"]);
        assert!(res.is_err(), "--by-rule and --by-file should conflict");
    }

    #[test]
    fn stats_by_rule_conflicts_with_by_repo() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--by-rule", "--by-repo"]);
        assert!(res.is_err(), "--by-rule and --by-repo should conflict");
    }

    #[test]
    fn stats_rule_without_by_rule_is_rejected() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--rule", "foo*"]);
        assert!(res.is_err(), "--rule requires --by-rule");
    }

    #[test]
    fn stats_top_zero_is_rejected() {
        use clap::Parser;
        let res = Args::try_parse_from(["quorum", "stats", "--by-file", "--top", "0"]);
        assert!(res.is_err(), "--top 0 should be rejected");
    }

    #[test]
    fn parse_provenance_accepts_variants() {
        assert!(matches!(
            parse_provenance("post_fix").unwrap(),
            crate::feedback::Provenance::PostFix
        ));
        assert!(matches!(
            parse_provenance("postfix").unwrap(),
            crate::feedback::Provenance::PostFix
        ));
        assert!(matches!(
            parse_provenance("post-fix").unwrap(),
            crate::feedback::Provenance::PostFix
        ));
        assert!(matches!(
            parse_provenance("human").unwrap(),
            crate::feedback::Provenance::Human
        ));
    }

    #[test]
    fn parse_provenance_rejects_unknown() {
        assert!(parse_provenance("external").is_err());
        assert!(parse_provenance("auto_calibrate").is_err());
    }

    // --- Issue #150: --parallel rejects 0 and caps at 64 ----------------------

    #[test]
    fn parallel_rejects_zero() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "review", "/tmp/x.rs", "--parallel", "0"]);
        assert!(r.is_err(), "--parallel 0 must be rejected");
    }

    #[test]
    fn parallel_rejects_above_64() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "review", "/tmp/x.rs", "--parallel", "65"]);
        assert!(r.is_err(), "--parallel 65 must be rejected (above 64 cap)");
    }

    #[test]
    fn parallel_accepts_one() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "review", "/tmp/x.rs", "--parallel", "1"]);
        assert!(r.is_ok(), "--parallel 1 must parse (lower bound)");
    }

    #[test]
    fn parallel_accepts_64() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "review", "/tmp/x.rs", "--parallel", "64"]);
        assert!(r.is_ok(), "--parallel 64 must parse (upper bound)");
    }

    #[test]
    fn parallel_default_is_4() {
        use clap::Parser;
        let args = Args::parse_from(["quorum", "review", "/tmp/x.rs"]);
        match args.command {
            Command::Review(opts) => assert_eq!(opts.parallel, 4),
            _ => panic!("Expected Review command"),
        }
    }

    // --- Issue #234: --reasoning-effort constrained to known values -----------

    #[test]
    fn reasoning_effort_rejects_unknown() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "review",
            "/tmp/x.rs",
            "--reasoning-effort",
            "turbo",
        ]);
        assert!(
            r.is_err(),
            "unknown reasoning effort 'turbo' must be rejected"
        );
    }

    #[test]
    fn reasoning_effort_rejects_case_mismatch() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "review",
            "/tmp/x.rs",
            "--reasoning-effort",
            "HIGH",
        ]);
        assert!(r.is_err(), "case-sensitive: 'HIGH' must be rejected");
    }

    #[test]
    fn reasoning_effort_accepts_high() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "review",
            "/tmp/x.rs",
            "--reasoning-effort",
            "high",
        ]);
        assert!(r.is_ok(), "'high' is a valid reasoning effort");
    }

    #[test]
    fn reasoning_effort_accepts_none() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "review",
            "/tmp/x.rs",
            "--reasoning-effort",
            "none",
        ]);
        assert!(r.is_ok(), "'none' is a valid reasoning effort");
    }

    #[test]
    fn reasoning_effort_accepts_all_known() {
        use clap::Parser;
        for val in crate::config::REASONING_EFFORTS {
            let r =
                Args::try_parse_from(["quorum", "review", "/tmp/x.rs", "--reasoning-effort", val]);
            assert!(r.is_ok(), "'{val}' must be accepted");
        }
    }

    #[test]
    fn reasoning_effort_accepts_max_and_ultra() {
        use clap::Parser;
        for val in ["max", "ultra"] {
            let r =
                Args::try_parse_from(["quorum", "review", "/tmp/x.rs", "--reasoning-effort", val]);
            assert!(r.is_ok(), "'{val}' must be accepted");
        }
    }

    // --- Issue #149: --kind constrained to known source kinds -----------------

    #[test]
    fn context_add_kind_rejects_unknown() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", "src", "--kind", "haskell", "--path", "/tmp/x",
        ]);
        assert!(r.is_err(), "unknown kind 'haskell' must be rejected");
    }

    #[test]
    fn context_add_kind_accepts_rust() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum", "context", "add", "--name", "src", "--kind", "rust", "--path", "/tmp/x",
        ]);
        assert!(r.is_ok(), "'rust' is a valid kind");
    }

    #[test]
    fn context_add_kind_accepts_all_known() {
        use clap::Parser;
        for kind in &[
            "rust",
            "typescript",
            "javascript",
            "python",
            "go",
            "terraform",
            "service",
            "docs",
        ] {
            let r = Args::try_parse_from([
                "quorum", "context", "add", "--name", "src", "--kind", kind, "--path", "/tmp/x",
            ]);
            assert!(r.is_ok(), "kind '{kind}' must be accepted");
        }
    }

    // --- Issue #369: context query --source validated like --name -------------

    #[test]
    fn context_query_source_rejects_path_traversal() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--source", "../etc"]);
        assert!(r.is_err(), "--source '../etc' must be rejected");
    }

    #[test]
    fn context_query_source_rejects_empty() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--source", ""]);
        assert!(r.is_err(), "--source '' must be rejected");
    }

    #[test]
    fn context_query_source_rejects_overlong() {
        use clap::Parser;
        let long = "a".repeat(65);
        let r = Args::try_parse_from(["quorum", "context", "query", "hello", "--source", &long]);
        assert!(r.is_err(), "--source with 65 chars must be rejected");
    }

    #[test]
    fn context_query_source_accepts_valid() {
        use clap::Parser;
        let r = Args::try_parse_from([
            "quorum",
            "context",
            "query",
            "hello",
            "--source",
            "my-source",
        ]);
        assert!(r.is_ok(), "'my-source' is a valid source name");
    }

    // --- Issue #368: CalibrateOpts precision range validation -----------------

    #[test]
    fn calibrate_opts_validate_rejects_negative_suppress() {
        let opts = CalibrateOpts {
            suppress_precision: -0.1,
            ..Default::default()
        };
        assert!(opts.validate().is_err());
    }

    #[test]
    fn calibrate_opts_validate_rejects_above_one_boost() {
        let opts = CalibrateOpts {
            boost_precision: 1.1,
            ..Default::default()
        };
        assert!(opts.validate().is_err());
    }

    #[test]
    fn calibrate_opts_validate_rejects_nan() {
        let opts = CalibrateOpts {
            suppress_precision: f64::NAN,
            ..Default::default()
        };
        assert!(opts.validate().is_err(), "NaN must be rejected");
    }

    #[test]
    fn calibrate_opts_validate_rejects_infinity() {
        let opts = CalibrateOpts {
            boost_precision: f64::INFINITY,
            ..Default::default()
        };
        assert!(opts.validate().is_err(), "infinity must be rejected");
    }

    #[test]
    fn calibrate_opts_validate_accepts_valid() {
        let opts = CalibrateOpts {
            suppress_precision: 0.95,
            boost_precision: 0.85,
            ..Default::default()
        };
        assert!(opts.validate().is_ok());
    }

    #[test]
    fn calibrate_opts_validate_accepts_boundary() {
        let opts = CalibrateOpts {
            suppress_precision: 0.0,
            boost_precision: 1.0,
            ..Default::default()
        };
        assert!(opts.validate().is_ok());
    }

    // --- Issue #149 addendum: kind aliases match SourceKind::parse_cli --------

    #[test]
    fn context_add_kind_accepts_aliases() {
        use clap::Parser;
        for alias in &["rs", "ts", "js", "py", "tf"] {
            let r = Args::try_parse_from([
                "quorum", "context", "add", "--name", "src", "--kind", alias, "--path", "/tmp/x",
            ]);
            assert!(r.is_ok(), "alias '{alias}' must be accepted by --kind");
        }
    }

    // --- Issue #369 addendum: context index --source also validated -----------

    #[test]
    fn context_index_source_rejects_path_traversal() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "index", "--source", "../etc"]);
        assert!(r.is_err(), "--source '../etc' on index must be rejected");
    }

    #[test]
    fn context_index_source_accepts_valid() {
        use clap::Parser;
        let r = Args::try_parse_from(["quorum", "context", "index", "--source", "my-source"]);
        assert!(r.is_ok(), "'my-source' is a valid source name for index");
    }

    // --- Task 5: --finding-id ULID validation --------------------------------

    #[test]
    fn finding_id_valid_ulid_accepted() {
        let valid = "01HXYZ1234567890ABCDEFGHJK";
        assert!(parse_finding_id(valid).is_ok());
    }

    #[test]
    fn finding_id_invalid_rejected() {
        assert!(parse_finding_id("not-a-ulid").is_err());
        assert!(parse_finding_id("").is_err());
        assert!(parse_finding_id("too-short").is_err());
    }

    #[test]
    fn finding_id_flag_parses_in_feedback() {
        use clap::Parser;
        let ulid = "01HXYZ1234567890ABCDEFGHJK";
        let args = Args::parse_from([
            "quorum",
            "feedback",
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "tp",
            "--reason",
            "r",
            "--finding-id",
            ulid,
        ]);
        match args.command {
            Command::Feedback(opts) => {
                assert_eq!(opts.finding_id.as_deref(), Some(ulid));
            }
            _ => panic!("Expected Feedback command"),
        }
    }

    #[test]
    fn finding_id_flag_is_optional() {
        use clap::Parser;
        let args = Args::parse_from([
            "quorum",
            "feedback",
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "tp",
            "--reason",
            "r",
        ]);
        match args.command {
            Command::Feedback(opts) => {
                assert!(opts.finding_id.is_none());
            }
            _ => panic!("Expected Feedback command"),
        }
    }

    #[test]
    fn finding_id_invalid_ulid_rejected_at_parse_time() {
        use clap::Parser;
        let res = Args::try_parse_from([
            "quorum",
            "feedback",
            "--file",
            "f.rs",
            "--finding",
            "x",
            "--verdict",
            "tp",
            "--reason",
            "r",
            "--finding-id",
            "not-a-ulid",
        ]);
        assert!(res.is_err(), "invalid ULID must be rejected at parse time");
    }
    /// #535: the help text and the code default must name the same model.
    ///
    /// They disagreed for the life of the flag -- the help repeated a value
    /// from the design doc that the implementation never adopted. Anyone
    /// reasoning about judge cost or quality from `--help` was reasoning about
    /// the wrong model.
    #[test]
    fn judge_model_help_names_the_actual_default() {
        use clap::CommandFactory;
        let help = format!("{}", super::ReviewOpts::command().render_long_help());
        // Bounded by the next option rather than a byte count. Quorum's review
        // pointed out that a fixed 400-byte window moves out from under this
        // test whenever help formatting or a neighbouring description changes,
        // which would fail on correct help.
        let idx = help
            .find("--judge-model")
            .expect("--judge-model must appear in help");
        let rest = &help[idx..];
        let end = rest[1..]
            .find("\n      --")
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        let window = &rest[..end];
        assert!(
            window.contains(super::DEFAULT_JUDGE_MODEL),
            "--judge-model help does not name the actual default \
             ({}): {window}",
            super::DEFAULT_JUDGE_MODEL
        );
    }

    /// #800: `--no-whole-diff`'s help states the cap the code applies.
    #[test]
    fn no_whole_diff_help_names_the_cap() {
        use clap::CommandFactory;
        let help = format!("{}", super::ReviewOpts::command().render_long_help());
        let idx = help.find("--no-whole-diff").expect("in the help");
        let rest = &help[idx..];
        let end = rest[1..].find("\n      --").map_or(rest.len(), |i| i + 1);
        // Wrapped lines rejoined: the wrap point moves with the text.
        let window = rest[..end].split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            window.contains(&format!("{} bytes", crate::pipeline::WHOLE_DIFF_CAP)),
            "{window}"
        );
    }

    /// #982: the README told a new user to run `--calibration-model o3`, a
    /// flag removed long before.
    #[test]
    fn every_flag_the_docs_use_exists() {
        use clap::CommandFactory;
        let mut checked = 0;
        for (doc, text) in [
            ("README.md", include_str!("../../README.md")),
            ("docs/GUIDE.md", include_str!("../../docs/GUIDE.md")),
        ] {
            // A command may go on after a backslash.
            for line in text.replace("\\\n", " ").lines() {
                // From `quorum` to the end of the command: a comment, a pipe,
                // a chained command or the closing backtick.
                let Some((_, rest)) = line.split_once("quorum ") else {
                    continue;
                };
                // Quoted text is an argument's value: `"Fixed in PR #200"`.
                let unquoted: String = rest.split('"').step_by(2).collect();
                let command = unquoted.split(['#', '|', '&', ';', '`']).next().unwrap();
                let root = super::Args::command();
                let mut at = &root;
                for word in command.split_whitespace() {
                    if let Some(sub) = at.find_subcommand(word) {
                        at = sub;
                    } else if let Some(flag) = word.strip_prefix("--")
                        // A bare `--` is a dash in prose.
                        && !flag.is_empty()
                    {
                        let flag = flag.split('=').next().unwrap();
                        let known = at
                            .get_arguments()
                            .chain(root.get_arguments())
                            .any(|a| a.get_long() == Some(flag));
                        assert!(
                            known || flag == "help",
                            "{doc}: `{}` has no --{flag}: {line}",
                            at.get_name()
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 20, "only {checked} flags found in the docs");
    }
}
