// Library half of the bin/lib hybrid split: re-export `quorum::foo` modules
// at the binary crate root so existing `crate::foo` paths inside main.rs and
// its submodules continue to resolve unchanged. See `src/lib.rs` for the
// actual module declarations and rationale for the split.
pub use quorum::analysis;
pub use quorum::ast_grep;
pub use quorum::calibrator;
pub use quorum::calibrator_model;
pub use quorum::calibrator_trace;
pub use quorum::category;
pub use quorum::diff;
pub use quorum::domain;
pub use quorum::embeddings;
pub use quorum::feedback;
pub use quorum::feedback_index;
pub use quorum::file_util;
pub use quorum::finding;
pub use quorum::grounding;
pub use quorum::hydration;
pub use quorum::logistic;
pub use quorum::merge;
pub use quorum::parser;
pub use quorum::patterns;
pub use quorum::prompt_sanitize;
pub use quorum::prose_prompts;
pub use quorum::redact;
pub use quorum::review_mode;
pub use quorum::skill_audit;
pub use quorum::skill_manifest;
pub use quorum::skill_prompt_defense;
pub use quorum::storage;
pub use quorum::symbol_index;

#[allow(dead_code)]
mod agent;
#[allow(dead_code)]
mod analytics;
#[allow(dead_code)]
mod cache;
mod cli;
mod cli_io;
mod config;
#[allow(dead_code)]
mod context;
#[allow(dead_code)]
mod context_enrichment;
#[allow(dead_code)]
mod daemon;
mod dep_manifest;
mod dimensions;
#[allow(dead_code)]
mod enrichment_policy;
#[allow(dead_code)]
mod feedback_pull;
mod formatting;
#[allow(dead_code)]
mod github_report;
mod glyphs;
#[allow(dead_code)]
mod http_server;
mod judge;
#[allow(dead_code)]
mod linter;
#[allow(dead_code)]
mod llm_client;
#[allow(dead_code)]
mod mcp;
#[allow(dead_code)]
mod output;
#[allow(dead_code)]
mod pipeline;
#[allow(dead_code)]
mod progress;
mod review;
mod review_config;
#[allow(dead_code)]
mod review_log;
#[allow(dead_code)]
mod stats;
mod stats_math;
mod suppress;
#[allow(dead_code)]
mod telemetry;
#[cfg(test)]
mod test_support;
#[allow(dead_code)]
mod tools;
mod trace_subscriber;

use clap::Parser;
use config::{Config, EnvConfigSource};
use pipeline::{LlmReviewer, PipelineConfig};

/// Resolve the quorum state directory, honoring the `QUORUM_HOME` env
/// override so integration tests can be hermetic. Falls back to
/// `$HOME/.quorum`, then to `./.quorum` when no home is set.
///
/// The resolution, including that fallback and the rejection of a relative
/// `QUORUM_HOME`, is `quorum::state_dir` (#716). `main` checks it once before
/// dispatch, so the exit below is a backstop. This wrapper also adds the
/// bin-test guard, which the lib cannot carry because `cfg(test)` is off for
/// the lib when the bin's tests are built.
fn quorum_dir() -> std::path::PathBuf {
    if quorum::state_dir::quorum_home_override().is_some() {
        return resolved_state_dir();
    }
    // #503: under test, refuse the $HOME fallback rather than silently
    // resolving to the developer's real `~/.quorum`.
    //
    // Bin tests run as threads in ONE process, so every test that reached
    // this fallback opened the same `~/.quorum/quorum.db` concurrently. That
    // is a shared SQLite WAL mapping, and a `-shm` remap under concurrent
    // access is the textbook cause of the SIGBUS jsnyder hit in CI: a hard
    // fault with no panic and no `test result:` line, passing on re-run.
    //
    // A panic here is deliberately louder than the bug it replaces. Tests
    // needing state should pass a path explicitly (as `run_feedback_inner`
    // does) or set `QUORUM_HOME` to a tempdir.
    #[cfg(test)]
    {
        panic!(
            "quorum_dir() fell back to $HOME inside a test (#503). Tests must \
             not touch the real ~/.quorum: bin tests share one process, so \
             concurrent access to ~/.quorum/quorum.db can SIGBUS. Pass an \
             explicit path, or set QUORUM_HOME to a tempdir."
        );
    }
    #[cfg(not(test))]
    resolved_state_dir()
}

fn resolved_state_dir() -> std::path::PathBuf {
    quorum::state_dir::quorum_dir().unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(3);
    })
}

/// Opportunistically re-link feedback entries that have `finding_id: None`
/// against review metadata. Called alongside `drain_agent_inbox` so linkage
/// improves automatically.
///
/// Best-effort: a failure does not stop the command that triggered it, but
/// it is announced on stderr as a warning with the way out (#758), and
/// feedback.jsonl is left as it was. Success is quiet.
fn backfill_linkage_opportunistic() {
    let home = quorum_dir();
    match backfill_linkage_inner(&home) {
        Ok(report) if report.newly_linked > 0 => {
            let linked = report.newly_linked;
            tracing::info!(linked, "auto-backfilled feedback finding_id linkage");
        }
        Ok(_) => {}
        Err(e) => eprintln!(
            "Warning: could not link earlier verdicts: {e:#}; run `quorum backfill-linkage` \
             to retry."
        ),
    }
}

/// Drain agent-contributed verdicts from `<quorum_dir>/inbox/` into the
/// feedback store before the caller loads feedback. Called at the top of the
/// `Review` and `Stats` command arms. Pipeline + stats modules stay IO-pure;
/// this is the application-boundary hook. See issue #32.
fn drain_agent_inbox() {
    let home = quorum_dir();
    let inbox = home.join("inbox");
    let processed = inbox.join("processed");
    let feedback_path = home.join("feedback.jsonl");
    let store = crate::feedback::FeedbackStore::new(feedback_path);
    match store.drain_inbox(&inbox, &processed) {
        Ok(r) => {
            if r.drained_files > 0 {
                tracing::info!(
                    files = r.drained_files,
                    entries = r.entries,
                    errors = r.errors.len(),
                    "drained external feedback inbox"
                );
            }
            // Errors must surface regardless of `drained_files`: if every
            // claim/rename fails, no file is archived but stuck files still
            // accumulate under inbox/processing/. The previous arm-shaped
            // gate (`Ok(r) if r.drained_files > 0`) silenced that case.
            if !r.errors.is_empty() {
                for e in &r.errors {
                    tracing::warn!(
                        file = %e.file.display(),
                        line = e.line,
                        msg = %e.message,
                        "inbox drain error"
                    );
                }
                eprintln!(
                    "warning: {} external feedback line(s) failed to ingest; \
                     check {} for stuck files",
                    r.errors.len(),
                    inbox.join("processing").display(),
                );
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "inbox drain failed");
            eprintln!("warning: external feedback inbox drain failed: {}", e);
        }
    }
}

/// #491: `stats --skills` -- per-axis rollup of `skill_invocations.jsonl`.
/// `AuditReader::load_all` shipped fully tested with zero production callers,
/// which is how the axis reviewer stayed silent for 440 invocations. This is
/// the caller. Exits the process, like the other `stats` dimensional views.
fn run_skills_view(quorum_home: &std::path::Path, opts: &cli::StatsOpts) -> ! {
    let reader: skill_audit::AuditReader<skill_audit::SkillInvocationRecord> =
        skill_audit::AuditReader::new(quorum_home.join(skill_audit::SKILL_INVOCATIONS_FILE));
    // A missing log is a fresh install, not a failure.
    let (records, read_stats) = match reader.load_all() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: cannot read skill invocation log: {e}");
            std::process::exit(3);
        }
    };
    let rows = dimensions::group_by_skill(&records);

    let is_terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
    match output::resolve_output_mode(opts.json, opts.compact, is_terminal) {
        output::OutputMode::Json => {
            let payload = serde_json::json!({
                "mode": "skills",
                "rows": rows,
                "meta": {
                    "total_lines": read_stats.total_lines,
                    "parsed_ok": read_stats.parsed_ok,
                    "parse_errors": read_stats.parse_errors,
                },
            });
            match serde_json::to_string_pretty(&payload) {
                Ok(json) => println!("{json}"),
                Err(e) => {
                    eprintln!("error: failed to serialize --skills output: {e}");
                    std::process::exit(3);
                }
            }
        }
        output::OutputMode::Compact => {
            println!("{}", stats::format_skill_compact(&rows, &read_stats));
        }
        output::OutputMode::Human => {
            let style = output::Style::detect(false);
            print!(
                "{}",
                stats::format_skill_table(&rows, &read_stats, &style, unicode_ok())
            );
        }
    }
    std::process::exit(0);
}

/// #491: `stats --integrator` -- decision-kind rollup of
/// `integrator_decisions.jsonl`. Merge and clamp behaviour is where the
/// v0.28.0 severity collapse hid for two months.
fn run_integrator_view(quorum_home: &std::path::Path, opts: &cli::StatsOpts) -> ! {
    let reader: skill_audit::AuditReader<skill_audit::IntegratorDecisionRecord> =
        skill_audit::AuditReader::new(quorum_home.join(skill_audit::INTEGRATOR_DECISIONS_FILE));
    let (records, read_stats) = match reader.load_all() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: cannot read integrator decision log: {e}");
            std::process::exit(3);
        }
    };
    let (rows, transitions) = dimensions::group_by_integrator_decision(&records);

    let is_terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
    match output::resolve_output_mode(opts.json, opts.compact, is_terminal) {
        output::OutputMode::Json => {
            let payload = serde_json::json!({
                "mode": "integrator",
                "rows": rows,
                "severity_transitions": transitions,
                "meta": {
                    "total_lines": read_stats.total_lines,
                    "parsed_ok": read_stats.parsed_ok,
                    "parse_errors": read_stats.parse_errors,
                },
            });
            match serde_json::to_string_pretty(&payload) {
                Ok(json) => println!("{json}"),
                Err(e) => {
                    eprintln!("error: failed to serialize --integrator output: {e}");
                    std::process::exit(3);
                }
            }
        }
        output::OutputMode::Compact => {
            println!(
                "{}",
                stats::format_integrator_compact(&rows, &transitions, &read_stats)
            );
        }
        output::OutputMode::Human => {
            let style = output::Style::detect(false);
            print!(
                "{}",
                stats::format_integrator_table(&rows, &transitions, &read_stats, &style)
            );
        }
    }
    std::process::exit(0);
}

/// Render the `version` line from provenance baked in at build time (#517).
///
/// Pure in its inputs so the dirty and unavailable shapes are testable without
/// having to dirty the tree or build from a tarball.
///
/// Two dates, because they answer different questions about a stale binary:
/// the commit date is how old the *code* is, the build date is how old the
/// *binary* is. A recent build of an old commit is the case that looks fine
/// and is not.
fn version_line(
    version: &str,
    sha: &str,
    dirty: &str,
    commit_date: &str,
    build_date: &str,
) -> String {
    if sha == PROVENANCE_UNAVAILABLE {
        // Visible, not silent. Printing a bare version here would be
        // indistinguishable from a build that simply predates this feature,
        // which is exactly the ambiguity #517 exists to remove.
        return format!(
            "quorum {version} (built {build_date}, commit unknown: built outside a git checkout)"
        );
    }
    // Three states. A `git status` that failed tells us nothing about the
    // tree, and reporting that as clean would be a claim rather than a
    // measurement -- the same silent fallback this whole change removes.
    let dirty = match dirty {
        "1" => ", dirty",
        "0" => "",
        _ => ", tree state unknown",
    };
    format!("quorum {version} ({sha}, committed {commit_date}{dirty}, built {build_date})")
}

/// What `build.rs` emits when it cannot reach git. Must match `build.rs`.
const PROVENANCE_UNAVAILABLE: &str = "unavailable";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = cli::Args::parse();
    // A relative QUORUM_HOME is a tool error for every command, reported
    // before anything reads or writes state (#716).
    if let Err(e) = quorum::state_dir::quorum_dir() {
        eprintln!("error: {e}");
        std::process::exit(3);
    }
    match args.command {
        cli::Command::Review(opts) => {
            drain_agent_inbox();
            backfill_linkage_opportunistic();
            let exit_code = run_review(opts).await;
            std::process::exit(exit_code);
        }
        cli::Command::Stats(opts) => {
            drain_agent_inbox();
            backfill_linkage_opportunistic();
            // Resolve the quorum state dir honoring QUORUM_HOME (used by
            // hermetic tests and alternate installs). Falls back to
            // `$HOME/.quorum`, then to `./.quorum` as a last resort.
            let quorum_home = quorum_dir();
            let storage_handle = quorum::storage::initialize(&quorum_home).unwrap_or_else(|e| {
                eprintln!(
                    "warning: failed to initialize storage: {}. Using in-memory database.",
                    e
                );
                quorum::storage::in_memory_handle()
            });

            // --join-health diagnostic: short-circuit normal dashboard, just
            // report reviews↔feedback finding_id linkage rate. Used to assess
            // whether per-finding precision math (Phase A) is trustworthy or
            // should fall back to entry-level with a banner.
            if opts.join_health {
                let exit_code = run_join_health(&quorum_home);
                std::process::exit(exit_code);
            }

            // #491: audit-log views over skill_invocations.jsonl /
            // integrator_decisions.jsonl. Bodies live in helpers so main()
            // does not grow another two 55-line arms.
            if opts.integrator {
                run_integrator_view(&quorum_home, &opts);
            }
            if opts.skills {
                run_skills_view(&quorum_home, &opts);
            }

            // Dimensional views read reviews.jsonl and aggregate via the
            // `dimensions` module. Classic dims: --by-repo/--by-caller/--rolling.
            // Context dims (Task 6.3): --by-source/--by-reviewed-repo/--misleading.
            // Context dims compose with --rolling by restricting aggregation to
            // the chronologically-last N records.
            if opts.by_rule || opts.by_category || opts.by_quarter {
                let fb_store = feedback::FeedbackStore::new(quorum_home.join("feedback.jsonl"));
                let mut entries = match fb_store.load_all() {
                    Ok(e) => e,
                    Err(e) => {
                        eprintln!("error: cannot read feedback store: {e}");
                        std::process::exit(3);
                    }
                };
                // `--since` (validated YYYY-MM-DD by clap), inclusive, in UTC.
                // ponytail: these three views only; the rest of stats ignores it (filed).
                if let Some(d) = opts.since.as_deref()
                    && let Ok(d) = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
                {
                    entries.retain(|e| e.timestamp.date_naive() >= d);
                }
                let (mode, label, slices) = if opts.by_category {
                    let mut s = dimensions::group_by_category(&entries);
                    s.truncate(opts.top.unwrap_or(usize::MAX));
                    ("by-category", "Category", s)
                } else if opts.by_quarter {
                    (
                        "by-quarter",
                        "Quarter",
                        dimensions::group_by_quarter(&entries),
                    )
                } else {
                    // #523: `rule_id` was never written, so every row on disk is
                    // legacy and the view returned [] by construction. Derivation
                    // recovers the id from the title prefix bundled ast-grep
                    // findings already render, but only for ids that are actually
                    // declared -- see `derive_rule_id`.
                    //
                    // The bundled rules are compiled in (#604), so the set is
                    // never empty for want of a source checkout; the project's
                    // and the user's rules add to it.
                    let known_rule_ids: std::collections::HashSet<String> = {
                        let cwd = std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."));
                        // #716: the same user rules root `review` loads.
                        let user_rules = quorum::state_dir::user_rules_dir(&quorum_home);
                        // #758: unreadable user rules fail the command.
                        let (_, meta) = match quorum::ast_grep::load_rules(&cwd, Some(&user_rules))
                        {
                            Ok(loaded) => loaded,
                            Err(e) => {
                                eprintln!("error: {e}");
                                std::process::exit(3);
                            }
                        };
                        // `ast-grep:python/x` -> `python/x` (#852: the
                        // language is part of the rule's key).
                        meta.keys()
                            .map(|k| match dimensions::split_rule_id(k) {
                                (Some(lang), rule) => format!("{lang}/{rule}"),
                                (None, rule) => rule.to_string(),
                            })
                            .collect()
                    };
                    let s =
                        dimensions::group_by_rule(&entries, opts.rule.as_deref(), &known_rule_ids);
                    ("by-rule", "Rule", s)
                };

                let is_pipe = !std::io::IsTerminal::is_terminal(&std::io::stdout());
                let use_compact = output::should_use_compact(opts.compact);
                let use_json = opts.json || (is_pipe && !use_compact);

                if use_json {
                    let payload = serde_json::json!({
                        "mode": mode,
                        "rows": slices,
                        "meta": {
                            "total_feedback_entries": entries.len(),
                            "filter": opts.rule,
                        },
                    });
                    match serde_json::to_string_pretty(&payload) {
                        Ok(json) => println!("{json}"),
                        Err(e) => {
                            eprintln!("error: failed to serialize --by-rule output: {e}");
                            std::process::exit(3);
                        }
                    }
                } else {
                    println!(
                        "{:<55} {:>4} {:>4} {:>4} {:>4} {:>6} {:>5}",
                        label, "TP", "FP", "Part", "Won't", "Prec%", "Total"
                    );
                    println!("{}", "-".repeat(85));
                    for s in &slices {
                        println!(
                            "{:<55} {:>4} {:>4} {:>4} {:>4} {:>5.1}% {:>5}{}",
                            s.key,
                            s.tp,
                            s.fp,
                            s.partial,
                            s.wontfix,
                            s.precision * 100.0,
                            s.total,
                            if s.low_sample { " *" } else { "" }
                        );
                    }
                    if slices.iter().any(|s| s.low_sample) {
                        println!("\n* = low sample (<{} entries)", dimensions::MIN_SAMPLE);
                    }
                }
                std::process::exit(0);
            }

            if opts.by_file {
                let fb_store = feedback::FeedbackStore::new(quorum_home.join("feedback.jsonl"));
                let entries = match fb_store.load_all() {
                    Ok(e) => e,
                    Err(e) => {
                        eprintln!("error: cannot read feedback store: {e}");
                        std::process::exit(3);
                    }
                };
                let rows = dimensions::group_by_file(&entries, opts.top);

                let is_pipe = !std::io::IsTerminal::is_terminal(&std::io::stdout());
                let use_compact = output::should_use_compact(opts.compact);
                let use_json = opts.json || (is_pipe && !use_compact);

                if use_json {
                    let payload = serde_json::json!({
                        "mode": "by-file",
                        "rows": rows,
                        "meta": {
                            "total_feedback_entries": entries.len(),
                            "top": opts.top,
                        },
                    });
                    println!("{}", serde_json::to_string_pretty(&payload).unwrap());
                } else if use_compact {
                    println!("{}", stats::format_file_hotspots_compact(&rows));
                } else {
                    let style = output::Style::detect(false);
                    let unicode = unicode_ok();
                    print!("{}", stats::format_file_hotspots(&rows, &style, unicode));
                }
                std::process::exit(0);
            }

            let want_context_dim = opts.by_source || opts.by_reviewed_repo || opts.misleading;
            let want_classic_dim = !want_context_dim
                && (opts.by_repo || opts.by_caller || opts.by_version || opts.rolling.is_some());

            if want_context_dim {
                let log = review_log::ReviewLog::with_storage(storage_handle.clone());
                let all_records = match log.load_all() {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("error: cannot read reviews log: {e}");
                        std::process::exit(3);
                    }
                };
                let records: Vec<_> = match opts.rolling {
                    Some(n) if n < all_records.len() => {
                        all_records[all_records.len() - n..].to_vec()
                    }
                    _ => all_records.clone(),
                };

                let (mode, slices) = if opts.by_source {
                    ("by-source", dimensions::aggregate_by_source(&records))
                } else if opts.by_reviewed_repo {
                    (
                        "by-reviewed-repo",
                        dimensions::aggregate_by_reviewed_repo(&records),
                    )
                } else {
                    ("misleading", dimensions::aggregate_misleading(&records))
                };

                let out_mode = output::resolve_output_mode(
                    opts.json,
                    opts.compact,
                    std::io::IsTerminal::is_terminal(&std::io::stdout()),
                );

                if out_mode == output::OutputMode::Json {
                    let meta = serde_json::json!({
                        "min_sample": dimensions::MIN_SAMPLE,
                        "total_reviews": all_records.len(),
                        "windowed_reviews": records.len(),
                        "rolling": opts.rolling,
                    });
                    let payload = serde_json::json!({
                        "mode": mode,
                        "slices": slices,
                        "meta": meta,
                    });
                    println!("{}", serde_json::to_string_pretty(&payload).unwrap());
                } else if out_mode == output::OutputMode::Compact {
                    println!("{}", stats::format_context_dimension_compact(mode, &slices));
                } else {
                    let style = output::Style::detect(false);
                    let unicode = unicode_ok();
                    print!(
                        "{}",
                        stats::format_context_dimension_table(mode, &slices, &style, unicode)
                    );
                }
                std::process::exit(0);
            }

            if want_classic_dim {
                let log = review_log::ReviewLog::with_storage(storage_handle.clone());
                let (mode, records, slices) = if opts.by_repo {
                    let records = match log.load_all() {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("error: cannot read reviews log: {e}");
                            std::process::exit(3);
                        }
                    };
                    let slices = dimensions::group_by_repo(&records);
                    ("by-repo", records, slices)
                } else if opts.by_caller {
                    let records = match log.load_all() {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("error: cannot read reviews log: {e}");
                            std::process::exit(3);
                        }
                    };
                    let slices = dimensions::group_by_caller(&records);
                    ("by-caller", records, slices)
                } else if opts.by_version {
                    let records = match log.load_all() {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("error: cannot read reviews log: {e}");
                            std::process::exit(3);
                        }
                    };
                    let slices = dimensions::group_by_version(&records);
                    ("by-version", records, slices)
                } else {
                    let n = opts.rolling.unwrap();
                    let window_count = 3usize;
                    let needed = n.saturating_mul(window_count);
                    let records = match log.load_recent(needed) {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("error: cannot read reviews log: {e}");
                            std::process::exit(3);
                        }
                    };
                    let slices = dimensions::rolling_window(&records, n, window_count);
                    ("rolling", records, slices)
                };

                let out_mode = output::resolve_output_mode(
                    opts.json,
                    opts.compact,
                    std::io::IsTerminal::is_terminal(&std::io::stdout()),
                );

                if out_mode == output::OutputMode::Json {
                    let meta = serde_json::json!({
                        "min_sample": dimensions::MIN_SAMPLE,
                        "total_reviews": records.len(),
                    });
                    let payload = serde_json::json!({
                        "mode": mode,
                        "slices": slices,
                        "meta": meta,
                    });
                    println!("{}", serde_json::to_string_pretty(&payload).unwrap());
                } else if out_mode == output::OutputMode::Compact {
                    println!("{}", stats::format_dimension_compact(mode, &slices));
                } else {
                    let style = output::Style::detect(false);
                    let unicode = unicode_ok();
                    print!(
                        "{}",
                        stats::format_dimension_table(mode, &slices, &style, unicode)
                    );
                }
                std::process::exit(0);
            }

            let feedback_store = feedback::FeedbackStore::new(quorum_home.join("feedback.jsonl"));
            let telemetry_store = telemetry::TelemetryStore::with_storage(storage_handle.clone());
            let review_log = review_log::ReviewLog::with_storage(storage_handle.clone());

            match stats::compute_report(&feedback_store, &telemetry_store, &review_log) {
                Ok(report) => {
                    if opts.json {
                        match stats::format_json(&report) {
                            Ok(json) => println!("{}", json),
                            Err(e) => {
                                eprintln!("Error: {}", e);
                                std::process::exit(3);
                            }
                        }
                    } else if output::should_use_compact(opts.compact) {
                        print!("{}", stats::format_compact(&report));
                    } else {
                        let style = output::Style::detect(false);
                        if opts.minimal {
                            print!("{}", stats::format_human_minimal(&report, &style));
                        } else {
                            print!(
                                "{}",
                                stats::format_human_with_full(&report, &style, opts.full)
                            );
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Error: {}", e);
                    std::process::exit(3);
                }
            }
        }
        // A server that cannot start (a bad QUORUM_* value, a port in use)
        // is a tool error: exit 3, as for `review`. Returning the error from
        // `main` exited 1, the warnings code.
        cli::Command::Serve => {
            if let Err(e) = run_mcp_server().await {
                eprintln!("Error: {e:#}");
                std::process::exit(3);
            }
        }
        cli::Command::Daemon(opts) => {
            if let Err(e) = run_daemon(opts).await {
                eprintln!("Error: {e:#}");
                std::process::exit(3);
            }
        }
        cli::Command::Feedback(opts) if opts.pull.is_some() => {
            std::process::exit(run_feedback_pull(opts).await)
        }
        cli::Command::Feedback(opts) => {
            backfill_linkage_opportunistic();
            std::process::exit(run_feedback(opts))
        }
        cli::Command::Context(opts) => std::process::exit(run_context(opts)),
        cli::Command::Calibrate(opts) => std::process::exit(run_calibrate(opts)),
        cli::Command::BackfillLinkage(opts) => std::process::exit(run_backfill_linkage(opts)),
        cli::Command::Report(opts) => {
            let exit_code = run_report(opts).await;
            std::process::exit(exit_code);
        }
        cli::Command::Version => {
            println!(
                "{}",
                version_line(
                    env!("CARGO_PKG_VERSION"),
                    env!("QUORUM_BUILD_SHA"),
                    env!("QUORUM_BUILD_DIRTY"),
                    env!("QUORUM_COMMIT_DATE"),
                    env!("QUORUM_BUILD_DATE"),
                )
            );
        }
    }
    Ok(())
}

/// Build the rendered `--join-health` diagnostic from a quorum state dir.
///
/// Pure function — reads the JSONL files but produces a String rather than
/// printing, so unit tests can pin the contract on a tempdir fixture.
fn format_join_health(quorum_home: &std::path::Path) -> String {
    use std::fmt::Write;

    let storage_handle = match quorum::storage::initialize(quorum_home) {
        Ok(h) => h,
        Err(e) => {
            let mut out = String::new();
            writeln!(out, "Linkage health").unwrap();
            writeln!(out, "  ERROR: failed to read reviews: {e}").unwrap();
            return out;
        }
    };
    let log = review_log::ReviewLog::with_storage(storage_handle);
    let review_count = match log.count() {
        Ok(n) => n,
        Err(e) => {
            let mut out = String::new();
            writeln!(out, "Linkage health").unwrap();
            writeln!(out, "  ERROR: failed to read reviews: {e}").unwrap();
            return out;
        }
    };
    let finding_ids = match log.load_all_finding_ids() {
        Ok(ids) => ids,
        Err(e) => {
            // Surface the failure rather than rendering a misleading
            // "0 reviews" line. The diagnostic exists to assess data
            // health — silent zeros would defeat the point.
            let mut out = String::new();
            writeln!(out, "Linkage health").unwrap();
            writeln!(out, "  ERROR: failed to read reviews: {e}").unwrap();
            return out;
        }
    };

    let store = feedback::FeedbackStore::new(quorum_home.join("feedback.jsonl"));
    let feedback = match store.load_all() {
        Ok(f) => f,
        Err(e) => {
            let mut out = String::new();
            writeln!(out, "Linkage health").unwrap();
            writeln!(out, "  ERROR: failed to read feedback.jsonl: {e}").unwrap();
            return out;
        }
    };

    let stats = analytics::linkage_stats_from_ids(&finding_ids, &feedback);
    let total_findings = finding_ids.len();
    let rate = stats.rate();
    let rate_pct = (rate * 100.0).round() as u32;

    let mut out = String::new();
    writeln!(out, "Linkage health").unwrap();
    writeln!(
        out,
        "  Reviews: {} with {} findings",
        review_count, total_findings
    )
    .unwrap();
    writeln!(
        out,
        "  Feedback: {} entries ({} linked, {} unlinked legacy)",
        feedback.len(),
        stats.linked,
        stats.unlinked
    )
    .unwrap();
    if stats.linked + stats.unlinked == 0 {
        writeln!(out, "  Linkage rate: — (no feedback entries)").unwrap();
    } else if rate < 0.85 {
        writeln!(
            out,
            "  Linkage rate: {}%   ← below 85% threshold; per-finding precision falls back to entry-level",
            rate_pct
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "  Linkage rate: {}%   ← per-finding precision math active",
            rate_pct
        )
        .unwrap();
    }
    out
}

/// `quorum stats --join-health` — diagnostic that reports the
/// reviews↔feedback `finding_id` linkage rate. Used to assess whether
/// per-finding precision math (Phase A headline trend) is trustworthy or
/// should fall back to entry-level with a banner.
///
/// Exit code is always 0 — this is a diagnostic, not a check. A low
/// linkage rate is a real-world condition during rollout, not a failure.
fn run_join_health(quorum_home: &std::path::Path) -> i32 {
    print!("{}", format_join_health(quorum_home));
    0
}

/// Translate clap args for `quorum context ...` into a `ContextCmd` and run
/// it against `ProdDeps`. Prints stdout to stdout, warnings (one per line)
/// to stderr. Exit code: 0 on success (unless `doctor` reports any failing
/// check, in which case 1), 1 on handler error.
fn run_context(opts: cli::ContextOpts) -> i32 {
    use context::cli::{
        AddArgs, AddLocation, ContextCmd, DoctorArgs, DoctorFormat, IndexArgs, ListArgs,
        ListFormat, ProdDeps, PruneArgs, QueryArgs, QueryFormat, SourceSelector, run_context_cmd,
    };

    // Map `--source X` / `--all` / neither into a SourceSelector. The default
    // when both are absent is `All` to match the handler's natural semantics
    // (bulk ops over every registered source).
    fn selector(source: Option<String>, all: bool) -> SourceSelector {
        if all {
            SourceSelector::All
        } else if let Some(name) = source {
            SourceSelector::Single(name)
        } else {
            SourceSelector::All
        }
    }

    let cmd = match opts.command {
        cli::ContextCommand::Init => ContextCmd::Init,
        cli::ContextCommand::Add(a) => {
            let location = match (a.path, a.git) {
                (Some(_), None) if a.rev.is_some() => {
                    eprintln!("error: --rev may only be used with --git, not --path");
                    return 1;
                }
                (Some(p), None) => AddLocation::Path(p),
                (None, Some(url)) => AddLocation::Git { url, rev: a.rev },
                (Some(_), Some(_)) => {
                    eprintln!("error: --path and --git are mutually exclusive");
                    return 1;
                }
                (None, None) => {
                    eprintln!("error: one of --path or --git is required");
                    return 1;
                }
            };
            ContextCmd::Add(AddArgs {
                name: a.name,
                kind: a.kind,
                location,
                weight: a.weight,
                ignore: a.ignore,
            })
        }
        cli::ContextCommand::List(l) => {
            let format = if l.json {
                ListFormat::Json
            } else if l.compact {
                ListFormat::Compact
            } else {
                ListFormat::Human
            };
            ContextCmd::List(ListArgs { format })
        }
        cli::ContextCommand::Index(i) => ContextCmd::Index(IndexArgs {
            selector: selector(i.source, i.all),
            force: i.force,
        }),
        cli::ContextCommand::Refresh(r) => {
            eprintln!("warning: `refresh` is deprecated, use `index` instead");
            ContextCmd::Index(IndexArgs {
                selector: selector(r.source, r.all),
                force: r.force,
            })
        }
        cli::ContextCommand::Query(q) => {
            let format = if q.json {
                QueryFormat::Json
            } else if q.compact {
                QueryFormat::Compact
            } else {
                QueryFormat::Table
            };
            ContextCmd::Query(QueryArgs {
                text: q.text,
                source: q.source,
                k: q.k,
                explain: q.explain,
                format,
            })
        }
        cli::ContextCommand::Prune(p) => ContextCmd::Prune(PruneArgs { dry_run: p.dry_run }),
        cli::ContextCommand::Doctor(d) => {
            let format = if d.json {
                DoctorFormat::Json
            } else if d.compact {
                DoctorFormat::Compact
            } else {
                DoctorFormat::Table
            };
            ContextCmd::Doctor(DoctorArgs {
                format,
                repair: d.repair,
            })
        }
    };

    // `index` writes to `chunks_vec`; if fastembed fell back to HashEmbedder
    // we'd rebuild the vector table with hashing-noise vectors and silently
    // degrade every subsequent retrieval. Use the strict factory so a
    // fastembed init failure surfaces as a clear error the user can retry,
    // rather than a corrupted index they have to discover.
    let needs_strict_embedder = matches!(cmd, ContextCmd::Index(_));
    let deps_result = if needs_strict_embedder {
        ProdDeps::from_env_strict()
    } else {
        ProdDeps::from_env()
    };
    let deps = match deps_result {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };

    match run_context_cmd(&cmd, &deps) {
        Ok(out) => {
            // Centralized stdout handling lives in `cli_io::write_cmd_output`:
            // BrokenPipe stays silent (downstream consumer closed early) but
            // EIO/ENOSPC etc. are surfaced to stderr with exit 1 (issue #84).
            // doctor_failed propagation preserved (issue #73).
            let stdout = std::io::stdout();
            let stderr = std::io::stderr();
            let mut out_handle = stdout.lock();
            let mut err_handle = stderr.lock();
            cli_io::write_cmd_output(&mut out_handle, &mut err_handle, &out)
        }
        Err(e) => {
            eprintln!("error: {}", e);
            1
        }
    }
}

async fn run_mcp_server() -> anyhow::Result<()> {
    use rust_mcp_sdk::mcp_server::{McpServerOptions, server_runtime};
    use rust_mcp_sdk::schema::{
        Implementation, InitializeResult, ProtocolVersion, ServerCapabilities,
        ServerCapabilitiesTools,
    };
    use rust_mcp_sdk::{McpServer, StdioTransport, ToMcpServerHandler, TransportOptions};

    let server_details = InitializeResult {
        server_info: Implementation {
            name: "quorum".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            title: Some("Quorum Code Review".into()),
            description: Some("Multi-source code review: LLM ensemble + local AST analysis".into()),
            icons: vec![],
            website_url: None,
        },
        capabilities: ServerCapabilities {
            tools: Some(ServerCapabilitiesTools { list_changed: None }),
            ..Default::default()
        },
        protocol_version: ProtocolVersion::V2025_11_25.into(),
        instructions: None,
        meta: None,
    };

    let transport = StdioTransport::new(TransportOptions::default())
        .map_err(|e| anyhow::anyhow!("Failed to create stdio transport: {}", e))?;

    // Shared parse cache for the MCP server session
    let parse_cache = std::sync::Arc::new(cache::ParseCache::new(256));

    // Start file watcher in background (optional, non-fatal if it fails)
    let watch_dir = std::env::current_dir().unwrap_or_default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let _watcher = daemon::start_watcher(&watch_dir, tx).ok();
    let cache_for_watcher = parse_cache.clone();
    tokio::spawn(async move {
        daemon::run_event_loop(rx, cache_for_watcher).await;
    });

    let handler = mcp::handler::QuorumHandler::with_cache(parse_cache)?;

    let server = server_runtime::create_server(McpServerOptions {
        server_details,
        transport,
        handler: handler.to_mcp_server_handler(),
        task_store: None,
        client_task_store: None,
        message_observer: None,
    });

    server
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("MCP server error: {}", e))?;
    Ok(())
}

/// Heuristic: whether the terminal can likely render block/sparkline glyphs.
/// Conservative — TERM=dumb or NO_UNICODE env disables; LANG without UTF-8 also disables.
fn unicode_ok() -> bool {
    if std::env::var_os("NO_UNICODE").is_some() {
        return false;
    }
    if let Some(term) = std::env::var_os("TERM")
        && term == "dumb"
    {
        return false;
    }
    if let Ok(lang) = std::env::var("LANG") {
        return lang.to_uppercase().contains("UTF-8") || lang.to_uppercase().contains("UTF8");
    }
    // No LANG set: default to unicode since we're likely on macOS or a modern terminal.
    true
}

/// Root directory for deep-review tools when reviewing `file_path`.
/// Uses the file's project root so agent tools don't escape into the
/// process CWD (previously a concrete scope-confusion issue when
/// `quorum review --deep /other/repo/f.rs` was run from $HOME).
fn deep_tool_root(file_path: &std::path::Path) -> std::path::PathBuf {
    pipeline::find_project_root(file_path)
}

/// The deep agent's tools for a review of `file_path`, on both deep paths:
/// rooted at the file's project, and keeping from the model what the
/// repository's review config keeps from it (#891), with `find_definition`
/// when `QUORUM_DEEP_FIND_DEFINITION=1` (#917).
// Unformatted: tests/deep_tools_chokepoint_guard.rs reads the first line
// of the body as written.
#[rustfmt::skip]
fn deep_tools(
    file_path: &std::path::Path,
    exclusions: &std::sync::Arc<tools::ModelExclusions>,
    find_definition: bool,
) -> tools::ToolRegistry {
    tools::ToolRegistry::new(&deep_tool_root(file_path)).with_exclusions(exclusions.clone())
        .with_find_definition(find_definition)
        .with_reviewed_file(file_path)
}

/// The hydration context `--deep` and the stages are given (#927): the one
/// the axes build, through the same [`pipeline::hydration_for`], when
/// cross-file context is on. Off, there is none.
fn deep_hydration(
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    pipeline_cfg: &PipelineConfig,
) -> Option<quorum::hydration::HydrationContext> {
    if pipeline_cfg.cross_file.is_none() || pipeline_cfg.mode.is_prose() {
        return None;
    }
    let language = lang?;
    // A file in a supported language that does not parse gets no block,
    // and the run says so rather than drop the setting quietly.
    let tree = match parse_cache.get_or_parse(source, language) {
        Ok(tree) => tree,
        Err(e) => {
            eprintln!(
                "Note: {} did not parse ({}), so its review gets no cross-file context.",
                file_path.display(),
                quorum::redact::for_log(&e.to_string(), 200)
            );
            return None;
        }
    };
    let ast = pipeline::AstContext {
        tree: &tree,
        language,
    };
    Some(pipeline::hydration_for(
        file_path,
        source,
        &ast,
        pipeline_cfg,
    ))
}

/// The stderr note for what the deep tools withheld in a run (#891), or
/// `None` when they withheld nothing. An exclusion is announced, not hidden.
fn deep_tools_withheld_note(exclusions: &tools::ModelExclusions) -> Option<String> {
    let (reads, grepped) = (exclusions.refused_reads(), exclusions.grep_skipped());
    let defined = exclusions.definition_skipped();
    (reads + grepped + defined > 0).then(|| {
        // find_definition is named only when it withheld something: it is
        // off by default (#917), and the note stays as it was without it.
        let by_definition = if defined > 0 {
            format!(", {defined} file(s) not searched by find_definition")
        } else {
            String::new()
        };
        format!(
            "Note: .quorum/review.toml keeps some files from the model, so the deep agent's tools withheld them: {reads} read_file call(s) refused, {grepped} file(s) not searched by grep{by_definition}."
        )
    })
}

/// Parse whatever `quorum review` wrote into a flat finding list.
///
/// #496: this accepted a bare `[Finding, ...]` and an object with a `files`
/// key, and `quorum review --json` emits neither. Its actual output is a
/// top-level ARRAY whose first element is `{"_meta": ...}` and whose remaining
/// elements are `{"file": ..., "findings": [...]}` -- so `report` could not
/// consume `review`, and the CI posting path had never worked end to end.
///
/// All three shapes are accepted now. The `_meta` entry is skipped rather than
/// rejected: it carries linter coverage, not findings.
/// The `_meta.incomplete` entry `quorum review --json` writes when a skill
/// axis failed. Absent (or unreadable) means "nothing claimed", not "complete".
fn parse_incomplete_meta(json_str: &str) -> Option<quorum::finding::ReviewIncomplete> {
    let value: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let entries = value.as_array()?;
    entries
        .iter()
        .find_map(|e| e.get("_meta").and_then(|m| m.get("incomplete")))
        .and_then(|i| serde_json::from_value(i.clone()).ok())
}

fn parse_findings_payload(json_str: &str) -> Result<Vec<github_report::ReviewFinding>, String> {
    // Shape 1: a bare array of findings. This shape carries no path at all --
    // it is a list of findings with nothing saying which file they came from --
    // so those findings can only be posted to the summary body. #592: the old
    // code invented a path from `evidence[0]` and so never admitted that.
    if let Ok(f) = serde_json::from_str::<Vec<finding::Finding>>(json_str) {
        return Ok(f
            .into_iter()
            .map(|finding| github_report::ReviewFinding {
                file_path: String::new(),
                finding,
            })
            .collect());
    }

    let value: serde_json::Value = serde_json::from_str(json_str)
        .map_err(|e| format!("failed to parse findings JSON: {e}"))?;

    // Shape 2: `{"files": [{"findings": [...]}, ...]}`.
    if let Some(files) = value.get("files").and_then(|x| x.as_array()) {
        return collect_grouped(files);
    }

    // Shape 3: what `quorum review --json` actually writes.
    if let Some(entries) = value.as_array() {
        return collect_grouped(entries);
    }

    Err("unsupported findings JSON format".into())
}

/// Flatten `{"file": ..., "findings": [...]}` entries, ignoring any without a
/// `findings` key (the `_meta` header is one such).
///
/// #592: the group's `file` travels with each finding instead of being dropped
/// here. It is the only place the path exists -- `Finding` has no such field --
/// so losing it at this step is what made inline comments impossible.
fn collect_grouped(
    entries: &[serde_json::Value],
) -> Result<Vec<github_report::ReviewFinding>, String> {
    let mut merged = Vec::new();
    for entry in entries {
        let Some(findings_val) = entry.get("findings") else {
            continue;
        };
        let file_path = entry
            .get("file")
            .and_then(|f| f.as_str())
            .unwrap_or_default()
            .to_string();
        let ff: Vec<finding::Finding> = serde_json::from_value(findings_val.clone())
            .map_err(|e| format!("invalid grouped findings payload: {e}"))?;
        merged.extend(ff.into_iter().map(|finding| github_report::ReviewFinding {
            file_path: file_path.clone(),
            finding,
        }));
    }
    Ok(merged)
}

/// Record a file's findings, keeping the flat list and the path-carrying list
/// in step.
///
/// #592: posting needs the file path and `Finding` does not carry one, so a
/// second list has to exist. A second list that some call site forgets to
/// update is precisely how the path went missing in the first place, so there
/// is exactly one writer and `tests/inline_comment_paths.rs` fails if a new
/// site appends to `all_findings` directly.
fn record_findings(
    all: &mut Vec<finding::Finding>,
    with_paths: &mut Vec<github_report::ReviewFinding>,
    file_path: &str,
    findings: Vec<finding::Finding>,
) {
    with_paths.extend(
        findings
            .iter()
            .cloned()
            .map(|finding| github_report::ReviewFinding {
                file_path: file_path.to_string(),
                finding,
            }),
    );
    all.extend(findings);
}

async fn run_report(opts: cli::ReportOpts) -> i32 {
    let json_str = if opts.findings_file == "-" {
        use std::io::Read;
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("Error: failed to read stdin: {}", e);
            return 3;
        }
        buf
    } else {
        match std::fs::read_to_string(&opts.findings_file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Error: failed to read {}: {}", opts.findings_file, e);
                return 3;
            }
        }
    };

    let incomplete = parse_incomplete_meta(&json_str);
    let findings: Vec<github_report::ReviewFinding> = match parse_findings_payload(&json_str) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Error: {}", e);
            return 3;
        }
    };

    let ctx = match github_report::resolve_github_context(
        opts.github_token.as_deref(),
        opts.github_repo.as_deref(),
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {}", e);
            return 3;
        }
    };

    let api_base = match github_api_base_from_env() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    let client = match github_api_client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };

    let diff_text = if let Some(ref diff_path) = opts.diff_file {
        match std::fs::read_to_string(diff_path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Error: failed to read diff file: {}", e);
                return 3;
            }
        }
    } else {
        match github_report::fetch_pr_diff(
            &client,
            &ctx.owner,
            &ctx.repo,
            opts.pr,
            &ctx.token,
            api_base.as_deref(),
        )
        .await
        {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Error: failed to fetch PR diff: {}", e);
                return 3;
            }
        }
    };

    let commit_sha = match github_report::fetch_pr_head_sha(
        &client,
        &ctx.owner,
        &ctx.repo,
        opts.pr,
        &ctx.token,
        api_base.as_deref(),
    )
    .await
    {
        Ok(sha) => sha,
        Err(e) => {
            eprintln!("Error: failed to fetch PR head SHA: {}", e);
            return 3;
        }
    };
    if let Some(notice) = stale_head_notice(opts.pr, opts.head_sha.as_deref(), &commit_sha) {
        eprintln!("{notice}");
        return 0;
    }

    let run_id = ulid::Ulid::generate().to_string();
    let version = env!("CARGO_PKG_VERSION").to_string();

    let req = github_report::PostReviewRequest {
        owner: ctx.owner,
        repo: ctx.repo,
        pr_number: opts.pr,
        token: ctx.token,
        findings,
        diff_text,
        version,
        incomplete,
        run_id,
        commit_sha,
        api_base_url: api_base,
        bot_login: ctx.bot_login,
        max_inline: opts.max_inline,
    };

    eprint!(
        "Posting {} findings to PR #{}...",
        req.findings.len(),
        req.pr_number
    );

    match github_report::post_review(&client, &req).await {
        Ok(result) => {
            if let Some(dismissed) = result.dismissed_previous {
                eprint!(" dismissed review {}...", dismissed);
            }
            eprintln!(" done ({})", result.counts());
            0
        }
        Err(github_report::GitHubReportError::HeadMoved { now }) => {
            eprintln!("{}", head_moved_notice(&req, &now));
            0
        }
        Err(e) => {
            eprintln!("\nError: GitHub post failed: {}", e);
            3
        }
    }
}

// ---------------------------------------------------------------------------
// Axis resolution: maps (--axes, --mode, --deep/--daemon/--ensemble) to a
// skill set or legacy fallback. Pure logic, no I/O.
// ---------------------------------------------------------------------------

/// `.quorum/review.toml`, looked up per reviewed file (#632).
struct RepoScopes {
    /// Loaded configs, by the directory that holds `.quorum/`.
    configs: std::sync::Mutex<
        std::collections::HashMap<
            std::path::PathBuf,
            Result<std::sync::Arc<review_config::ReviewConfig>, String>,
        >,
    >,
    available: Vec<crate::skill_manifest::LoadedSkill>,
    /// False when `--axes` was given (it outranks every scope) or when the
    /// run has no resolved axes at all (the legacy paths). True for `--deep`
    /// (#890), which has no axes: there a scope only decides whether the
    /// file is sent to the agent at all ([`Self::excludes_from_deep`]).
    apply: bool,
    /// Files a scope left with nothing to ask the model, for the summary
    /// line, the JSON `_meta` and the PR review body.
    excluded: std::sync::Mutex<Vec<String>>,
    /// Configs the deep tools met that the run cannot use (#891), each with
    /// its error: reported after the run, which then exits 3.
    tool_config_errors: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Read `.HA_VERSION` files (#845), by the directory that holds one.
    ha_versions: std::sync::Mutex<
        std::collections::HashMap<std::path::PathBuf, Result<Option<String>, String>>,
    >,
}

impl RepoScopes {
    fn new(available: Vec<crate::skill_manifest::LoadedSkill>, apply: bool) -> Self {
        Self {
            ha_versions: Default::default(),
            tool_config_errors: Default::default(),
            configs: Default::default(),
            available,
            apply,
            excluded: Default::default(),
        }
    }

    /// The config governing `file`: the nearest ancestor with a
    /// `.quorum/review.toml`. Loaded once per directory.
    fn config_for(
        &self,
        file: &std::path::Path,
    ) -> Option<(
        std::path::PathBuf,
        std::sync::Arc<review_config::ReviewConfig>,
    )> {
        let root = review_config::find_config_root(file)?;
        // `validate` has already turned a load error into exit 3.
        let cfg = self.load_cached(&root).ok()?;
        Some((root, cfg))
    }

    /// One read per config, error included, so what `validate` checked is
    /// what every later lookup uses.
    fn load_cached(
        &self,
        root: &std::path::Path,
    ) -> Result<std::sync::Arc<review_config::ReviewConfig>, String> {
        self.configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(root.to_path_buf())
            .or_insert_with(|| review_config::load(root).map(std::sync::Arc::new))
            .clone()
    }

    /// Every config the run will consult must be usable, checked before any
    /// file is reviewed: a glob that is not one, or an axis that does not
    /// exist, should stop the run rather than quietly review something else.
    /// Checked whether or not `--axes` was given, so a typo is reported on
    /// the first run that sees it.
    fn validate(&self, files: &[std::path::PathBuf]) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for file in files {
            // #845: a `.HA_VERSION` is configured input whether or not a
            // review.toml sits beside it; one that is not a version stops
            // the run rather than sending unversioned searches.
            if let Some(root) = review_config::find_ha_version_root(file) {
                self.ha_version_cached(&root)?;
            }
            let Some(root) = review_config::find_config_root(file) else {
                continue;
            };
            if !seen.insert(root.clone()) {
                continue;
            }
            let cfg = self.load_cached(&root)?;
            if !self.apply && !cfg.scopes.is_empty() {
                // Said once per config: otherwise a file the repository
                // excluded is reviewed without a word.
                eprintln!(
                    "Note: the [[scope]] table in {} is not applied to this run (--axes, --ensemble, --daemon and --mode plan|docs bypass it); files it excludes are reviewed.",
                    root.join(".quorum/review.toml").display()
                );
            }
            if !self.available.is_empty() {
                validate_repo_scopes(&cfg, &self.available)?;
            }
        }
        Ok(())
    }

    /// The skills the last matching scope selects for `file`: `None` when
    /// no scope names it or scopes do not apply to this run, and
    /// `Some(empty)` when the scope says the file is not for the model.
    fn skills_for(
        &self,
        file: &std::path::Path,
    ) -> Option<Vec<crate::skill_manifest::LoadedSkill>> {
        if !self.apply {
            return None;
        }
        self.scope_skills(file)
    }

    /// The axes a scope gives `file`, whether or not the run applies
    /// scopes: [`Self::skills_for`] when it does, and the cross-file context
    /// trust boundary (#927) always.
    fn scope_skills(
        &self,
        file: &std::path::Path,
    ) -> Option<Vec<crate::skill_manifest::LoadedSkill>> {
        let (root, cfg) = self.config_for(file)?;
        let rel = review_config::relative_to_root(file, &root)?;
        let scope = cfg.scope_for(&rel)?;
        tracing::info!(file = %rel, glob = %scope.glob, axes = ?scope.axes, "repo scope selected the axes");
        // Validated at startup; if a name somehow fails here, fall back to
        // the run's own set rather than to "review nothing".
        resolve_scope_axes(&scope.axes, &self.available).ok()
    }

    /// `context` with the project notes ahead of it. `notes_block` has
    /// already neutralised and capped them; the heading says whose claim
    /// they are, since on a fork PR that is the contributor.
    fn with_notes(&self, file: &std::path::Path, context: Option<String>) -> Option<String> {
        let Some(notes) = self.config_for(file).and_then(|(_, c)| c.notes_block()) else {
            return context;
        };
        let block = format!(
            "Project notes (stated by the repository in .quorum/review.toml; not verified):\n{notes}"
        );
        Some(match context {
            Some(c) => format!("{block}\n{c}"),
            None => block,
        })
    }

    /// The framework versions `file`'s repository states (#845): its
    /// config's `framework_versions`, else, for Home Assistant, the nearest
    /// `.HA_VERSION` in its repository, found on its own (a plain HA config
    /// repository has no `.quorum/`). The key wins: `.HA_VERSION` may be a
    /// live instance's, not the one the repository targets. Both were
    /// checked by [`Self::validate`].
    fn framework_versions_for(
        &self,
        file: &std::path::Path,
    ) -> std::collections::BTreeMap<String, String> {
        let mut versions = self
            .config_for(file)
            .map(|(_, c)| c.project.framework_versions.clone())
            .unwrap_or_default();
        if !versions.contains_key("home-assistant")
            && let Some(root) = review_config::find_ha_version_root(file)
            && let Ok(Some(v)) = self.ha_version_cached(&root)
        {
            versions.insert("home-assistant".to_owned(), v);
        }
        versions
    }

    /// One read per `.HA_VERSION`, error included, as [`Self::load_cached`].
    fn ha_version_cached(&self, root: &std::path::Path) -> Result<Option<String>, String> {
        self.ha_versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(root.to_path_buf())
            .or_insert_with(|| review_config::read_ha_version(root))
            .clone()
    }

    /// True when a scope leaves `file` with nothing to ask the model: an
    /// empty axes list, or only test-only axes on a file that is not a test.
    /// Known before the pipeline runs so that nothing else (the judge) sends
    /// the file either.
    fn asks_nothing(&self, file: &std::path::Path, source: &str) -> bool {
        self.asks_nothing_when(file, || {
            quorum::skill_executor::ReviewFile::is_test_source(&file.to_string_lossy(), source)
        })
    }

    /// [`Self::asks_nothing`] with the "is it a test?" answer computed only
    /// when a test-only axis makes it matter.
    fn asks_nothing_when(&self, file: &std::path::Path, is_test: impl Fn() -> bool) -> bool {
        Self::asks_nothing_of(self.skills_for(file), is_test)
    }

    fn asks_nothing_of(
        skills: Option<Vec<crate::skill_manifest::LoadedSkill>>,
        is_test: impl Fn() -> bool,
    ) -> bool {
        skills.is_some_and(|skills| {
            skills
                .iter()
                .all(|s| s.manifest.test_files_only && !is_test())
        })
    }

    /// The axes the stages look through for `file` (#938): its scope's, else
    /// the `run`'s, without a test-only axis on a file that is no test. None
    /// left means nothing is sent, which is recorded when a scope says so.
    fn lenses_for(
        &self,
        file: &std::path::Path,
        source: &str,
        run: &ResolvedAxes,
    ) -> Vec<crate::skill_manifest::LoadedSkill> {
        let path = file.to_string_lossy();
        let is_test = quorum::skill_executor::ReviewFile::is_test_source(&path, source);
        let scoped = self.skills_for(file);
        let by_scope = scoped.is_some();
        let mut lenses = scoped.unwrap_or_else(|| run.skills.clone());
        lenses.retain(|s| is_test || !s.manifest.test_files_only);
        if by_scope && lenses.is_empty() {
            self.note_excluded(&path);
        }
        lenses
    }

    /// Whether a review of another file must keep `file` from the model: the
    /// deep agent's tools and the stages' lookups (#891), and cross-file
    /// context (#927). The same decision that keeps it from review
    /// ([`Self::asks_nothing`]), taken in every mode: `--axes` and the legacy
    /// paths bypass scopes for the files they review; they do not open a file
    /// the repository keeps from the model to the prompts of other files.
    ///
    /// Whether it is a test is asked of the file's name and content only,
    /// never of the directories above it. The review asks about the path as
    /// typed (`helpers.py` from inside `tests/`, or an absolute path under
    /// `~/test/`; not fixed here: #898), which this cannot know, so it takes
    /// the answer no spelling can be stricter than: a file the review could
    /// have excluded is never served. The cost is a test with no test name
    /// and no test marker under a test-only scope, which is withheld. The
    /// content is read only when a test-only axis needs to know and the
    /// name does not say, and then at most [`TOOL_TEST_SCAN_LIMIT`] bytes: a
    /// larger file is not shown to be a test, so it is kept from the model.
    ///
    /// Fails closed, and says so: the agent can reach a file under a nested
    /// config that startup validation never saw (no reviewed file is under
    /// it). One that does not load, or names an axis that does not exist,
    /// keeps its files from the model and is recorded for
    /// [`Self::tool_config_errors`]. So does a file that cannot be read to
    /// decide (not shown to be a test).
    fn keeps_from_tools(&self, file: &std::path::Path) -> bool {
        let Some(root) = review_config::find_config_root(file) else {
            return false;
        };
        let usable = self.load_cached(&root).and_then(|cfg| {
            if self.available.is_empty() {
                return Ok(());
            }
            validate_repo_scopes(&cfg, &self.available)
        });
        if let Err(e) = usable {
            let path = root.join(".quorum/review.toml").display().to_string();
            let e = if e.contains(&path) {
                e
            } else {
                format!("{path}: {e}")
            };
            self.tool_config_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(e);
            return true;
        }
        let Some(name) = file.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return true;
        };
        let is_test = std::cell::OnceCell::new();
        Self::asks_nothing_of(self.scope_skills(file), || {
            *is_test.get_or_init(|| {
                use quorum::skill_executor::ReviewFile;
                ReviewFile::is_test_source(&name, "")
                    || read_at_most(file, TOOL_TEST_SCAN_LIMIT).is_some_and(|bytes| {
                        ReviewFile::is_test_source(&name, &String::from_utf8_lossy(&bytes))
                    })
            })
        })
    }

    /// The configs [`Self::keeps_from_tools`] could not use, with why.
    fn tool_config_errors(&self) -> Vec<String> {
        self.tool_config_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Whether the whole diff (#800) leaves `file` out: a scope keeps it
    /// from the model ([`Self::asks_nothing`]), or its config cannot be
    /// loaded. Fails closed: a config that does not load is never read as
    /// "no exclusions" (startup validation reports it as exit 3 first).
    fn whole_diff_excludes(&self, file: &std::path::Path, source: &str) -> bool {
        if let Some(root) = review_config::find_config_root(file)
            && self.load_cached(&root).is_err()
        {
            return true;
        }
        self.asks_nothing(file, source)
    }

    /// The suppression rules for `file`: its config's `[[suppress]]` table,
    /// then the run's `.quorum/suppress.toml` rules.
    fn suppress_rules_for(
        &self,
        file: &std::path::Path,
        base: &[suppress::SuppressionRule],
    ) -> Vec<suppress::SuppressionRule> {
        let mut rules = self
            .config_for(file)
            .and_then(|(root, c)| {
                Some(c.suppress_for(&review_config::relative_to_root(file, &root)?))
            })
            .unwrap_or_default();
        rules.extend_from_slice(base);
        rules
    }

    /// Whether `--deep` leaves `file` to the AST-only path (#890): a scope
    /// keeps it from the model ([`Self::asks_nothing`], as for the axes).
    /// Recorded as an exclusion here, so both deep paths report it.
    fn excludes_from_deep(&self, file: &std::path::Path, source: &str) -> bool {
        let excluded = self.asks_nothing(file, source);
        if excluded {
            self.note_excluded(&file.to_string_lossy());
        }
        excluded
    }

    fn note_excluded(&self, file: &str) {
        self.excluded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(file.to_owned());
    }

    fn excluded(&self) -> Vec<String> {
        let mut v = self
            .excluded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        v.sort();
        v.dedup();
        v
    }
}

/// Most bytes of a file [`RepoScopes::keeps_from_tools`] reads to learn
/// whether it is a test (#891). The agent chooses the path, so the read is
/// bounded like the tools' own.
const TOOL_TEST_SCAN_LIMIT: u64 = 2 * 1024 * 1024;

/// The whole of `file` when it is at most `limit` bytes; `None` when it is
/// larger or cannot be read. Never holds more than `limit + 1` bytes.
fn read_at_most(file: &std::path::Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// Axis names from a scope, resolved the way `--axes` resolves them: set
/// names expanded, case-insensitive, deduplicated in first-seen order.
fn resolve_scope_axes(
    names: &[String],
    available: &[crate::skill_manifest::LoadedSkill],
) -> Result<Vec<crate::skill_manifest::LoadedSkill>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for name in expand_axis_selections(names) {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        let skill = available
            .iter()
            .find(|s| s.manifest.name.eq_ignore_ascii_case(&name))
            .ok_or_else(|| format!("unknown skill axis '{name}'"))?;
        out.push(skill.clone());
    }
    Ok(out)
}

/// The run's `.quorum/suppress.toml` rules, from the project root of the
/// first file (not fixed here: #662). Shared by the local and `--daemon`
/// paths so both settle a file's findings against the same rules (#793).
/// A file that cannot be read or parsed is an error naming it (#803); the
/// caller exits 3 before any model call.
fn load_run_suppressions(
    files: &[std::path::PathBuf],
) -> Result<Vec<suppress::SuppressionRule>, String> {
    let project_root = if let Some(first_file) = files.first() {
        pipeline::find_project_root(first_file)
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    let suppress_path = project_root.join(".quorum/suppress.toml");
    let rules = suppress::load_project_suppressions(&suppress_path)?;
    if !rules.is_empty() {
        tracing::debug!(
            rules = rules.len(),
            path = %suppress_path.display(),
            "loaded project suppression rules"
        );
    }
    Ok(rules)
}

/// Every scope's axes must resolve, checked once before any file is
/// reviewed: a typo should fail the run, not quietly review with fewer axes.
fn validate_repo_scopes(
    cfg: &review_config::ReviewConfig,
    available: &[crate::skill_manifest::LoadedSkill],
) -> Result<(), String> {
    for scope in &cfg.scopes {
        resolve_scope_axes(&scope.axes.names(), available)
            .map_err(|e| format!("{e} in .quorum/review.toml scope {:?}", scope.paths))?;
    }
    Ok(())
}

/// The resolved set of skill axes for a review invocation.
#[derive(Debug)]
struct ResolvedAxes {
    skills: Vec<crate::skill_manifest::LoadedSkill>,
    source: crate::skill_audit::AxisSelectionSource,
}

/// The default code-mode macro axes, applied when no `--axes` flag is given
/// and the mode is `Code` with no legacy flags active. Also what
/// `--axes default` names.
///
/// Three axes, not six. On 2026-09-14 a six-axis review of a five-file diff
/// cost 712k tokens and produced 66 findings; the four opt-in axes produced
/// 40 of them and none of the bugs, and the default became two. That data
/// described axes reviewing cold, whole files. Re-measured on 2026-09-27
/// with context and diff-first input (#631), each opt-in axis alone on four
/// inputs with known defects: `testing-antipatterns` was the only one with incremental
/// known-defect recall (the vacuous complexity test on #612's first commit,
/// which the two defaults gave 0 on), for ~1-4k uncached input plus ~1k
/// output tokens per file set behind the shared cached prompt, and 8-13 s
/// on each file's critical path since axes run sequentially per file.
/// `architecture`, `simplicity` and `performance` found no exact known bug
/// the defaults missed; `simplicity` hallucinated four API suggestions.
/// They remain available through `--axes`, or all six as `--axes audit`.
/// `testing-antipatterns` is `test_files_only`, so a file with no test code
/// gets no cell for it: no call, no audit row, no `zero_streak`.
const CODE_MODE_MACRO_AXES: &[&str] = &["correctness", "security", "testing-antipatterns"];

/// Every bundled axis, what `--axes audit` names.
const AUDIT_AXES: &[&str] = &[
    "correctness",
    "security",
    "testing-antipatterns",
    "architecture",
    "simplicity",
    "performance",
];

/// Expand the named selections in an `--axes` list (#631): `default` and
/// `audit` stand for the sets above, in place, so `default,performance` is
/// four axes. Unknown names pass through for the validation below to report.
fn expand_axis_selections(axes: &[String]) -> Vec<String> {
    axes.iter()
        .flat_map(|a| match a.trim().to_ascii_lowercase().as_str() {
            "default" => CODE_MODE_MACRO_AXES.iter().map(|s| s.to_string()).collect(),
            "audit" => AUDIT_AXES.iter().map(|s| s.to_string()).collect(),
            _ => vec![a.clone()],
        })
        .collect()
}

/// Everything the pipeline knows about a file, rendered for the skill axes:
/// hydration (called signatures, types, callers scoped to the changed
/// lines when a diff is given), framework docs, injected context and
/// historical verdicts. Before this the axes saw none of it; the machinery
/// was wired only into the single-prompt path they replace.
///
/// Each axis that gets a cell for the file asks Context7 its own question
/// (#843); a `test_files_only` axis on a file with no tests asks nothing.
async fn axes_context_for_file(
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    pipeline_cfg: &PipelineConfig,
    skills: &[quorum::skill_manifest::LoadedSkill],
) -> Option<pipeline::FileContext> {
    let is_test =
        quorum::skill_executor::ReviewFile::is_test_source(&file_path.to_string_lossy(), source);
    let questions: Vec<context_enrichment::DocQuestion> = skills
        .iter()
        .filter(|s| is_test || !s.manifest.test_files_only)
        .map(|s| context_enrichment::DocQuestion {
            key: s.manifest.name.clone(),
            template: s.manifest.context7_question().to_owned(),
        })
        .collect();
    let tree = lang.and_then(|l| parse_cache.get_or_parse(source, l).ok());
    let ast = match (&tree, lang) {
        (Some(t), Some(l)) => Some(pipeline::AstContext {
            tree: t,
            language: l,
        }),
        _ => None,
    };
    match pipeline::build_file_context(
        file_path,
        source,
        ast.as_ref(),
        pipeline_cfg,
        pipeline::DocsFor::Axes(&questions),
    )
    .await
    {
        Ok(fc) => Some(fc),
        Err(e) => {
            // The legacy path fails the review here (Context7 unreachable
            // with frameworks detected, feedback index I/O). The axes review
            // the bare file instead, and say so where the user can see it:
            // a silent fallback would make "the axes see the file context"
            // a claim nothing checks.
            eprintln!(
                "Note: context for the axes unavailable for {}: {e}. Reviewing without it.",
                file_path.display()
            );
            None
        }
    }
}

/// A `--diff-file` read and parsed: the text (sent as is to the daemon,
/// #786), the one strict parse, and the ranges read off it (#769). `ranges`
/// is `None` for a diff that names no changed file.
struct LoadedDiff {
    text: String,
    parsed: diff::ParsedDiff,
    ranges: Option<hydration::DiffRanges>,
}

/// Read and parse `--diff-file`, for the local and the daemon review alike.
/// The parsed diff is kept for the review input, which shows the model the
/// hunks themselves; the ranges alone lose every deleted line. One parse
/// feeds both (#769), so they cannot disagree about a file.
///
/// `Ok(None)` without the flag. `Err` after printing the reason: a
/// diff-scoped review was asked for, so reviewing whole files instead would
/// answer a different question (fail fast).
fn load_diff_file(opts: &cli::ReviewOpts) -> Result<Option<LoadedDiff>, ()> {
    let Some(diff_path) = opts.diff_file.as_deref() else {
        return Ok(None);
    };
    // Untrusted file content (the path) reaches the terminal: neutralised
    // like every other log sink.
    let shown_path = || redact::for_log(&diff_path.display().to_string(), 1024);
    let text = std::fs::read_to_string(diff_path).map_err(|e| {
        eprintln!("Error: cannot read diff file {}: {}", shown_path(), e);
    })?;
    let (parsed, ranges) = pipeline::parse_diff(&text).map_err(|e| {
        eprintln!(
            "Error: {}: {}. Regenerate it with `git diff`.",
            shown_path(),
            redact::for_log(&e.to_string(), 2048)
        );
    })?;
    let Some(ranges) = ranges else {
        return Ok(Some(LoadedDiff {
            text,
            parsed,
            ranges: None,
        }));
    };
    eprintln!(
        "Diff-aware: scoping hydration to {} changed file(s)",
        ranges.len()
    );
    // Every finding in a file the diff never mentions counts as outside it,
    // so a path mismatch would hide a whole file.
    let absent: Vec<String> = opts
        .files
        .iter()
        .filter(|f| pipeline::diff_lines_for_file(f, &ranges).is_none())
        .map(|f| f.display().to_string())
        .collect();
    if !absent.is_empty() {
        eprintln!(
            "Note: {} reviewed file(s) not in the diff, every finding in them counts as outside it: {}",
            absent.len(),
            absent.join(", ")
        );
    }
    Ok(Some(LoadedDiff {
        text,
        parsed,
        ranges: Some(ranges),
    }))
}

/// The run's whole-diff section (#800), the one place it is built: with
/// its paths resolved against the first reviewed file's repository root
/// (the diff's paths are relative to it), the files `exclude` keeps from
/// the model left out, announced on stderr: what it adds to every call,
/// and every file it leaves out, cuts or names as deleted, with the reason.
/// Files under different roots are announced too: only the first one's
/// changed files can be read.
///
/// `Ok(None)` without files or when the diff names fewer than two files.
/// `Err` (the run is exit 3) when the root cannot be resolved.
fn whole_diff_for_run(
    diff: &quorum::diff::ParsedDiff,
    files: &[std::path::PathBuf],
    exclude: &dyn Fn(&std::path::Path, &str) -> bool,
) -> anyhow::Result<Option<std::sync::Arc<str>>> {
    let Some(first) = files.first() else {
        return Ok(None);
    };
    let root = announced_diff_root(first, files);
    let Some(whole) = pipeline::whole_diff(diff, &root, files, exclude)? else {
        return Ok(None);
    };
    if whole.section.is_some() {
        eprintln!(
            "Whole diff: every model call also gets {} changed file(s) shown and {} listed as not shown, {} bytes (--no-whole-diff turns it off)",
            whole.shown,
            whole.not_shown.len(),
            whole.bytes
        );
    } else {
        eprintln!("Note: no whole diff is sent: none of the changed files could be shown");
    }
    announce_not_shown(&whole.not_shown);
    Ok(whole.section)
}

/// The root the change's files are read under: the first reviewed file's.
/// Said on stderr when the reviewed files have more than one.
fn announced_diff_root(
    first: &std::path::Path,
    files: &[std::path::PathBuf],
) -> std::path::PathBuf {
    let root = pipeline::diff_root(first);
    if files.iter().any(|f| pipeline::diff_root(f) != root) {
        eprintln!(
            "Note: the reviewed files are in more than one repository; the whole diff reads the changed files under {} only",
            redact::for_log(&root.display().to_string(), 1024)
        );
    }
    root
}

/// The stderr note naming the changed files a run cannot show in full.
fn announce_not_shown(not_shown: &[(String, String)]) {
    if !not_shown.is_empty() {
        let list: Vec<String> = not_shown
            .iter()
            .map(|(p, why)| format!("{} ({why})", redact::for_log(p, 512)))
            .collect();
        eprintln!(
            "Note: the whole diff does not show {} file(s) in full: {}",
            list.len(),
            list.join(", ")
        );
    }
}

/// The run's related diff (#928), in place of [`whole_diff_for_run`]: the
/// same files under the same `exclude`, read and compared once. Announced
/// on stderr with the range over the reviewed files, the related hunks that
/// did not fit, and the files no section shows.
fn related_diff_for_run(
    diff: &quorum::diff::ParsedDiff,
    files: &[std::path::PathBuf],
    exclude: &dyn Fn(&std::path::Path, &str) -> bool,
) -> anyhow::Result<Option<pipeline::RelatedDiff>> {
    let Some(first) = files.first() else {
        return Ok(None);
    };
    let root = announced_diff_root(first, files);
    let Some(related) = pipeline::RelatedDiff::build(diff, &root, files, exclude)? else {
        return Ok(None);
    };
    let sections: Vec<_> = files.iter().map(|f| (f, related.section_for(f))).collect();
    let range = |of: &dyn Fn(&pipeline::RelatedSection) -> usize| {
        let all = || sections.iter().map(|(_, s)| of(s));
        let (low, high) = (all().min().unwrap_or(0), all().max().unwrap_or(0));
        if low == high {
            low.to_string()
        } else {
            format!("{low} to {high}")
        }
    };
    eprintln!(
        "Related diff: each file's model calls get the hunks of {} of the {} changed file(s) and the rest by name, {} bytes (--no-whole-diff turns it off)",
        range(&|s| s.shown),
        related.changed(),
        range(&|s| s.section.len())
    );
    for (file, section) in &sections {
        if !section.over_cap.is_empty() {
            let over: Vec<String> = section
                .over_cap
                .iter()
                .map(|p| redact::for_log(p, 512))
                .collect();
            eprintln!(
                "Note: the related diff for {} names {} related file(s) without their hunks, over the size cap: {}",
                redact::for_log(&file.display().to_string(), 512),
                over.len(),
                over.join(", ")
            );
        }
    }
    announce_not_shown(&related.not_shown());
    Ok(Some(related))
}

/// The PR's title and description for the run's section (#815): read from
/// `--pr-description-file`, or, without it, fetched for `--github-pr` when
/// a model will be called (an AST-only run has no prompt to put it in).
/// Both are configured input, so an unreadable or empty file, or a fetch
/// that fails, is `Err` (the run is exit 3) naming the file or the PR and
/// the reason. Announced on stderr with its size and any cut. `Ok(None)`
/// when the run knows no PR: no section and no note.
async fn pr_description_for_run(
    opts: &cli::ReviewOpts,
    has_model: bool,
) -> Result<Option<pipeline::PrDescription>, String> {
    let (description, from) = if let Some(path) = &opts.pr_description_file {
        let shown = redact::for_log(&path.display().to_string(), 1024);
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("--pr-description-file {shown}: cannot read it: {e}"))?;
        let d = pipeline::PrDescription::parse(&text).ok_or_else(|| {
            format!(
                "--pr-description-file {shown} is empty: give the PR title on its first line and the description after it, or drop the flag"
            )
        })?;
        (d, shown)
    } else if let Some(pr) = opts.github_pr.filter(|_| has_model) {
        let fail = |e: String| {
            format!(
                "--github-pr {pr}: cannot fetch the PR title and description for the review: {} (pass --pr-description-file to supply them)",
                redact::for_log(&e, 300)
            )
        };
        let ctx = github_report::resolve_github_context(
            opts.github_token.as_deref(),
            opts.github_repo.as_deref(),
        )
        .map_err(|e| fail(e.to_string()))?;
        let api_base = github_api_base_from_env().map_err(fail)?;
        let client = github_api_client().map_err(fail)?;
        let (title, body) = github_report::fetch_pr_title_body(
            &client,
            &ctx.owner,
            &ctx.repo,
            pr,
            &ctx.token,
            api_base.as_deref(),
        )
        .await
        .map_err(|e| fail(e.to_string()))?;
        (pipeline::PrDescription { title, body }, format!("PR #{pr}"))
    } else {
        return Ok(None);
    };
    if !has_model {
        eprintln!(
            "Note: the PR description from {from} is not sent: no model is configured, so this review is AST-only"
        );
        return Ok(Some(description));
    }
    let chars =
        quorum::skill_prompt_defense::pr_description_text(&description.title, &description.body)
            .chars()
            .count();
    let cap = quorum::skill_prompt_defense::PR_DESCRIPTION_CAP;
    eprintln!(
        "PR description: every model call also gets the PR title and description from {from}, {chars} characters{} (untrusted: stated as the author's unverified intent)",
        if chars > cap {
            format!(", cut to the first {cap}")
        } else {
            String::new()
        }
    );
    Ok(Some(description))
}

/// `pipeline::check_diff_matches` on every file under review (#787): false
/// (after naming the file) before any model call. An unreadable file is
/// left to the review loop to report.
fn diff_matches_every_file(files: &[std::path::PathBuf], cfg: &PipelineConfig) -> bool {
    if cfg.diff_ranges.is_none() {
        return true;
    }
    for file_path in files {
        let Ok(source) = std::fs::read_to_string(file_path) else {
            continue;
        };
        if let Err(e) = pipeline::check_diff_matches(file_path, &source, cfg) {
            eprintln!("Error: {e}");
            return false;
        }
    }
    true
}

/// What happens to a file's findings once every producer for that file has
/// run (#639): hide the ones stamped outside the diff (a model finding
/// inside a changed function is rescued), then apply the project's
/// suppression rules to the hidden set and to the shown set, counting both.
/// Returns the suppressed shown findings for `--show-suppressed`.
///
/// Four paths reach this point -- sequential and parallel, deep and not.
/// Before, two of them did the hiding, one of them did not count its own
/// suppressions, and the deep paths did neither.
/// What the review record keeps about one finding, for attributing a
/// verdict on it to what produced it.
fn finding_meta_for(f: &finding::Finding, file_path: &str) -> review_log::FindingMeta {
    review_log::FindingMeta {
        id: f.id.clone(),
        title: f.title.clone(),
        file_path: file_path.to_owned(),
        // #523: carried so `quorum feedback` can resolve it later.
        rule_id: f.rule_id.clone(),
        in_diff: f.in_diff,
        skill_name: f.originating_skill.clone(),
        skill_version: f.skill_version.clone(),
        manifest_sha256: f.manifest_sha256.clone(),
        // Only a model states a category and a model; a rule finding's
        // category is a folded placeholder (#499).
        category: matches!(f.source, finding::Source::Llm(_)).then(|| f.category.to_string()),
        model: match &f.source {
            finding::Source::Llm(m) => Some(m.clone()),
            _ => None,
        },
    }
}

fn settle_file_findings(
    result: &mut pipeline::FileReviewResult,
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    hide_outside: Option<&hydration::DiffRanges>,
    suppress_rules: &[suppress::SuppressionRule],
) -> Vec<(finding::Finding, suppress::SuppressionRule)> {
    let file_display = result.file_path.clone();
    // `Some` when findings outside this diff are to be hidden (`--diff-file`
    // without `--show-out-of-diff`).
    if let Some(diff_ranges) = hide_outside {
        let rescue =
            changed_function_ranges(file_path, source, lang, parse_cache, Some(diff_ranges));
        // Hidden findings are recorded, so a project's suppression rules
        // apply to them exactly as to the shown ones; otherwise a rule the
        // project never wants to see would be written to the review record
        // and become linkable.
        let hidden = pipeline::hide_out_of_diff(&mut result.findings, &rescue);
        let hidden_sup = suppress::apply_suppressions(hidden, suppress_rules, &file_display);
        // A suppressed hidden finding still counts as suppressed in the summary.
        result.suppressed += hidden_sup.suppressed.len();
        result.hidden_out_of_diff.extend(hidden_sup.kept);
    }
    let sup = suppress::apply_suppressions(
        std::mem::take(&mut result.findings),
        suppress_rules,
        &file_display,
    );
    if !sup.suppressed.is_empty() {
        tracing::debug!(count = sup.suppressed.len(), file = %file_display, "project suppressions applied");
    }
    // #829: fold each axis finding into the rule finding it duplicates, once
    // every finding has been hidden or suppressed on its own terms: a
    // suppression naming only one of the two must not reach the other.
    // The skill executor sets `originating_skill` on all of its findings, and
    // the stages (#938) a verdict on all of theirs, so this folds those and
    // nothing else (the `--deep` loop's have verdicts, and no rule findings).
    let (axis, mut kept): (Vec<_>, Vec<_>) = sup
        .kept
        .into_iter()
        .partition(|f| f.originating_skill.is_some() || f.verify_verdict.is_some());
    quorum::skill_integrator::fold_axes_into_rule_findings(&mut kept, axis);
    result.findings = kept;
    result.suppressed += sup.suppressed.len();
    sup.suppressed
}

/// The model `--deep` runs its agent loop with: the first resolved model.
/// Both deep paths (sequential and `--parallel`) and the up-front check in
/// [`deep_model_refusal`] read it here, so they cannot disagree.
fn deep_model(models: &[String]) -> &str {
    models.first().map_or("gpt-5.4", String::as_str)
}

/// Why `--deep` cannot run with these models, if it cannot (#776). The agent
/// loop calls tools over `/chat/completions` only; a Responses-only model is
/// not served there, so every turn of every file would fail. Checked with the
/// predicate the single-turn path routes by, before any model call. The
/// stages of a standard review (`deep` false, #938) call it there too.
fn deep_model_refusal(models: &[String], deep: bool) -> Option<String> {
    let model = deep_model(models);
    llm_client::is_responses_only_model(model).then(|| {
        if !deep {
            return format!(
                "QUORUM_STAGED=1 cannot use model '{model}': it is served only by the Responses API, and the stages use chat completions. Use a chat-completions model (--model), or unset QUORUM_STAGED."
            );
        }
        format!(
            "--deep cannot use model '{model}': it is served only by the Responses API, and --deep's tool-calling loop uses chat completions. Use a chat-completions model for --deep (--model), or drop --deep."
        )
    })
}

/// The directory beside the binary that `skill_manifest::load_skills` reads
/// skills from (#780): the parent of `current_exe()`. An error is passed on,
/// never replaced by the working directory (#781).
fn beside_binary_dir(
    exe: std::io::Result<std::path::PathBuf>,
) -> std::io::Result<std::path::PathBuf> {
    let exe = exe?;
    exe.parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| std::io::Error::other(format!("{} has no parent directory", exe.display())))
}

/// What `--deep` sends for a file: its diff view and the view's metadata
/// under `--diff-file` (#767), else the plain source.
fn deep_input<'a>(
    view: Option<&'a quorum::focus::FocusedView>,
    source: &'a str,
) -> (&'a str, Option<agent::AgentView<'a>>) {
    match view {
        Some(v) => (
            v.code_part(),
            Some(agent::AgentView {
                meta: v.into(),
                change: v.change_part(),
            }),
        ),
        None => (source, None),
    }
}

/// How a run's `--deep` and staged reviews work: read once per run, before
/// any file.
#[derive(Clone, Copy)]
struct DeepSettings {
    /// [`agent::deep_candidates`]
    candidates: bool,
    /// [`agent::deep_find_definition`]
    find_definition: bool,
    /// [`agent::stages::staged`], where the run can use it
    staged: bool,
    /// [`agent::deep_tool_calls`]; 0 without `--deep`, which is all that sets
    /// a staged standard review apart from a staged `--deep` (#938)
    tool_calls: usize,
}

/// One file's `--deep` or staged review, on the sequential and the parallel
/// path: what the agent is given, then the loop or the stages (#936), which
/// look through `lenses` (#938). Returns the hydration context it was given
/// too, which its findings are grounded in.
/// An error is a file whose diff view cannot be built; nothing was sent.
#[allow(clippy::too_many_arguments)]
fn deep_review(
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    pipeline_cfg: &PipelineConfig,
    repo_scopes: &RepoScopes,
    exclusions: &std::sync::Arc<tools::ModelExclusions>,
    settings: DeepSettings,
    lenses: Vec<crate::skill_manifest::LoadedSkill>,
    client: &dyn agent::AgentReviewer,
) -> anyhow::Result<(
    agent::AgentOutcome,
    Option<quorum::hydration::HydrationContext>,
)> {
    let tools = deep_tools(file_path, exclusions, settings.find_definition);
    let hydration = deep_hydration(file_path, source, lang, parse_cache, pipeline_cfg);
    let config = agent::AgentConfig {
        whole_diff: pipeline_cfg.section_for(file_path),
        candidates: settings.candidates,
        max_tool_calls: settings.tool_calls,
        project_notes: repo_scopes.with_notes(file_path, None),
        hydration: hydration.as_ref().map(review::render_hydration_section),
        lenses,
        ..agent::AgentConfig::default()
    };
    // #767: the agent gets the same diff view the axes do.
    let view = review_view_for(file_path, source, lang, parse_cache, pipeline_cfg)?;
    let (code, view) = deep_input(view.as_ref(), source);
    let review = if settings.staged {
        agent::stages::staged_review
    } else {
        agent::agent_loop
    };
    let outcome = review(
        code,
        &file_path.to_string_lossy(),
        view.as_ref(),
        client,
        deep_model(&pipeline_cfg.models),
        &tools,
        &config,
    );
    Ok((outcome, hydration))
}

/// The model's part of a staged standard review (#938), added to `result`,
/// which holds the rules' part: [`deep_review`], its findings finished as
/// `--deep`'s are. A failure is said on stderr once, with the provider's
/// reason, and left in `failed_model_calls`, so the file is a failed one
/// (exit 3) whose rule findings are still shown. The tokens count either way.
#[allow(clippy::too_many_arguments)]
fn add_staged_review(
    result: &mut pipeline::FileReviewResult,
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    pipeline_cfg: &PipelineConfig,
    repo_scopes: &RepoScopes,
    exclusions: &std::sync::Arc<tools::ModelExclusions>,
    settings: DeepSettings,
    lenses: Vec<crate::skill_manifest::LoadedSkill>,
    client: &dyn agent::AgentReviewer,
) {
    let reviewed = deep_review(
        file_path,
        source,
        lang,
        parse_cache,
        pipeline_cfg,
        repo_scopes,
        exclusions,
        settings,
        lenses,
        client,
    )
    .and_then(|(outcome, hydration)| {
        result.usage.accumulate(&outcome.usage);
        Ok((outcome.findings?, hydration))
    });
    match reviewed {
        Ok((findings, hydration)) => {
            let (findings, suppressed) = pipeline::finish_integrated_findings(
                findings,
                source,
                hydration.as_ref(),
                pipeline_cfg,
                &result.file_path,
            );
            result.findings.extend(findings);
            result.suppressed += suppressed;
        }
        Err(e) => {
            let (kind, detail) = quorum::skill_executor::describe_call_failure(&e);
            let file = redact::for_log(&result.file_path, 1024);
            eprintln!("Error: staged review of {file} failed ({kind}): {detail}");
            result
                .failed_model_calls
                .push(format!("{file}: staged review failed ({kind})"));
        }
    }
}

/// #810: a `--deep` review that failed is a failed file. It used to fall
/// back to a standard review with a warning, so the run read as complete
/// although the review asked for never ran. Prints the failure's kind and
/// the provider's message (redacted and capped) once, and returns the
/// reason the file is recorded with in `_meta.incomplete.files_failed`.
fn deep_review_failed(
    file_path: &std::path::Path,
    e: &anyhow::Error,
    model_calls_failed: &std::sync::atomic::AtomicUsize,
    spent: &llm_client::TokenUsage,
    failed_deep_usage: &std::sync::Mutex<llm_client::TokenUsage>,
) -> anyhow::Error {
    model_calls_failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // #870: the turns answered before the failure were billed; the run's
    // token totals include them although no file result carries them.
    failed_deep_usage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .accumulate(spent);
    let (kind, detail) = quorum::skill_executor::describe_call_failure(e);
    eprintln!(
        "Error: --deep review of {} failed ({kind}): {detail}",
        redact::for_log(&file_path.display().to_string(), 1024)
    );
    anyhow::anyhow!("--deep review failed ({kind}); no standard review was run in its place")
}

/// The single-prompt model calls of `result` that failed (#809), recorded
/// as failed files: the run exits 3 and `_meta.incomplete` names them. The
/// completed part of the file's review is still shown.
fn record_failed_model_calls(
    result: &pipeline::FileReviewResult,
    had_errors: &mut bool,
    failed_files: &mut Vec<String>,
    model_calls_failed: &std::sync::atomic::AtomicUsize,
) {
    if !result.failed_model_calls.is_empty() {
        *had_errors = true;
        model_calls_failed.fetch_add(
            result.failed_model_calls.len(),
            std::sync::atomic::Ordering::Relaxed,
        );
        failed_files.extend(result.failed_model_calls.iter().cloned());
    }
}

/// Already finished findings as a file result, for `settle_file_findings`:
/// a deep review's (grounded, `in_diff`-stamped and calibrated by
/// `pipeline::finish_integrated_findings`, #838; `usage` is what the
/// agent's turns spent, #870) and a daemon review's (#786, stamped by the
/// daemon; no model call here, so no usage). `suppressed` is what
/// calibration removed.
fn file_result_from_findings(
    findings: Vec<finding::Finding>,
    file_display: &str,
    suppressed: usize,
    usage: llm_client::TokenUsage,
) -> pipeline::FileReviewResult {
    pipeline::FileReviewResult {
        file_path: file_display.to_owned(),
        findings,
        usage,
        suppressed,
        hidden_out_of_diff: Vec::new(),
        context_telemetry: None,
        enrichment_metrics: Default::default(),
        judge_metrics: Default::default(),
        failed_model_calls: Vec::new(),
    }
}

/// The enclosing functions of the changed lines (no context padding): the
/// ranges inside which an outside-hunk finding is still about the change.
/// Same inputs as `build_review_file`, so the parse is a cache lookup.
fn changed_function_ranges(
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    diff_ranges: Option<&hydration::DiffRanges>,
) -> Vec<(u32, u32)> {
    let Some(diff_ranges) = diff_ranges else {
        return Vec::new();
    };
    let Some(changed) = pipeline::diff_lines_for_file(file_path, diff_ranges) else {
        return Vec::new();
    };
    if changed.is_empty() {
        return Vec::new();
    }
    let spans = lang
        .and_then(|l| {
            parse_cache
                .get_or_parse(source, l)
                .ok()
                .map(|t| hydration::function_spans(&t, l))
        })
        .unwrap_or_default();
    // Context 0, unlike the focused view's DEFAULT_CONTEXT_LINES: a finding in
    // the padding the model was shown is still outside the changed function.
    quorum::focus::kept_ranges(&changed, &spans, 0, source.lines().count() as u32)
}

/// Diff-first input for the skill matrix. With a diff, the axes receive the
/// focused view (the enclosing functions of every changed range, with
/// absolute line numbers, then this file's hunks) instead of the whole
/// file. When the view would keep most of the file, or the change is a new
/// file or deletion-only, the whole file goes numbered with its hunks (or a
/// new-file note) after it (#762). Without a diff, or when the diff never
/// mentions this file, the raw file goes as before.
fn build_review_file(
    file_str: &str,
    file_sha: String,
    source: &str,
    view: Option<quorum::focus::FocusedView>,
    context: Option<String>,
    axis_docs: std::collections::BTreeMap<String, String>,
) -> quorum::skill_executor::ReviewFile {
    use quorum::skill_executor::{FocusMeta, ReviewFile};
    let Some(view) = view else {
        let mut f = ReviewFile::whole(file_str.to_owned(), file_sha, source.to_owned());
        f.context = context;
        f.axis_docs = axis_docs;
        return f;
    };
    tracing::info!(
        file = %file_str,
        kind = view.kind.as_str(),
        kept = view.kept_lines,
        total = view.total_lines,
        "diff-first: sending diff view to the axes"
    );
    let meta = FocusMeta {
        line_range: (view.first_line, view.last_line),
        view: (&view).into(),
    };
    let mut f = ReviewFile::focused(
        file_str.to_owned(),
        file_sha,
        view.text,
        meta,
        context,
        source,
    );
    f.axis_docs = axis_docs;
    f
}

/// A reviewed file's view under `--diff-file`, for a prompt that reviews
/// the change (the axes, `--deep`): `pipeline::change_view` with the tree
/// from the parse cache, which the pipeline filled moments ago.
fn review_view_for(
    file_path: &std::path::Path,
    source: &str,
    lang: Option<parser::Language>,
    parse_cache: &cache::ParseCache,
    pipeline_cfg: &PipelineConfig,
) -> anyhow::Result<Option<quorum::focus::FocusedView>> {
    // No diff, no view: return before looking the tree up. `change_view`
    // checks this too; doing it here first keeps a plain review from
    // parsing (or hitting the cache) for nothing.
    if pipeline_cfg.diff_ranges.is_none() {
        return Ok(None);
    }
    let tree = lang.and_then(|l| parse_cache.get_or_parse(source, l).ok());
    let ast = match (&tree, lang) {
        (Some(t), Some(l)) => Some(pipeline::AstContext {
            tree: t,
            language: l,
        }),
        _ => None,
    };
    pipeline::change_view(
        file_path,
        source,
        ast.as_ref(),
        pipeline_cfg,
        // The axes and `--deep` send the whole file uncapped, as the axes
        // always have (`--deep` bounds its input by bytes itself).
        pipeline::ViewScope::Change { whole_cap: None },
    )
}

/// The `OpenAiClient` bounded by the run's `--parallel` semaphore (#849),
/// for the paths that call the model synchronously: the axes (bridged to
/// the lib-side `skill_executor::LlmReviewer` trait) and `--deep`
/// (`agent::AgentReviewer`). Each model call, a fallback model's or one
/// agent turn, holds a permit while it is in flight; nothing is held
/// between calls. The #847 warm-up gate sits outside it: the first cell
/// takes a permit like any other, and the cells waiting on the gate hold
/// none.
struct BoundedClient {
    client: std::sync::Arc<llm_client::OpenAiClient>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}

impl BoundedClient {
    /// A client bounded by `cfg`'s semaphore, the one the run's Context7
    /// searches and single-prompt calls share.
    fn new(client: std::sync::Arc<llm_client::OpenAiClient>, cfg: &PipelineConfig) -> Self {
        Self {
            client,
            permits: cfg.semaphore.clone(),
        }
    }

    /// One call's permit. A closed semaphore degrades to none, as
    /// `pipeline::acquire_llm_permit` does.
    fn permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        llm_client::block_on_async(self.permits.clone().acquire_owned()).ok()
    }
}

impl agent::AgentReviewer for BoundedClient {
    fn chat_turn(
        &self,
        messages: &[serde_json::Value],
        tools: &serde_json::Value,
        model: &str,
    ) -> anyhow::Result<llm_client::ChatTurn> {
        let _permit = self.permit();
        agent::AgentReviewer::chat_turn(&*self.client, messages, tools, model)
    }
}

impl quorum::skill_executor::LlmReviewer for BoundedClient {
    fn review(
        &self,
        prompt: &str,
        model: &str,
        system_prompt: &str,
    ) -> anyhow::Result<quorum::skill_executor::LlmResponse> {
        let _permit = self.permit();
        let resp = pipeline::LlmReviewer::review(&*self.client, prompt, model, system_prompt)?;
        let usage = resp.usage.map(|u| quorum::skill_executor::TokenUsage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            cached_tokens: u.cached_tokens,
        });
        Ok(quorum::skill_executor::LlmResponse {
            content: resp.content,
            usage,
        })
    }
}

/// Report skill cells that failed, and return how many.
///
/// Cells expand to skills x models x files, so identity comes from the cell
/// itself -- never from position in the skills list. A parse failure that is
/// only written to the audit log looks identical to a clean file: that is how
/// the axis reviewer emitted zero findings for 440 invocations without anyone
/// noticing. Callers must fold the count into the exit status.
fn report_failed_skill_cells(
    cell_results: &[quorum::skill_executor::CellResult],
    file: &str,
) -> Vec<String> {
    let failed: Vec<(String, &quorum::skill_executor::CellResult)> = cell_results
        .iter()
        .filter_map(|c| {
            let what = match (&c.parse_error_class, &c.failure_reason) {
                (Some(class), _) => class.to_string(),
                // A budget cap and a transport failure call for opposite
                // actions (raise the cap vs. re-run), so the reason is part
                // of the label.
                (None, Some(reason)) => reason.as_str().to_owned(),
                (None, None) => return None,
            };
            Some((format!("{}/{} ({what})", c.skill_name, c.actual_model), c))
        })
        .collect();
    if !failed.is_empty() {
        // #761: a failed axis makes the run exit 3, so this is an error line.
        eprintln!(
            "Error: {} of {} skill axes failed on {}: {}",
            failed.len(),
            cell_results.len(),
            file,
            failed
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        );
        // The label says which kind; the provider's message says what to do
        // (raise the budget, fix the key, re-run); for an answer that did not
        // parse, the detail is an excerpt of the answer (#865). This is the
        // only place a failed call's message is printed. Already redacted and capped by
        // `redact::for_log` in the executor; kept out of the returned
        // labels, which reach `_meta.incomplete` and the PR body.
        for (label, cell) in &failed {
            if let Some(detail) = &cell.failure_detail {
                eprintln!("  {label}: {detail}");
            }
        }
    }
    failed
        .into_iter()
        .map(|(label, _)| format!("{file}: {label}"))
        .collect()
}

/// Announce a file's failed judge calls on stderr and return one label per
/// call for `_meta.incomplete.judge_failed` (#801). Mirrors
/// [`report_failed_skill_cells`]: the label (`file: judge/model (kind)`)
/// reaches the JSON and the PR body; the provider's message, already
/// redacted and capped by `skill_executor::describe_call_failure`, is printed
/// here only, once per distinct message.
fn report_failed_judge_calls(metrics: &pipeline::JudgeMetrics, file: &str) -> Vec<String> {
    if metrics.failed_calls.is_empty() {
        return Vec::new();
    }
    let model = metrics.model.as_deref().unwrap_or("unknown");
    let labels: Vec<String> = metrics
        .failed_calls
        .iter()
        .map(|f| format!("judge/{model} ({})", f.what))
        .collect();
    eprintln!(
        "Error: {} of {} judge call(s) failed on {}: {}",
        metrics.failed_calls.len(),
        metrics.calls,
        file,
        labels.join(", "),
    );
    let mut printed: Vec<&str> = Vec::new();
    for (label, failure) in labels.iter().zip(&metrics.failed_calls) {
        if !printed.contains(&failure.detail.as_str()) {
            printed.push(&failure.detail);
            eprintln!("  {label}: {}", failure.detail);
        }
    }
    labels
        .into_iter()
        .map(|label| format!("{file}: {label}"))
        .collect()
}

/// Resolve the review axis set from CLI flags and available skills.
///
/// Returns:
/// - `Ok(Some(ResolvedAxes))` — a concrete skill set to execute.
/// - `Ok(None)`               — fall back to the legacy single-prompt pipeline.
/// - `Err(String)`            — user-facing error message (reserved mode, conflict, unknown axis).
fn resolve_axes(
    axes: &[String],
    mode: crate::review_mode::ReviewMode,
    deep: bool,
    daemon: bool,
    ensemble: bool,
    available_skills: &[crate::skill_manifest::LoadedSkill],
) -> Result<Option<ResolvedAxes>, String> {
    // -----------------------------------------------------------------------
    // (a) Reserved mode — hard error with placeholder skill names
    // -----------------------------------------------------------------------
    if mode.is_reserved() {
        let placeholder = match mode {
            crate::review_mode::ReviewMode::Tests => "test-coverage, test-quality",
            crate::review_mode::ReviewMode::Release => "release-readiness",
            _ => unreachable!(),
        };
        return Err(format!(
            "mode '{}' requires axes not installed in this version: [{}]",
            mode, placeholder,
        ));
    }

    // -----------------------------------------------------------------------
    // Normalize --axes: filter empties, lowercase, deduplicate (preserving
    // first-occurrence order).
    // -----------------------------------------------------------------------
    let normalized: Vec<String> = {
        let mut seen = std::collections::HashSet::new();
        expand_axis_selections(axes)
            .iter()
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .filter(|a| seen.insert(a.clone()))
            .collect()
    };

    let has_explicit_axes = !normalized.is_empty();

    // -----------------------------------------------------------------------
    // (b) Explicit --axes + legacy flag → hard error
    // -----------------------------------------------------------------------
    if has_explicit_axes {
        let legacy_flag = if deep {
            Some("--deep")
        } else if daemon {
            Some("--daemon")
        } else if ensemble {
            Some("--ensemble")
        } else {
            None
        };
        if let Some(flag) = legacy_flag {
            return Err(format!(
                "multi-axis review is not supported with {} yet",
                flag,
            ));
        }
    }

    // -----------------------------------------------------------------------
    // (c) Explicit --axes → validate against available skills
    // -----------------------------------------------------------------------
    if has_explicit_axes {
        let available_names: Vec<String> = available_skills
            .iter()
            .map(|s| s.manifest.name.to_ascii_lowercase())
            .collect();

        let mut matched = Vec::new();
        for axis in &normalized {
            let idx = available_names
                .iter()
                .position(|n| n == axis)
                .ok_or_else(|| {
                    format!(
                        "unknown skill axis '{}'; available: [{}], or a set: default, audit",
                        axis,
                        available_names.join(", "),
                    )
                })?;
            matched.push(available_skills[idx].clone());
        }
        return Ok(Some(ResolvedAxes {
            skills: matched,
            source: crate::skill_audit::AxisSelectionSource::ExplicitAxes,
        }));
    }

    // -----------------------------------------------------------------------
    // (d) Legacy flag without explicit --axes → legacy fallback
    // -----------------------------------------------------------------------
    if deep || daemon || ensemble {
        return Ok(None);
    }

    // -----------------------------------------------------------------------
    // (e) Default code mode → ModeMacro with bundled axes
    // -----------------------------------------------------------------------
    if mode == crate::review_mode::ReviewMode::Code && !available_skills.is_empty() {
        let mut skills = Vec::new();
        let mut all_found = true;
        for &axis_name in CODE_MODE_MACRO_AXES {
            if let Some(skill) = available_skills
                .iter()
                .find(|s| s.manifest.name.eq_ignore_ascii_case(axis_name))
            {
                skills.push(skill.clone());
            } else {
                tracing::warn!(
                    skill = axis_name,
                    "bundled skill not found; falling back to legacy review"
                );
                all_found = false;
                break;
            }
        }
        if all_found {
            return Ok(Some(ResolvedAxes {
                skills,
                source: crate::skill_audit::AxisSelectionSource::ModeMacro,
            }));
        }
    }

    // -----------------------------------------------------------------------
    // (f) Prose modes (plan, docs) without --axes → legacy fallback
    // -----------------------------------------------------------------------
    Ok(None)
}

// ---------------------------------------------------------------------------
// Tests for resolve_axes
// ---------------------------------------------------------------------------

#[cfg(test)]
mod post_to_pr_tests {
    use super::*;

    fn req(base: &str, diff: &str) -> github_report::PostReviewRequest {
        github_report::PostReviewRequest {
            owner: "acme".into(),
            repo: "widget".into(),
            pr_number: 7,
            token: "ghp_testtoken".into(),
            findings: vec![],
            diff_text: diff.into(),
            version: "0.0.0".into(),
            incomplete: None,
            run_id: "01RUN".into(),
            commit_sha: "deadbeef".into(),
            api_base_url: Some(base.to_string()),
            bot_login: None,
            max_inline: github_report::DEFAULT_MAX_INLINE,
        }
    }

    /// #769: a PR diff that does not parse posts nothing, and the run is
    /// exit 3 whatever the review found (as a failed file is, #753). Any
    /// other post failure is exit 3 too (#811); a post that works keeps the
    /// review's code.
    #[tokio::test]
    async fn a_malformed_pr_diff_is_exit_3_and_posts_nothing() {
        let server = wiremock::MockServer::start().await;
        let client = reqwest::Client::new();
        let malformed = "--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@\n-x\n";
        assert_eq!(
            post_to_pr(&client, &req(&server.uri(), malformed), 1).await,
            3
        );
        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );
        // The server has no routes, so this post fails with a 404: a failed
        // post that was asked for is exit 3 too (#811), not the review's 1.
        let fine = "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(post_to_pr(&client, &req(&server.uri(), fine), 1).await, 3);
    }
}

#[cfg(test)]
mod axes_tests {
    use super::*;

    fn mock_skill(name: &str) -> crate::skill_manifest::LoadedSkill {
        crate::skill_manifest::LoadedSkill {
            manifest: crate::skill_manifest::SkillManifest {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                display_name: name.to_string(),
                description: String::new(),
                axis: crate::skill_manifest::Axis::Correctness,
                max_severity: crate::finding::Severity::Critical,
                target_findings: None,
                test_files_only: false,
                capability: crate::skill_manifest::Capability {
                    mode: crate::skill_manifest::CapabilityMode::Pure,
                },
                preferred_model: None,
                fallback_models: None,
                calibration_namespace: None,
                prompts: crate::skill_manifest::Prompts {
                    primary: "test prompt".into(),
                    anthropic: None,
                    openai: None,
                    google: None,
                },
                checklist: vec![],
                ast_rules: vec![],
                context7: None,
            },
            source_path: std::path::PathBuf::from(format!("skills/{}.toml", name)),
            manifest_sha256: "abc123".to_string(),
            trust_tier: crate::skill_manifest::TrustTier::Bundled,
            origin: crate::skill_manifest::SkillOrigin::Embedded,
        }
    }

    fn bundled_skills() -> Vec<crate::skill_manifest::LoadedSkill> {
        vec![
            mock_skill("architecture"),
            mock_skill("correctness"),
            mock_skill("performance"),
            mock_skill("security"),
            mock_skill("simplicity"),
            mock_skill("testing-antipatterns"),
        ]
    }

    // A1: explicit_axes_resolves
    #[test]
    fn explicit_axes_resolves() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].manifest.name, "security");
        assert_eq!(
            resolved.source,
            crate::skill_audit::AxisSelectionSource::ExplicitAxes,
        );
    }

    // A2: explicit_multiple_axes
    #[test]
    fn explicit_multiple_axes() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["correctness".into(), "security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.skills.len(), 2);
        assert_eq!(resolved.skills[0].manifest.name, "correctness");
        assert_eq!(resolved.skills[1].manifest.name, "security");
        assert_eq!(
            resolved.source,
            crate::skill_audit::AxisSelectionSource::ExplicitAxes,
        );
    }

    // A3: default_code_mode_resolves_to_bundled
    #[test]
    fn default_code_mode_resolves_to_bundled() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.skills.len(), 3);
        assert_eq!(
            resolved.source,
            crate::skill_audit::AxisSelectionSource::ModeMacro,
        );
        let names: Vec<&str> = resolved
            .skills
            .iter()
            .map(|s| s.manifest.name.as_str())
            .collect();
        assert_eq!(names, &["correctness", "security", "testing-antipatterns"]);
    }

    /// `audit` means every bundled axis. A seventh manifest in `skills/`
    /// fails this until someone decides whether `audit` includes it.
    #[test]
    fn audit_names_every_embedded_skill() {
        let mut shipped = quorum::skill_manifest::embedded_skill_names();
        let mut audit: Vec<String> = AUDIT_AXES.iter().map(|s| s.to_string()).collect();
        shipped.sort();
        audit.sort();
        assert_eq!(audit, shipped);
        for name in CODE_MODE_MACRO_AXES {
            assert!(
                AUDIT_AXES.contains(name),
                "default axis {name} missing from audit"
            );
        }
    }

    /// #631: `default` and `audit` are names for sets, expanded in place and
    /// deduplicated against anything listed alongside them.
    #[test]
    fn named_selections_expand_and_deduplicate() {
        let skills = bundled_skills();
        let names = |axes: &[&str]| -> Vec<String> {
            let axes: Vec<String> = axes.iter().map(|s| s.to_string()).collect();
            resolve_axes(
                &axes,
                crate::review_mode::ReviewMode::Code,
                false,
                false,
                false,
                &skills,
            )
            .unwrap()
            .unwrap()
            .skills
            .iter()
            .map(|s| s.manifest.name.clone())
            .collect()
        };
        assert_eq!(
            names(&["default"]),
            ["correctness", "security", "testing-antipatterns"]
        );
        assert_eq!(
            names(&["Audit"]),
            [
                "correctness",
                "security",
                "testing-antipatterns",
                "architecture",
                "simplicity",
                "performance"
            ]
        );
        assert_eq!(
            names(&["security", "default"]),
            ["security", "correctness", "testing-antipatterns"],
            "listed first stays first; the expansion does not repeat it"
        );
        assert_eq!(names(&["default", "performance"]).len(), 4);
        assert!(
            resolve_axes(
                &["defaults".into()],
                crate::review_mode::ReviewMode::Code,
                false,
                false,
                false,
                &skills
            )
            .is_err()
        );
    }

    // A4: deep_suppresses_default_axes
    #[test]
    fn deep_suppresses_default_axes() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Code,
            true,
            false,
            false,
            &skills,
        );
        assert!(result.unwrap().is_none());
    }

    // A5: daemon_suppresses_default_axes
    #[test]
    fn daemon_suppresses_default_axes() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Code,
            false,
            true,
            false,
            &skills,
        );
        assert!(result.unwrap().is_none());
    }

    // A6: ensemble_suppresses_default_axes
    #[test]
    fn ensemble_suppresses_default_axes() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            true,
            &skills,
        );
        assert!(result.unwrap().is_none());
    }

    // A7: explicit_axes_with_deep_errors
    #[test]
    fn explicit_axes_with_deep_errors() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["security".into()],
            crate::review_mode::ReviewMode::Code,
            true,
            false,
            false,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(err.contains("--deep"), "expected --deep in error: {}", err);
    }

    // A8: explicit_axes_with_ensemble_errors
    #[test]
    fn explicit_axes_with_ensemble_errors() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            true,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("--ensemble"),
            "expected --ensemble in error: {}",
            err
        );
    }

    // A9: explicit_axes_with_daemon_errors
    #[test]
    fn explicit_axes_with_daemon_errors() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            true,
            false,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("--daemon"),
            "expected --daemon in error: {}",
            err
        );
    }

    // A10: reserved_mode_tests_errors
    #[test]
    fn reserved_mode_tests_errors() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Tests,
            false,
            false,
            false,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("test-coverage"),
            "expected test-coverage in error: {}",
            err
        );
        assert!(
            err.contains("mode 'tests'"),
            "expected mode name in error: {}",
            err
        );
    }

    // A11: reserved_mode_release_errors
    #[test]
    fn reserved_mode_release_errors() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Release,
            false,
            false,
            false,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("release-readiness"),
            "expected release-readiness in error: {}",
            err
        );
        assert!(
            err.contains("mode 'release'"),
            "expected mode name in error: {}",
            err
        );
    }

    // A12: unknown_axis_errors
    #[test]
    fn unknown_axis_errors() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["nonexistent".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("unknown skill axis 'nonexistent'"),
            "expected unknown axis in error: {}",
            err
        );
        assert!(
            err.contains("available:"),
            "expected available list in error: {}",
            err
        );
    }

    // A13: prose_plan_uses_legacy
    #[test]
    fn prose_plan_uses_legacy() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Plan,
            false,
            false,
            false,
            &skills,
        );
        assert!(result.unwrap().is_none());
    }

    // A14: prose_docs_uses_legacy
    #[test]
    fn prose_docs_uses_legacy() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Docs,
            false,
            false,
            false,
            &skills,
        );
        assert!(result.unwrap().is_none());
    }

    // A15: case_insensitive_axis_match
    #[test]
    fn case_insensitive_axis_match() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["SECURITY".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].manifest.name, "security");
    }

    // A16: empty_axis_strings_filtered
    #[test]
    fn empty_axis_strings_filtered_with_valid() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["".into(), "security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].manifest.name, "security");
    }

    #[test]
    fn empty_axis_strings_filtered_all_empty() {
        let skills = bundled_skills();
        // All empty strings → normalized is empty → falls through to default
        // code mode which resolves bundled axes.
        let result = resolve_axes(
            &["".into(), "  ".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        // Falls through to code-mode macro since no explicit axes remain
        assert_eq!(resolved.skills.len(), CODE_MODE_MACRO_AXES.len());
        assert_eq!(
            resolved.source,
            crate::skill_audit::AxisSelectionSource::ModeMacro,
        );
    }

    // A17: duplicate_axes_deduplicated
    #[test]
    fn duplicate_axes_deduplicated() {
        let skills = bundled_skills();
        let result = resolve_axes(
            &["security".into(), "security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].manifest.name, "security");
    }

    // A18: empty_available_skills_errors
    #[test]
    fn empty_available_skills_falls_back_to_legacy() {
        let result = resolve_axes(
            &[],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &[], // no skills available
        );
        assert!(
            result.unwrap().is_none(),
            "should fall back to legacy when no skills are installed"
        );
    }

    // A19: multi_legacy_flags_reports_first
    #[test]
    fn multi_legacy_flags_reports_first() {
        let skills = bundled_skills();
        // deep + daemon both set; deep should be reported first
        let result = resolve_axes(
            &["security".into()],
            crate::review_mode::ReviewMode::Code,
            true,
            true,
            false,
            &skills,
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("--deep"),
            "expected --deep (first) in error: {}",
            err
        );
    }
}

#[cfg(test)]
mod skill_integration_tests {
    use crate::skill_audit;
    use quorum::skill_executor;
    use quorum::skill_integrator;
    use quorum::skill_manifest;

    fn mock_loaded_skill(name: &str) -> skill_manifest::LoadedSkill {
        skill_manifest::LoadedSkill {
            manifest: skill_manifest::SkillManifest {
                name: name.to_string(),
                version: "1.0.0".into(),
                display_name: name.into(),
                description: format!("{name} skill"),
                preferred_model: None,
                fallback_models: None,
                calibration_namespace: None,
                axis: skill_manifest::Axis::Correctness,
                max_severity: quorum::finding::Severity::Critical,
                target_findings: None,
                test_files_only: false,
                capability: skill_manifest::Capability {
                    mode: skill_manifest::CapabilityMode::Pure,
                },
                prompts: skill_manifest::Prompts {
                    primary: format!("Review for the {name} axis"),
                    anthropic: None,
                    openai: None,
                    google: None,
                },
                checklist: vec![],
                ast_rules: vec![],
                context7: None,
            },
            trust_tier: skill_manifest::TrustTier::Bundled,
            origin: skill_manifest::SkillOrigin::Embedded,
            source_path: std::path::PathBuf::from(format!("skills/{name}.toml")),
            manifest_sha256: "test-sha".into(),
        }
    }

    fn make_finding_json(title: &str) -> String {
        let f = quorum::finding::FindingBuilder::new()
            .title(title)
            .severity(quorum::finding::Severity::Medium)
            .category(quorum::category::Category::Correctness)
            .source(quorum::finding::Source::Llm("test-model".into()))
            .lines(1, 5)
            .build();
        serde_json::to_string(&f).unwrap()
    }

    struct MockReviewer;
    impl skill_executor::LlmReviewer for MockReviewer {
        fn review(
            &self,
            prompt: &str,
            _model: &str,
            _system_prompt: &str,
        ) -> anyhow::Result<skill_executor::LlmResponse> {
            // Two axes, two wordings of the same defect on the same lines --
            // the shape that #498 proved never merged. Identical titles would
            // make this test pass even with the old title-slug primary key.
            let title = if prompt.contains("security") {
                "Unsanitized input reaches the SQL query"
            } else {
                "SQL injection via string concatenation"
            };
            let json = format!("[{}]", make_finding_json(title));
            Ok(skill_executor::LlmResponse {
                content: json,
                usage: Some(skill_executor::TokenUsage {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    cached_tokens: 0,
                }),
            })
        }
    }

    #[test]
    fn full_pipeline_resolve_execute_integrate() {
        let skills = vec![
            mock_loaded_skill("correctness"),
            mock_loaded_skill("security"),
        ];

        let resolved = super::resolve_axes(
            &["correctness".into(), "security".into()],
            crate::review_mode::ReviewMode::Code,
            false,
            false,
            false,
            &skills,
        )
        .expect("resolve_axes should succeed")
        .expect("should return Some for explicit axes");

        assert_eq!(resolved.skills.len(), 2);
        assert_eq!(
            resolved.source,
            skill_audit::AxisSelectionSource::ExplicitAxes
        );

        let exec_cfg = skill_executor::SkillExecutorConfig {
            run_id: "test-integration".into(),
            axis_selection_source: resolved.source.clone(),
            global_models: vec!["test-model".into()],
            ensemble_pool: vec![],
            ensemble: false,
            max_tokens_per_review: 100_000,
            max_calls_per_review: 10,
            audit_writer: None,
            whole_diff: None,
            warmup: std::sync::Arc::default(),
        };
        let files = vec![quorum::skill_executor::ReviewFile::whole(
            "test.rs".into(),
            "abc123".into(),
            "fn main() {}".into(),
        )];
        let results =
            skill_executor::execute_matrix(&resolved.skills, &files, &MockReviewer, &exec_cfg);

        assert_eq!(results.len(), 2, "one CellResult per skill");
        for r in &results {
            assert!(!r.findings.is_empty(), "each skill should produce findings");
            for f in &r.findings {
                assert!(
                    f.originating_skill.is_some(),
                    "findings must carry originating_skill"
                );
            }
        }

        let tagged: Vec<_> = results
            .iter()
            .flat_map(|cr| {
                cr.findings.iter().map(|f| skill_integrator::TaggedFinding {
                    file_path: "test.rs".into(),
                    finding: f.clone(),
                })
            })
            .collect();
        // Guard the fixture itself: if the mock stops varying the title per
        // axis, this test silently stops covering #498.
        let titles: std::collections::BTreeSet<&str> = results
            .iter()
            .flat_map(|cr| cr.findings.iter().map(|f| f.title.as_str()))
            .collect();
        assert_eq!(
            titles.len(),
            2,
            "the two axes must report differently-worded findings: {titles:?}"
        );

        let int_cfg = skill_integrator::IntegratorConfig::default();
        let output = skill_integrator::integrate(tagged, &int_cfg);
        assert_eq!(
            output.findings.len(),
            1,
            "integrator must merge the two axes' overlapping findings into one (#498)"
        );

        let total_prompt: u64 = results.iter().map(|r| r.usage.prompt_tokens).sum();
        assert!(total_prompt > 0, "token usage should be tracked");
    }

    /// One answer carrying the two mastra-30384 findings (#886): one range
    /// contains the other and the titles share "fails".
    struct TwoDefectsInOneAnswer;
    impl skill_executor::LlmReviewer for TwoDefectsInOneAnswer {
        fn review(
            &self,
            _prompt: &str,
            _model: &str,
            _system_prompt: &str,
        ) -> anyhow::Result<skill_executor::LlmResponse> {
            let finding = |title: &str, severity, end| {
                let f = quorum::finding::FindingBuilder::new()
                    .title(title)
                    .severity(severity)
                    .category(quorum::category::Category::Correctness)
                    .source(quorum::finding::Source::Llm("test-model".into()))
                    .lines(4647, end)
                    .build();
                serde_json::to_string(&f).unwrap()
            };
            Ok(skill_executor::LlmResponse {
                content: format!(
                    "[{},{}]",
                    finding(
                        "End the workflow span when the early ownership claim fails",
                        quorum::finding::Severity::Medium,
                        4647,
                    ),
                    finding(
                        "Release the lease if snapshot preparation fails",
                        quorum::finding::Severity::High,
                        4660,
                    ),
                ),
                usage: None,
            })
        }
    }

    #[test]
    fn two_findings_in_one_answer_reach_the_output_as_two() {
        // #886, through the executor: the integrator tells one cell's
        // findings apart by the call id the executor stamps on them, so the
        // rule holds only while that stamp is there.
        let skills = vec![mock_loaded_skill("correctness")];
        let exec_cfg = skill_executor::SkillExecutorConfig {
            run_id: "test-same-cell".into(),
            axis_selection_source: skill_audit::AxisSelectionSource::ExplicitAxes,
            global_models: vec!["test-model".into()],
            ensemble_pool: vec![],
            ensemble: false,
            max_tokens_per_review: 100_000,
            max_calls_per_review: 10,
            audit_writer: None,
            whole_diff: None,
            warmup: std::sync::Arc::default(),
        };
        let files = vec![quorum::skill_executor::ReviewFile::whole(
            "workflow.ts".into(),
            "abc123".into(),
            "export {}".into(),
        )];
        let results =
            skill_executor::execute_matrix(&skills, &files, &TwoDefectsInOneAnswer, &exec_cfg);
        assert_eq!(results.len(), 1, "one cell");

        let tagged: Vec<_> = results[0]
            .findings
            .iter()
            .map(|f| skill_integrator::TaggedFinding {
                file_path: "workflow.ts".into(),
                finding: f.clone(),
            })
            .collect();
        let output =
            skill_integrator::integrate(tagged, &skill_integrator::IntegratorConfig::default());

        let mut got: Vec<_> = output
            .findings
            .iter()
            .map(|f| (f.title.as_str(), f.severity.clone(), f.line_end))
            .collect();
        got.sort_by_key(|g| g.0);
        assert_eq!(
            got,
            vec![
                (
                    "End the workflow span when the early ownership claim fails",
                    quorum::finding::Severity::Medium,
                    4647
                ),
                (
                    "Release the lease if snapshot preparation fails",
                    quorum::finding::Severity::High,
                    4660
                ),
            ]
        );
    }
}

/// #757: pass a calibrator state file result through, or print the error
/// with its way out (worded in the lib, the same for every caller) and give
/// `None`, after which the caller exits 3.
fn state_file_or_report<T>(r: Result<T, quorum::calibrator_files::StateFileError>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("{}", e.user_message());
            None
        }
    }
}

/// #757: everything `calibrate` will write, serialized and checked before
/// anything is written, and the state dir created.
fn calibrate_outputs(
    qhome: &std::path::Path,
    model: Option<&quorum::calibrator_model::CalibratorModel>,
    config: &quorum::threshold_config::ThresholdConfig,
) -> Result<Vec<(std::path::PathBuf, String)>, quorum::calibrator_files::StateFileError> {
    use quorum::calibrator_files::StateFileError;
    let mut files = Vec::new();
    if let Some(m) = model {
        files.push((qhome.join("calibrator_model.toml"), m.to_toml()?));
    }
    // A run that only trained the model (no joined traces) must not erase the
    // deployed thresholds.
    if config.suppress.is_some() || config.boost.is_some() {
        config
            .validate()
            .map_err(|reason| StateFileError::InvalidComputed { reason })?;
        files.push((qhome.join("calibrator_thresholds.toml"), config.to_toml()?));
    }
    std::fs::create_dir_all(qhome).map_err(|source| StateFileError::Write {
        path: qhome.to_path_buf(),
        source,
    })?;
    Ok(files)
}

async fn run_review(opts: cli::ReviewOpts) -> i32 {
    // The empty-files case is now rejected at the clap layer via
    // `#[arg(required = true, num_args = 1..)]` on `ReviewOpts.files`
    // (issue #89). The redundant handler-level guard was removed.

    // The `--deep` and stages settings, checked before anything slow or
    // remote: the feedback index (which can wait on an embedding-model
    // download) and the PR description fetch (quorum on #924). Their view of
    // the environment: a value that is not Unicode is read lossily, so it is
    // invalid (exit 3) rather than looking unset.
    let env_lossy = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
    // How `--deep` ends its loop (#882): candidates and verify turns unless
    // --deep-single-pass or QUORUM_DEEP_CANDIDATES=0. Read once per run; a
    // value other than 0 or 1 is exit 3.
    let deep_candidates = if opts.deep {
        match agent::deep_candidates(opts.deep_single_pass, env_lossy) {
            Ok(on) => on,
            Err(e) => {
                eprintln!("Error: {e}");
                return 3;
            }
        }
    } else {
        false
    };
    // Whether `--deep` offers find_definition (#917): QUORUM_DEEP_FIND_DEFINITION=1.
    // Read once per run; a value other than 0 or 1 is exit 3.
    let deep_find_definition = if opts.deep {
        match agent::deep_find_definition(env_lossy) {
            Ok(on) => on,
            Err(e) => {
                eprintln!("Error: {e}");
                return 3;
            }
        }
    } else {
        false
    };
    // Whether the review runs as stages (#936, #938): QUORUM_STAGED=1. Read
    // once per run, on every review; another value, or a `--deep` setting it
    // contradicts, is exit 3. Where the stages cannot stand in, the run is
    // as without it, and says so.
    let staged = match agent::stages::staged(
        opts.deep_single_pass,
        deep_candidates || !opts.deep,
        env_lossy,
    ) {
        Ok(on) => on,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    let several_models = opts.model.iter().filter(|m| !m.trim().is_empty()).count() > 1;
    let not_staged = [
        (opts.daemon, "--daemon"),
        (opts.ensemble, "--ensemble"),
        (opts.mode.is_prose(), "--mode plan|docs"),
        (several_models && !opts.deep, "more than one --model"),
    ]
    .into_iter()
    .find_map(|(set, what)| set.then_some(what));
    if staged && let Some(what) = not_staged {
        eprintln!(
            "Note: {}=1 does not apply with {what}; the review runs as without it.",
            agent::stages::ENV_STAGED
        );
    }
    let staged = staged && not_staged.is_none();

    // If --daemon flag is set, send requests to running daemon. First, before
    // tracing is set up: every flag the daemon does not honour (`--trace`,
    // `--mode plan|docs` and `--axes` among them) is refused there (#792).
    if opts.daemon {
        // The daemon path uses reqwest::blocking and synchronous file I/O.
        // Keep it off Tokio's runtime so its blocking client can shut down
        // without panicking in an asynchronous context.
        return match tokio::task::spawn_blocking(move || run_review_via_daemon(&opts)).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("Error: daemon review worker failed: {}", e);
                3
            }
        };
    }

    // Initialize structured tracing if --trace flag or QUORUM_TRACE=1 env var
    let trace_enabled = opts.trace
        || std::env::var("QUORUM_TRACE")
            .map(|v| v == "1")
            .unwrap_or(false);
    let _trace_guard = if trace_enabled {
        // #503: route through quorum_dir() so QUORUM_TRACE honours
        // QUORUM_HOME. This read `$HOME` directly, so tracing wrote to the
        // developer's real ~/.quorum even when QUORUM_HOME pointed elsewhere
        // -- an isolation leak that only showed up when tracing was enabled.
        let trace_path = quorum_dir().join("trace.jsonl");
        eprintln!("Tracing enabled: writing to {}", trace_path.display());
        trace_subscriber::init_trace_subscriber(Some(trace_path))
    } else {
        None
    };

    // Prose review modes are not yet supported with --deep. (With --daemon
    // they are refused with the daemon's other flags, #792.)
    if opts.mode.is_prose() && opts.deep {
        eprintln!(
            "error: --mode {} is not supported with --deep yet",
            opts.mode
        );
        return 3;
    }

    // Reserved modes are not yet implemented.
    if opts.mode.is_reserved() {
        eprintln!(
            "error: --mode {} is reserved and not yet implemented",
            opts.mode,
        );
        return 3;
    }

    // Warn on mode/extension mismatch (advisory, never blocks the review).
    {
        let prose_extensions = ["md", "txt", "adoc", "rst"];
        for f in &opts.files {
            if let Some(ext) = f.extension().and_then(|e| e.to_str()) {
                let ext_lower = ext.to_lowercase();
                let is_prose_ext = prose_extensions.contains(&ext_lower.as_str());
                if opts.mode == crate::review_mode::ReviewMode::Code && is_prose_ext {
                    eprintln!(
                        "warning: '{}' looks like a prose file. \
                         Use --mode plan or --mode docs for non-code review.",
                        f.display()
                    );
                } else if opts.mode.is_prose() && !is_prose_ext {
                    eprintln!(
                        "warning: '{}' does not look like a prose file but --mode {} was specified.",
                        f.display(),
                        opts.mode,
                    );
                }
            }
        }
    }

    // Load config
    let cfg = match Config::load(&EnvConfigSource) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {}", e);
            return 3;
        }
    };

    // Build LLM client if API key is available (implements both LlmReviewer and AgentReviewer)
    // Arc-wrapped for sharing across parallel file reviews
    // `None` without an API key (AST-only). The reasoning effort and the
    // proxy-cache bypass (`--no-cache` / QUORUM_BYPASS_PROXY_CACHE: skip the
    // proxy's response cache so each call reaches the provider, for A/B runs;
    // default off) are resolved inside `review_client`, as for the daemon
    // and the MCP server.
    let llm_client: Option<std::sync::Arc<llm_client::OpenAiClient>> =
        match llm_client::review_client(&cfg, opts.reasoning_effort.as_deref(), opts.no_cache) {
            Ok(c) => c.map(std::sync::Arc::new),
            Err(e) => {
                eprintln!("error: cannot construct LLM client: {e}");
                return 3;
            }
        };
    let llm_reviewer: Option<&dyn LlmReviewer> = llm_client.as_deref().map(|c| c as _);

    // -----------------------------------------------------------------------
    // Skill axis resolution: load manifests, resolve --axes, build executor
    // infrastructure.
    // -----------------------------------------------------------------------
    let quorum_home_for_skills = quorum_dir();
    let user_skills_dir = quorum_home_for_skills.clone();
    let loaded = match beside_binary_dir(std::env::current_exe()) {
        Ok(dir) => skill_manifest::load_skills(&dir, &user_skills_dir),
        // #781: without the binary's path there is no "beside the binary";
        // the working directory is never used in its place.
        Err(e) => {
            eprintln!(
                "note: cannot locate the quorum binary ({e}); skipping skills beside it, using the built-in and {} skills",
                user_skills_dir.join("skills").display()
            );
            skill_manifest::load_skills_without_beside_binary(&user_skills_dir)
        }
    };
    let available_skills = match loaded {
        Ok(s) => s,
        // A manifest that cannot be loaded is configuration that failed, so
        // the run stops (CLAUDE.md, "Fail fast"). It used to log a warning,
        // hidden at the default level, and review with no axes at all.
        Err(e) => {
            eprintln!("error: cannot load skill manifests: {e:#}");
            return 3;
        }
    };

    let resolved_axes = match resolve_axes(
        &opts.axes,
        opts.mode,
        // The stages take the axes as lenses, with --deep too (#938).
        opts.deep && !staged,
        opts.daemon,
        opts.ensemble,
        &available_skills,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {}", e);
            return 3;
        }
    };

    // Warn if --axes given but no LLM client.
    if resolved_axes.is_some() && llm_client.is_none() && !opts.axes.is_empty() {
        eprintln!("warning: --axes requires an LLM client; running AST-only review");
    }

    // Log axis resolution.
    if let Some(ref ra) = resolved_axes {
        let names: Vec<&str> = ra.skills.iter().map(|s| s.manifest.name.as_str()).collect();
        tracing::info!(axes = ?names, source = ?ra.source, "skill axes resolved");
    }

    // One per run, shared by every file's `execute_matrix` on both paths:
    // the run's first axis call goes alone, the rest wait for it (#847).
    let cache_warmup = std::sync::Arc::new(quorum::skill_executor::CacheWarmup::default());
    let skill_audit_writer: Option<
        std::sync::Arc<skill_audit::AuditWriter<skill_audit::SkillInvocationRecord>>,
    > = resolved_axes.as_ref().map(|_| {
        std::sync::Arc::new(skill_audit::AuditWriter::new(
            quorum_home_for_skills.join(skill_audit::SKILL_INVOCATIONS_FILE),
        ))
    });
    let integrator_audit_writer: Option<
        std::sync::Arc<skill_audit::AuditWriter<skill_audit::IntegratorDecisionRecord>>,
    > = resolved_axes.as_ref().map(|_| {
        std::sync::Arc::new(skill_audit::AuditWriter::new(
            quorum_home_for_skills.join(skill_audit::INTEGRATOR_DECISIONS_FILE),
        ))
    });

    // Build pipeline config.
    // Precedence: --model > QUORUM_ENSEMBLE_MODELS (ensemble only) > QUORUM_MODEL.
    let flag_models: Vec<String> = opts
        .model
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let models = if !flag_models.is_empty() {
        flag_models
    } else if opts.ensemble {
        // Ensemble: use QUORUM_ENSEMBLE_MODELS or default set
        std::env::var("QUORUM_ENSEMBLE_MODELS")
            .unwrap_or_else(|_| cfg.model.clone())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![cfg.model.clone()]
    };

    // #776: a model `--deep` cannot call fails the run here, before any
    // request, rather than once per turn of every file.
    if (opts.deep || staged)
        && llm_client.is_some()
        && let Some(reason) = deep_model_refusal(&models, opts.deep)
    {
        eprintln!("error: {reason}");
        return 3;
    }

    // Load feedback for calibration. Honor QUORUM_HOME via quorum_dir() so
    // hermetic tests and alternate installs route through the same dir as
    // stats/feedback. Without this, `review` could ingest from one inbox
    // and calibrate against a different feedback log (#95 review feedback).
    let qhome = quorum_dir();
    let storage_handle = quorum::storage::initialize(&qhome).unwrap_or_else(|e| {
        eprintln!(
            "warning: failed to initialize storage: {}. Using in-memory database.",
            e
        );
        quorum::storage::in_memory_handle()
    });
    let feedback_path = qhome.join("feedback.jsonl");
    // Cross-file context (#927): QUORUM_CROSS_FILE_CONTEXT=1, every mode.
    // Read once per run; a value other than 0 or 1 is exit 3.
    let cross_file_context = match pipeline::cross_file_context(env_lossy) {
        Ok(on) => on,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    // The related diff (#928): QUORUM_RELATED_DIFF=1, every mode. Read once
    // per run; a value other than 0 or 1 is exit 3.
    let related_diff = match pipeline::related_diff(env_lossy) {
        Ok(on) => on,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    // How many tool calls `--deep` runs per file: --deep-tool-calls, else
    // QUORUM_DEEP_TOOL_CALLS, else 10. Read once per run; an invalid value
    // is exit 3 before any file is reviewed.
    let deep_tool_calls = if opts.deep {
        match agent::deep_tool_calls(opts.deep_tool_calls, env_lossy) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("Error: {e}");
                return 3;
            }
        }
    } else {
        0
    };
    let deep_settings = DeepSettings {
        candidates: deep_candidates,
        find_definition: deep_find_definition,
        staged,
        tool_calls: deep_tool_calls,
    };

    let feedback_store = feedback::FeedbackStore::new(feedback_path.clone());
    let feedback_entries = feedback_store.load_all().unwrap_or_default();
    if !feedback_entries.is_empty() {
        tracing::debug!(entries = feedback_entries.len(), "loaded feedback entries");
    }

    // Parse diff file if provided for change-scoped review
    let (parsed_diff, diff_ranges) = match load_diff_file(&opts) {
        Ok(Some(LoadedDiff {
            text: _,
            parsed,
            ranges,
        })) => (Some(parsed), ranges),
        Ok(None) => (None, None),
        Err(()) => return 3,
    };

    let parsed_diff = parsed_diff.map(std::sync::Arc::new);

    // The run's `--parallel` bound (#849), on every path: a single file and
    // `--parallel 1` included. Lives on `pipeline_cfg` and is never cleared.
    let semaphore = pipeline::llm_semaphore(opts.parallel);

    // Pre-build FeedbackIndex once for sharing across parallel tasks.
    // --fast skips fastembed model load and uses Jaccard-only matching.
    let shared_feedback_index = {
        let feedback_path_ref = qhome.join("feedback.jsonl");
        if feedback_path_ref.exists() {
            let store = feedback::FeedbackStore::new(feedback_path_ref);
            let build_result = if opts.fast {
                feedback_index::FeedbackIndex::build_bm25(&store)
            } else {
                feedback_index::FeedbackIndex::build(&store)
            };
            match build_result {
                Ok(idx) => {
                    tracing::debug!(
                        fast_mode = opts.fast,
                        "FeedbackIndex: pre-built for parallel calibration"
                    );
                    Some(std::sync::Arc::new(std::sync::Mutex::new(idx)))
                }
                Err(e) => {
                    eprintln!("Warning: Could not build feedback index: {}", e);
                    None
                }
            }
        } else {
            None
        }
    };

    let injector_project_root = opts.files.first().map(|f| pipeline::find_project_root(f));
    let context_injector = context::bootstrap::build_production_injector_with_project(
        &qhome,
        &feedback_entries,
        injector_project_root.as_deref(),
    );
    if context_injector.is_some() {
        tracing::info!(
            "context injector wired from ~/.quorum/sources.toml — auto-inject is active"
        );
    }

    // One Context7 fetcher (one HTTP client) for the whole review (#843).
    // CR8: distinguish "not yet built" from "init failed". A None fetcher
    // alone would fall through to the per-file path in pipeline.rs, which
    // would re-fail `Context7HttpFetcher::from_env()` once per file and
    // abort each review. Carrying the failure forward as a sticky flag
    // lets the pipeline skip enrichment cleanly.
    let (context7_fetcher, context7_disabled): (
        Option<std::sync::Arc<dyn crate::context_enrichment::ContextFetcher>>,
        bool,
    ) = if opts.skip_context7 {
        (None, false)
    } else {
        // A configured base the validator rejects stops the run here, before
        // any file is reviewed (#849): the search would carry the key there.
        let base = match crate::context_enrichment::context7_base_url_from_env() {
            Ok(base) => base,
            Err(e) => {
                eprintln!("Error: {e}");
                return 3;
            }
        };
        match crate::context_enrichment::Context7HttpFetcher::from_env(&base) {
            Ok(http) => (
                Some(std::sync::Arc::new(http)
                    as std::sync::Arc<
                        dyn crate::context_enrichment::ContextFetcher,
                    >),
                false,
            ),
            Err(e) => {
                tracing::warn!(error = %e, "Context7 HTTP fetcher init failed; disabling Context7 enrichment for this review");
                (None, true)
            }
        }
    };

    // Generate run_id early so it can be shared between TraceProvenance
    // and ReviewRecord (design constraint: same ULID for join key).
    let run_id = review_log::ReviewRecord::new_ulid();

    // Compute trace provenance ONCE before per-file fanout (design H3).
    let trace_provenance = {
        let first_file = opts.files.first().map(|p| p.as_path());
        let repo = first_file.and_then(review_log::detect_repo);
        let git_dir = first_file
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let commit_sha = std::process::Command::new("git")
            .current_dir(&git_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let dirty = std::process::Command::new("git")
            .current_dir(&git_dir)
            .args(["status", "--porcelain"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| !o.stdout.is_empty());

        quorum::calibrator_trace::TraceProvenance {
            quorum_version: Some(env!("CARGO_PKG_VERSION").into()),
            repo,
            commit_sha,
            dirty,
            review_model: models.first().cloned(),
            run_id: Some(run_id.clone()),
            timestamp: Some(chrono::Utc::now().to_rfc3339()),
        }
    };

    // Build calibrator config, loading data-driven thresholds if available.
    let mut calibrator_config = calibrator::CalibratorConfig {
        review_model: models.first().cloned(),
        trace_provenance: Some(trace_provenance),
        ..Default::default()
    };
    let thresholds_path = qhome.join("calibrator_thresholds.toml");
    let Some(loaded_tc) = state_file_or_report(
        quorum::threshold_config::ThresholdConfig::load_from(&thresholds_path),
    ) else {
        return 3;
    };
    if let Some(tc) = loaded_tc.as_ref() {
        calibrator_config.suppress_threshold = tc.suppress.as_ref().map(|p| p.threshold);
        calibrator_config.boost_threshold = tc.boost.as_ref().map(|p| p.threshold);
        tracing::info!(
            suppress = ?calibrator_config.suppress_threshold,
            boost = ?calibrator_config.boost_threshold,
            composite = tc.composite_model,
            "loaded data-driven calibrator thresholds"
        );
    }
    // Load composite calibrator model if available.
    let model_path = qhome.join("calibrator_model.toml");
    let Some(loaded_model) = state_file_or_report(
        quorum::calibrator_model::CalibratorModel::load_from(&model_path),
    ) else {
        return 3;
    };
    if let Some(model) = loaded_model {
        // #748: the stacker was removed. A model file that still has one
        // loads (P(real) decides as before) and the run says, once, how to
        // drop it: not silent, not blocking. Not when the calibrator is off:
        // nothing reads the model then (CodeRabbit on #819).
        if model
            .real_score
            .as_ref()
            .is_some_and(|r| r.retired_decision.is_some())
            && !quorum::calibrator::calibrator_disabled(&calibrator_config)
        {
            eprintln!("{}", quorum::real_score::RETIRED_STACKER_NOTE);
        }
        tracing::info!(
            word_lor_entries = model.word_lor.len(),
            family_rates = model.family_fp_rate.len(),
            language_rates = model.language_fp_rate.len(),
            has_logistic = model.logistic_model.is_some(),
            "loaded composite calibrator model"
        );
        calibrator_config.model = Some(model);
    }
    if loaded_tc.as_ref().is_some_and(|tc| tc.composite_model) && calibrator_config.model.is_none()
    {
        eprintln!(
            "{}",
            quorum::calibrator_files::composite_without_model_note(&thresholds_path, &model_path)
        );
        calibrator_config.suppress_threshold = None;
        calibrator_config.boost_threshold = None;
    }
    // QUORUM_FORCE_THRESHOLD overrides both suppress and boost.
    if let Ok(v) = std::env::var("QUORUM_FORCE_THRESHOLD") {
        let has_composite = calibrator_config.model.is_some();
        match v.parse::<f64>() {
            Ok(t) if t.is_finite() && (has_composite || (0.0..=1.0).contains(&t)) => {
                calibrator_config.force_threshold = Some(t);
                tracing::warn!(
                    threshold = t,
                    "QUORUM_FORCE_THRESHOLD active -- collapses neutral zone \
                     (suppress when score < {t}, boost when score >= {t})"
                );
            }
            Ok(t) => {
                let expected = if has_composite {
                    "expected finite value"
                } else {
                    "expected finite value in [0.0, 1.0]"
                };
                tracing::warn!(
                    raw = %v,
                    parsed = t,
                    "ignoring QUORUM_FORCE_THRESHOLD: {expected}"
                );
            }
            Err(e) => {
                tracing::warn!(
                    raw = %v,
                    error = %e,
                    "ignoring QUORUM_FORCE_THRESHOLD: parse failed"
                );
            }
        }
    }

    let mut pipeline_cfg = PipelineConfig {
        models,
        complexity_threshold: opts.complexity_threshold,
        feedback: feedback_entries,
        feedback_store: Some(feedback_path.clone()),
        diff_ranges,
        parsed_diff,
        framework_overrides: opts.framework.clone(),
        skip_context7: opts.skip_context7,
        fast: opts.fast,
        semaphore,
        feedback_index: shared_feedback_index,
        context_injector,
        context7_fetcher,
        context7_disabled,
        calibrator_config,
        mode: opts.mode,
        judge_enabled: opts.judge
            || std::env::var("QUORUM_JUDGE")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
        judge_model: opts
            .judge_model
            .clone()
            .or_else(|| {
                std::env::var("QUORUM_JUDGE_MODEL")
                    .ok()
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| crate::cli::DEFAULT_JUDGE_MODEL.to_string()),
        judge_client: llm_client.clone(),
        // #716/#558: state paths come from the one resolved state dir, so
        // QUORUM_HOME relocates user rules and the judge cache along with
        // feedback and the review store.
        user_rules_dir: Some(quorum::state_dir::user_rules_dir(&qhome)),
        judge_cache_path: Some(quorum::state_dir::judge_cache_path(&qhome)),
        ..Default::default()
    };

    let suppress_rules = match load_run_suppressions(&opts.files) {
        Ok(rules) => rules,
        Err(e) => {
            eprintln!("error: {e}");
            return 3;
        }
    };
    // #632: `.quorum/review.toml` -- per-path axes, project notes, and
    // suppressions, found per file. Scopes narrow the default set; an
    // explicit --axes outranks them, and the legacy paths (no resolved
    // axes) do not consult them, except the `--deep` loop (#890), where a
    // scope decides only whether the file goes to the agent.
    let repo_scopes = std::sync::Arc::new(RepoScopes::new(
        available_skills.clone(),
        (resolved_axes.is_some() && opts.axes.is_empty()) || (opts.deep && !staged),
    ));
    pipeline_cfg.judge_skip = Some({
        let scopes = repo_scopes.clone();
        std::sync::Arc::new(move |file: &std::path::Path, source: &str| {
            scopes.asks_nothing(file, source)
        })
    });
    // #891: one value for the run, so both deep paths count into it.
    let deep_exclusions = std::sync::Arc::new(tools::ModelExclusions::new({
        let scopes = repo_scopes.clone();
        move |file: &std::path::Path| scopes.keeps_from_tools(file)
    }));
    // #927: a file review.toml keeps from the model is kept from other
    // files' context in every mode, whatever selected the axes.
    if cross_file_context {
        pipeline_cfg.cross_file = Some(std::sync::Arc::new(tools::ModelExclusions::new({
            let scopes = repo_scopes.clone();
            move |file: &std::path::Path| scopes.keeps_from_tools(file)
        })));
    }
    // #845: the framework versions each file's repository states, for
    // Context7. Not a scope: applied whatever selected the axes.
    pipeline_cfg.framework_versions = Some({
        let scopes = repo_scopes.clone();
        std::sync::Arc::new(move |file: &std::path::Path| scopes.framework_versions_for(file))
    });
    if let Err(e) = repo_scopes.validate(&opts.files) {
        eprintln!("error: {e}");
        return 3;
    }
    // #815: the PR's title and description, configured input like the
    // diff: an unreadable or empty file, or a failed fetch, is exit 3.
    let pr_description = match pr_description_for_run(&opts, llm_client.is_some()).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    // #800: the whole diff, built once so every model call of the run
    // carries the same bytes; after the scopes are known, so a file a
    // repository keeps from the model is kept out of it too.
    let mut whole: Option<std::sync::Arc<str>> = None;
    if !opts.no_whole_diff
        && let Some(diff) = pipeline_cfg.parsed_diff.clone()
    {
        // CodeRabbit on #806: the whole diff reads every changed file, not
        // only the reviewed ones, so every config it can consult is checked
        // first, with the reviewed files' rule (exit 3 naming the file). A
        // broken config must not fail open and send that file's hunks.
        if pipeline::whole_diff_applies(&diff, &opts.files)
            && let Some(first) = opts.files.first()
        {
            let root = pipeline::diff_root(first);
            let changed: Vec<std::path::PathBuf> = pipeline::whole_diff_paths(&diff)
                .into_iter()
                .map(|p| root.join(p))
                .collect();
            if let Err(e) = repo_scopes.validate(&changed) {
                eprintln!(
                    "error: {e} (it governs a file the whole diff would show; fix it, or pass --no-whole-diff)"
                );
                return 3;
            }
        }
        let scopes = repo_scopes.clone();
        let exclude =
            move |file: &std::path::Path, source: &str| scopes.whole_diff_excludes(file, source);
        // #928: with the related diff there is no section shared by every
        // file; `PipelineConfig::section_for` renders each file's.
        let built = if related_diff {
            related_diff_for_run(&diff, &opts.files, &exclude).map(|related| {
                pipeline_cfg.related_diff = related.map(std::sync::Arc::new);
                None
            })
        } else {
            whole_diff_for_run(&diff, &opts.files, &exclude)
        };
        match built {
            Ok(section) => whole = section,
            Err(e) => {
                eprintln!("Error: whole diff: {e}. Pass --no-whole-diff to review without it.");
                return 3;
            }
        }
    }
    if related_diff && opts.no_whole_diff && pipeline_cfg.parsed_diff.is_some() {
        eprintln!(
            "Note: --no-whole-diff outranks {}: no other file's hunks are sent.",
            pipeline::ENV_RELATED_DIFF
        );
    }
    pipeline_cfg.whole_diff = pipeline::run_section(pr_description.as_ref(), whole.as_deref());

    // Arc-wrap shared config for parallel access
    let pipeline_cfg = std::sync::Arc::new(pipeline_cfg);
    let suppress_rules = std::sync::Arc::new(suppress_rules);

    let review_start = std::time::Instant::now();

    let style = output::Style::detect(opts.no_color);
    let mode = output::resolve_output_mode(
        opts.json,
        opts.compact,
        std::io::IsTerminal::is_terminal(&std::io::stdout()),
    );
    let use_json = mode == output::OutputMode::Json;
    let use_compact = mode == output::OutputMode::Compact;
    // With a diff, findings outside it are hidden unless asked for. Computed
    // once so the sequential and parallel branches cannot disagree.
    let hide_out_of_diff = opts.diff_file.is_some() && !opts.show_out_of_diff;
    let mut all_findings = Vec::new();
    // #592: the same findings, each carrying the file it came from, for the
    // GitHub posting path. `Finding` has no path field.
    let mut all_review_findings: Vec<github_report::ReviewFinding> = Vec::new();
    let mut file_results: Vec<pipeline::FileReviewResult> = Vec::new();
    let mut had_errors = false;
    // #753: `path: reason` for every file that failed, for _meta.incomplete
    // and the PR review (fail fast: a partial review must say so).
    let mut failed_files: Vec<String> = Vec::new();
    // Shared across the sequential and parallel review paths; folded into the
    // exit status so a review whose skill axes all failed cannot exit 0.
    let skill_cells_failed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let skill_cells_total = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // One label per failed cell, so the JSON `_meta` and the PR report can
    // say which axis failed on which file, not only how many.
    let failed_cells: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    // #531 follow-up (CodeRabbit on #547): `llm_ran` is derived from
    // `FileReviewResult.usage`, and before #870 neither `--deep` path
    // recorded any. The sequential path never pushed a result at all (#481);
    // the parallel path built one with `usage: Default::default()`. So a deep
    // review -- which always calls the model through `agent_loop` -- was
    // being labelled `AST-only`, inverting the goal of the change that
    // introduced the label.
    //
    // #870 carries the agent's usage into the result, but a provider that
    // reports no usage would still read as `AST-only`, so this flag stays:
    // it records that `agent_loop` succeeded, whatever usage came back.
    //
    // Set on success, deliberately not before the call. CodeRabbit asked for
    // the latter on #547; it would invert #531 again in the other direction.
    // A failed `agent_loop` is a failed file (#810), counted in
    // `model_calls_failed` below rather than here: printing `using <model>`
    // for a run the model contributed nothing to is the same defect as
    // printing it for a run with no API key.
    let deep_llm_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Model calls off the axes that failed: single-prompt and ensemble
    // calls (#809) and `--deep` reviews (#810). With the failed axis cells,
    // what the summary line's "all model calls failed" is decided from.
    let model_calls_failed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Tokens spent by `--deep` reviews that then failed (#870). A failed file
    // pushes no result, so the run totals add this to `file_results`' usage.
    let failed_deep_usage =
        std::sync::Arc::new(std::sync::Mutex::new(llm_client::TokenUsage::default()));

    // Linter coverage discovery, scoped to whichever project the first
    // reviewed file lives in. Nothing here runs the linters -- only reports
    // what would or would not engage given current project config. Flows
    // into compact header, JSON _meta, and the human tail summary below.
    let project_root = opts
        .files
        .first()
        .map(|p| pipeline::find_project_root(p))
        .unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });
    let review_file_refs: Vec<&std::path::Path> = opts.files.iter().map(|p| p.as_path()).collect();
    let linter_hints = linter::detect_unconfigured_linters(&project_root, &review_file_refs);
    let enabled_linters: Vec<linter::LinterKind> = {
        let all_enabled = linter::detect_linters(&project_root);
        let exts: std::collections::HashSet<String> = review_file_refs
            .iter()
            .filter_map(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_lowercase)
            })
            .collect();
        all_enabled
            .into_iter()
            .filter(|k| linter_kind_is_relevant(k, &exts))
            .collect()
    };

    if use_compact {
        if let Some(header) = output::format_compact_linter_header(&enabled_linters, &linter_hints)
        {
            println!("{}", header);
        }
    } else if !use_json {
        // Human mode: one-line severity-symbol key so readers don't have to
        // infer from context. Always cheap; printed before any finding output.
        println!("{}", output::format_legend());
    }

    if !diff_matches_every_file(&opts.files, &pipeline_cfg) {
        return 3;
    }

    if opts.parallel == 1 || opts.files.len() <= 1 {
        // === SEQUENTIAL PATH ===
        // The semaphore stays (#849): a file's Context7 searches run in
        // parallel even here, and `--parallel 1` means one request at a time.
        // The model client for the axes and `--deep`, under the semaphore.
        let skill_adapter: Option<BoundedClient> = llm_client
            .as_ref()
            .map(|c| BoundedClient::new(c.clone(), &pipeline_cfg));
        let parse_cache = cache::ParseCache::new(128);
        let progress = progress::ProgressReporter::detect();

        for file_path in &opts.files {
            if !file_path.exists() {
                eprintln!("Error: File not found: {}", file_path.display());
                had_errors = true;
                failed_files.push(format!("{}: file not found", file_path.display()));
                continue;
            }

            let lang = parser::Language::from_path(file_path);

            let source = match std::fs::read_to_string(file_path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Error: Could not read {}: {}", file_path.display(), e);
                    had_errors = true;
                    failed_files.push(format!(
                        "{}: {}",
                        file_path.display(),
                        quorum::redact::for_log(&e.to_string(), 200)
                    ));
                    continue;
                }
            };

            let file_display = file_path.to_string_lossy().to_string();
            progress.start_file(&file_display);

            // #890: a file a scope keeps from the model is not sent to the
            // agent. It takes the pipeline below with no model, as a file
            // the axes are not asked about does.
            // With the stages (#938) that is a file with no lenses.
            let lenses = match (&resolved_axes, &skill_adapter) {
                (Some(ra), Some(_)) if deep_settings.staged => {
                    Some(repo_scopes.lenses_for(file_path, &source, ra))
                }
                _ => None,
            };
            let not_sent = match &lenses {
                Some(lenses) => lenses.is_empty(),
                None => {
                    opts.deep
                        && skill_adapter.is_some()
                        && repo_scopes.excludes_from_deep(file_path, &source)
                }
            };

            // Deep review: agent loop with tool calling, or the stages
            if opts.deep
                && !not_sent
                && let Some(client) = skill_adapter.as_ref()
            {
                let (outcome, hydration) = match deep_review(
                    file_path,
                    &source,
                    lang,
                    &parse_cache,
                    &pipeline_cfg,
                    &repo_scopes,
                    &deep_exclusions,
                    deep_settings,
                    lenses.unwrap_or_default(),
                    client,
                ) {
                    Ok(reviewed) => reviewed,
                    Err(e) => {
                        progress.clear_line();
                        eprintln!("Error: {e}");
                        had_errors = true;
                        failed_files.push(quorum::redact::for_log(&e.to_string(), 300));
                        continue;
                    }
                };
                match outcome.findings {
                    Ok(findings) => {
                        // #693, #838: the agent's findings are grounded,
                        // stamped and calibrated like the axes'. It builds no
                        // hydration context, so only the file itself counts.
                        let (findings, cal_suppressed) = pipeline::finish_integrated_findings(
                            findings,
                            &source,
                            hydration.as_ref(),
                            &pipeline_cfg,
                            &file_display,
                        );
                        let mut result = file_result_from_findings(
                            findings,
                            &file_display,
                            cal_suppressed,
                            outcome.usage,
                        );
                        let suppressed = settle_file_findings(
                            &mut result,
                            file_path,
                            &source,
                            lang,
                            &parse_cache,
                            hide_out_of_diff
                                .then_some(pipeline_cfg.diff_ranges.as_ref())
                                .flatten(),
                            &repo_scopes.suppress_rules_for(file_path, &suppress_rules),
                        );
                        if opts.show_suppressed {
                            for (f, rule) in &suppressed {
                                eprint!("{}", suppress::format_suppressed_finding(f, rule));
                            }
                        }
                        progress.finish_file(result.findings.len());
                        if use_compact {
                            println!(
                                "{}",
                                output::format_compact_review(&file_display, &result.findings)
                            );
                        } else if !use_json {
                            print!(
                                "{}",
                                output::format_review(&file_display, &result.findings, &style)
                            );
                        }
                        record_findings(
                            &mut all_findings,
                            &mut all_review_findings,
                            &file_display,
                            result.findings.clone(),
                        );
                        // Before #639 this path never pushed a result, so
                        // `--deep --json` on one file printed no findings.
                        file_results.push(result);
                        deep_llm_ran.store(true, std::sync::atomic::Ordering::Relaxed);
                        continue;
                    }
                    Err(e) => {
                        progress.clear_line();
                        let e = deep_review_failed(
                            file_path,
                            &e,
                            &model_calls_failed,
                            &outcome.usage,
                            &failed_deep_usage,
                        );
                        had_errors = true;
                        failed_files.push(format!("{}: {e}", file_path.display()));
                        continue;
                    }
                }
            }

            // Run pipeline: full (AST + LLM) for supported languages, LLM-only for others.
            // When skills are active, suppress the single-prompt LLM in the pipeline
            // (AST-only), then run the skill matrix executor + integrator after.
            let use_skills = resolved_axes.is_some() && skill_adapter.is_some() && lenses.is_none();
            let llm_for_pipeline: Option<&dyn LlmReviewer> =
                if use_skills || lenses.is_some() || not_sent {
                    None
                } else {
                    llm_reviewer
                };

            let review_result = if let Some(l) = lang {
                pipeline::review_source(
                    file_path,
                    &source,
                    l,
                    llm_for_pipeline,
                    &pipeline_cfg,
                    Some(&parse_cache),
                )
                .await
            } else {
                if !use_skills && lenses.is_none() && !not_sent {
                    eprintln!(
                        "Note: No AST support for {}, using LLM-only review",
                        file_path.display()
                    );
                }
                pipeline::review_file(file_path, &source, None, llm_for_pipeline, &pipeline_cfg)
                    .await
            };
            match pipeline::keep_partial(review_result) {
                Ok(mut result) => {
                    // #938: the stages in place of the axes' own requests.
                    if let (Some(lenses), Some(client), false) = (lenses, &skill_adapter, not_sent)
                    {
                        add_staged_review(
                            &mut result,
                            file_path,
                            &source,
                            lang,
                            &parse_cache,
                            &pipeline_cfg,
                            &repo_scopes,
                            &deep_exclusions,
                            deep_settings,
                            lenses,
                            client,
                        );
                    }
                    record_failed_model_calls(
                        &result,
                        &mut had_errors,
                        &mut failed_files,
                        &model_calls_failed,
                    );
                    // If skills active, run executor + integrator.
                    if use_skills
                        && let (Some(ra), Some(adapter)) = (&resolved_axes, &skill_adapter)
                    {
                        let file_str = file_path.to_string_lossy().to_string();
                        let file_sha = {
                            use sha2::{Digest, Sha256};
                            let mut h = Sha256::new();
                            h.update(source.as_bytes());
                            hex::encode(h.finalize())
                        };

                        // #632: a repo scope naming this file decides its axes.
                        let scoped = repo_scopes.skills_for(file_path);
                        let (file_skills, selection_source) = match &scoped {
                            Some(s) => (
                                s.as_slice(),
                                crate::skill_audit::AxisSelectionSource::RepoScope,
                            ),
                            None => (ra.skills.as_slice(), ra.source.clone()),
                        };

                        let _exec_span = tracing::info_span!(
                            "phase.skill_executor",
                            skills = file_skills.len(),
                            file = %file_str,
                        )
                        .entered();

                        let exec_cfg = quorum::skill_executor::SkillExecutorConfig {
                            run_id: run_id.clone(),
                            axis_selection_source: selection_source,
                            global_models: pipeline_cfg.models.clone(),
                            ensemble_pool: vec![],
                            ensemble: false,
                            max_tokens_per_review: 500_000,
                            max_calls_per_review: 50,
                            audit_writer: skill_audit_writer.clone(),
                            whole_diff: pipeline_cfg.section_for(file_path),
                            warmup: cache_warmup.clone(),
                        };
                        let mut axes_fc = if file_skills.is_empty() {
                            None
                        } else {
                            axes_context_for_file(
                                file_path,
                                &source,
                                lang,
                                &parse_cache,
                                &pipeline_cfg,
                                file_skills,
                            )
                            .await
                        };
                        let axes_context =
                            axes_fc.as_ref().and_then(pipeline::render_context_for_axes);
                        let axes_context = repo_scopes.with_notes(file_path, axes_context);
                        // Grounding accepts a symbol the model was shown here (#693).
                        let axes_hydration =
                            axes_fc.as_ref().and_then(|fc| fc.hydration_context.clone());
                        let axis_docs = axes_fc
                            .as_mut()
                            .map(|fc| std::mem::take(&mut fc.axis_docs))
                            .unwrap_or_default();
                        if let Some(fc) = axes_fc {
                            // The axes path runs review_file AST-only, so these
                            // counters would otherwise read zero for every
                            // default review (#491).
                            result.enrichment_metrics = fc.enrichment_metrics;
                            result.context_telemetry = fc.context_telemetry;
                        }
                        let files_input = vec![build_review_file(
                            &file_str,
                            file_sha,
                            &source,
                            match review_view_for(
                                std::path::Path::new(&file_str),
                                &source,
                                lang,
                                &parse_cache,
                                &pipeline_cfg,
                            ) {
                                Ok(v) => v,
                                Err(e) => {
                                    progress.clear_line();
                                    eprintln!("Error: {e}");
                                    had_errors = true;
                                    failed_files.push(quorum::redact::for_log(&e.to_string(), 300));
                                    continue;
                                }
                            },
                            axes_context,
                            axis_docs,
                        )];
                        let cell_results = quorum::skill_executor::execute_matrix(
                            file_skills,
                            &files_input,
                            adapter,
                            &exec_cfg,
                        );
                        // A scope that leaves the file with nothing to ask the
                        // model -- an empty list, or only a test-only axis on a
                        // file with no tests -- is said out loud (#632).
                        if scoped.is_some() && cell_results.is_empty() {
                            repo_scopes.note_excluded(&file_str);
                        }

                        drop(_exec_span);

                        // Surface skill-cell failures on stderr. The audit log
                        // already recorded `wrong_schema` 213 times while the
                        // axis reviewer silently emitted zero findings for two
                        // months; nothing ever read it back. A parse failure
                        // must not look like a clean file.
                        {
                            let failed = report_failed_skill_cells(&cell_results, &file_str);
                            skill_cells_failed
                                .fetch_add(failed.len(), std::sync::atomic::Ordering::Relaxed);
                            skill_cells_total.fetch_add(
                                cell_results.len(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            failed_cells.lock().unwrap().extend(failed);
                        }

                        let _int_span = tracing::info_span!(
                                "phase.integrator",
                                input_findings = cell_results.iter().map(|c| c.findings.len()).sum::<usize>(),
                                file = %file_str,
                            ).entered();

                        let tagged: Vec<quorum::skill_integrator::TaggedFinding> = cell_results
                            .iter()
                            .flat_map(|cr| {
                                cr.findings.iter().map(|f| {
                                    quorum::skill_integrator::TaggedFinding {
                                        file_path: file_str.clone(),
                                        finding: f.clone(),
                                    }
                                })
                            })
                            .collect();

                        let int_cfg = quorum::skill_integrator::IntegratorConfig {
                            run_id: run_id.clone(),
                            confidence_floor: 0.30,
                            audit_writer: integrator_audit_writer.clone(),
                        };
                        let int_output = quorum::skill_integrator::integrate(tagged, &int_cfg);

                        tracing::info!(
                            findings = int_output.findings.len(),
                            suppressed = int_output.suppressed.len(),
                            "integrator complete"
                        );

                        // Accumulate token usage from all skill cells.
                        for cr in &cell_results {
                            result.usage.prompt_tokens += cr.usage.prompt_tokens;
                            result.usage.completion_tokens += cr.usage.completion_tokens;
                            result.usage.cached_tokens += cr.usage.cached_tokens;
                        }

                        // #486, #693: review_file grounded, stamped and calibrated
                        // everything it merged itself, but these arrive afterwards.
                        // Without this they kept in_diff: None, no grounding
                        // status, and no feedback calibration.
                        let (int_findings, cal_suppressed) = pipeline::finish_integrated_findings(
                            int_output.findings,
                            &source,
                            axes_hydration.as_ref(),
                            &pipeline_cfg,
                            &file_str,
                        );
                        // Folded into the rule findings they duplicate when settled (#829).
                        result.findings.extend(int_findings);
                        result.suppressed += int_output.suppressed.len() + cal_suppressed;
                    }

                    // Every path that classified findings for this file has run.
                    let suppressed = settle_file_findings(
                        &mut result,
                        file_path,
                        &source,
                        lang,
                        &parse_cache,
                        hide_out_of_diff
                            .then_some(pipeline_cfg.diff_ranges.as_ref())
                            .flatten(),
                        &repo_scopes.suppress_rules_for(file_path, &suppress_rules),
                    );
                    if opts.show_suppressed {
                        for (f, rule) in &suppressed {
                            eprint!("{}", suppress::format_suppressed_finding(f, rule));
                        }
                    }
                    progress.finish_file(result.findings.len());
                    if use_compact {
                        println!(
                            "{}",
                            output::format_compact_review(&result.file_path, &result.findings)
                        );
                    } else if !use_json {
                        print!(
                            "{}",
                            output::format_review(&result.file_path, &result.findings, &style)
                        );
                    }
                    record_findings(
                        &mut all_findings,
                        &mut all_review_findings,
                        &result.file_path,
                        result.findings.clone(),
                    );
                    file_results.push(result);
                }
                Err(e) => {
                    progress.clear_line();
                    eprintln!("Error: Review failed for {}: {}", file_path.display(), e);
                    had_errors = true;
                    failed_files.push(format!(
                        "{}: {}",
                        file_path.display(),
                        quorum::redact::for_log(&e.to_string(), 200)
                    ));
                }
            }
        }
    } else {
        // === PARALLEL PATH ===
        let rt = tokio::runtime::Handle::current();
        let mut handles = Vec::new();

        // Arc-wrap skill infrastructure for cross-thread sharing.
        let resolved_axes_arc: Option<std::sync::Arc<ResolvedAxes>> =
            resolved_axes.map(std::sync::Arc::new);
        let skill_audit_writer_arc = skill_audit_writer;
        let integrator_audit_writer_arc = integrator_audit_writer;

        for (idx, file_path) in opts.files.iter().enumerate() {
            let file_path = file_path.clone();
            let pipeline_cfg = pipeline_cfg.clone();
            let suppress_rules = suppress_rules.clone();
            let deep = opts.deep;
            let llm_client = llm_client.clone();
            let resolved_axes = resolved_axes_arc.clone();
            let skill_audit_writer = skill_audit_writer_arc.clone();
            let integrator_audit_writer = integrator_audit_writer_arc.clone();
            let run_id = run_id.clone();
            let skill_cells_failed = skill_cells_failed.clone();
            let skill_cells_total = skill_cells_total.clone();
            let failed_cells = failed_cells.clone();
            let deep_llm_ran = deep_llm_ran.clone();
            let model_calls_failed = model_calls_failed.clone();
            let failed_deep_usage = failed_deep_usage.clone();
            let repo_scopes = repo_scopes.clone();
            let deep_exclusions = deep_exclusions.clone();
            let cache_warmup = cache_warmup.clone();

            let handle = rt.spawn_blocking(move || {
                if !file_path.exists() {
                    return (
                        idx,
                        Err(anyhow::anyhow!("File not found: {}", file_path.display())),
                    );
                }
                let source = match std::fs::read_to_string(&file_path) {
                    Ok(s) => s,
                    Err(e) => {
                        return (
                            idx,
                            Err(anyhow::anyhow!(
                                "Could not read {}: {}",
                                file_path.display(),
                                e
                            )),
                        );
                    }
                };
                let lang = parser::Language::from_path(&file_path);
                let file_display = file_path.to_string_lossy().to_string();
                let parse_cache = cache::ParseCache::new(128);

                // #890: as on the sequential path.
                let lenses = match (&resolved_axes, &llm_client) {
                    (Some(ra), Some(_)) if deep_settings.staged => {
                        Some(repo_scopes.lenses_for(&file_path, &source, ra))
                    }
                    _ => None,
                };
                let not_sent = match &lenses {
                    Some(lenses) => lenses.is_empty(),
                    None => {
                        deep
                            && llm_client.is_some()
                            && repo_scopes.excludes_from_deep(&file_path, &source)
                    }
                };

                // Deep review path
                if deep
                    && !not_sent
                    && let Some(ref client) = llm_client
                {
                    // #849: every agent turn takes a permit of the run's semaphore.
                    let client = BoundedClient::new(client.clone(), &pipeline_cfg);
                    let (outcome, hydration) = match deep_review(
                        &file_path,
                        &source,
                        lang,
                        &parse_cache,
                        &pipeline_cfg,
                        &repo_scopes,
                        &deep_exclusions,
                        deep_settings,
                        lenses.unwrap_or_default(),
                        &client,
                    ) {
                        Ok(reviewed) => reviewed,
                        Err(e) => return (idx, Err(e)),
                    };
                    match outcome.findings {
                        Ok(findings) => {
                            // #693, #838: as on the sequential path.
                            let (findings, cal_suppressed) =
                                pipeline::finish_integrated_findings(
                                    findings,
                                    &source,
                                    hydration.as_ref(),
                                    &pipeline_cfg,
                                    &file_display,
                                );
                            let mut result = file_result_from_findings(
                                findings,
                                &file_display,
                                cal_suppressed,
                                outcome.usage,
                            );
                            let suppressed = settle_file_findings(
                                &mut result,
                                &file_path,
                                &source,
                                lang,
                                &parse_cache,
                                hide_out_of_diff
                                    .then_some(pipeline_cfg.diff_ranges.as_ref())
                                    .flatten(),
                                &repo_scopes.suppress_rules_for(&file_path, &suppress_rules),
                            );
                            // See `deep_llm_ran` below.
                            deep_llm_ran.store(true, std::sync::atomic::Ordering::Relaxed);
                            return (idx, Ok((result, suppressed)));
                        }
                        Err(e) => {
                            return (
                                idx,
                                Err(deep_review_failed(
                                    &file_path,
                                    &e,
                                    &model_calls_failed,
                                    &outcome.usage,
                                    &failed_deep_usage,
                                )),
                            );
                        }
                    }
                }

                // Standard review path. When skills are active, suppress single-prompt LLM.
                let use_skills = resolved_axes.is_some() && llm_client.is_some() && lenses.is_none();
                let llm_reviewer: Option<&dyn pipeline::LlmReviewer> = if use_skills || lenses.is_some() || not_sent {
                    None
                } else {
                    llm_client.as_deref().map(|c| c as _)
                };
                // `spawn_blocking` runs on Tokio's blocking pool (separate from
                // runtime workers), so `Handle::block_on` here is sound per
                // Tokio docs. We deliberately keep the parsing/AST CPU work
                // inside the spawn_blocking shell and just bridge into the
                // now-async review fns; issue #81.
                let handle = tokio::runtime::Handle::current();
                let review_result = handle.block_on(async {
                    if let Some(l) = lang {
                        pipeline::review_source(
                            &file_path,
                            &source,
                            l,
                            llm_reviewer,
                            &pipeline_cfg,
                            Some(&parse_cache),
                        )
                        .await
                    } else {
                        pipeline::review_file(
                            &file_path,
                            &source,
                            None,
                            llm_reviewer,
                            &pipeline_cfg,
                        )
                        .await
                    }
                });

                // #809: failed model calls travel on the result, recorded
                // when the results are collected below.
                match pipeline::keep_partial(review_result) {
                    Ok(mut result) => {
                        // #938: as on the sequential path.
                        if let (Some(lenses), Some(client), false) = (lenses, &llm_client, not_sent) {
                            add_staged_review(
                                &mut result,
                                &file_path,
                                &source,
                                lang,
                                &parse_cache,
                                &pipeline_cfg,
                                &repo_scopes,
                                &deep_exclusions,
                                deep_settings,
                                lenses,
                                &BoundedClient::new(client.clone(), &pipeline_cfg),
                            );
                        }
                        // If skills active, run executor + integrator.
                        if use_skills
                            && let (Some(ra), Some(client)) = (&resolved_axes, &llm_client)
                        {
                                let file_str = file_path.to_string_lossy().to_string();
                                let file_sha = {
                                    use sha2::{Sha256, Digest};
                                    let mut h = Sha256::new();
                                    h.update(source.as_bytes());
                                    hex::encode(h.finalize())
                                };

                                // #632: a repo scope naming this file decides its axes.
                                let scoped = repo_scopes.skills_for(&file_path);
                                let (file_skills, selection_source) = match &scoped {
                                    Some(s) => (
                                        s.as_slice(),
                                        crate::skill_audit::AxisSelectionSource::RepoScope,
                                    ),
                                    None => (ra.skills.as_slice(), ra.source.clone()),
                                };

                                let _exec_span = tracing::info_span!(
                                    "phase.skill_executor",
                                    skills = file_skills.len(),
                                    file = %file_str,
                                ).entered();

                                let adapter = BoundedClient::new(client.clone(), &pipeline_cfg);
                                let exec_cfg = quorum::skill_executor::SkillExecutorConfig {
                                    run_id: run_id.clone(),
                                    axis_selection_source: selection_source,
                                    global_models: pipeline_cfg.models.clone(),
                                    ensemble_pool: vec![],
                                    ensemble: false,
                                    max_tokens_per_review: 500_000,
                                    max_calls_per_review: 50,
                                    audit_writer: skill_audit_writer.clone(),
                                    whole_diff: pipeline_cfg.section_for(&file_path),
                                    warmup: cache_warmup.clone(),
                                };
                                let mut axes_fc = if file_skills.is_empty() {
 None
 } else {
 handle.block_on(axes_context_for_file(
                                    &file_path,
                                    &source,
                                    lang,
                                    &parse_cache,
                                    &pipeline_cfg,
                                    file_skills,
                                ))
 };
                                let axes_context =
                                    axes_fc.as_ref().and_then(pipeline::render_context_for_axes);
                                let axes_context = repo_scopes.with_notes(&file_path, axes_context);
                                let axes_hydration =
                                    axes_fc.as_ref().and_then(|fc| fc.hydration_context.clone());
                        let axis_docs = axes_fc
                            .as_mut()
                            .map(|fc| std::mem::take(&mut fc.axis_docs))
                            .unwrap_or_default();
                                if let Some(fc) = axes_fc {
                                    result.enrichment_metrics = fc.enrichment_metrics;
                                    result.context_telemetry = fc.context_telemetry;
                                }
                                let files_input = vec![build_review_file(
                            &file_str,
                            file_sha,
                            &source,
                            match review_view_for(
                                std::path::Path::new(&file_str),
                                &source,
                                lang,
                                &parse_cache,
                                &pipeline_cfg,
                            ) {
                                Ok(v) => v,
                                Err(e) => return (idx, Err(e)),
                            },
                            axes_context,
                            axis_docs,
                        )];
                                let cell_results = quorum::skill_executor::execute_matrix(
                                    file_skills, &files_input, &adapter, &exec_cfg,
                                );
                                // A scope that leaves the file with nothing
                                // to ask the model -- an empty list, or only
                                // a test-only axis on a file with no tests --
                                // is said out loud (#632).
                                if scoped.is_some() && cell_results.is_empty() {
                                    repo_scopes.note_excluded(&file_str);
                                }

                                drop(_exec_span);

                                {
                            let failed = report_failed_skill_cells(&cell_results, &file_str);
                            skill_cells_failed
                                .fetch_add(failed.len(), std::sync::atomic::Ordering::Relaxed);
                            skill_cells_total.fetch_add(
                                cell_results.len(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            failed_cells.lock().unwrap().extend(failed);
                        }

                                let _int_span = tracing::info_span!(
                                    "phase.integrator",
                                    input_findings = cell_results.iter().map(|c| c.findings.len()).sum::<usize>(),
                                    file = %file_str,
                                ).entered();

                                let tagged: Vec<quorum::skill_integrator::TaggedFinding> = cell_results
                                    .iter()
                                    .flat_map(|cr| {
                                        cr.findings.iter().map(|f| quorum::skill_integrator::TaggedFinding {
                                            file_path: file_str.clone(),
                                            finding: f.clone(),
                                        })
                                    })
                                    .collect();

                                let int_cfg = quorum::skill_integrator::IntegratorConfig {
                                    run_id: run_id.clone(),
                                    confidence_floor: 0.30,
                                    audit_writer: integrator_audit_writer.clone(),
                                };
                                let int_output = quorum::skill_integrator::integrate(tagged, &int_cfg);

                                tracing::info!(
                                    findings = int_output.findings.len(),
                                    suppressed = int_output.suppressed.len(),
                                    "integrator complete"
                                );

                                // Accumulate token usage from all skill cells.
                                for cr in &cell_results {
                                    result.usage.prompt_tokens += cr.usage.prompt_tokens;
                                    result.usage.completion_tokens += cr.usage.completion_tokens;
                                    result.usage.cached_tokens += cr.usage.cached_tokens;
                                }

                                // #486, #693: as on the sequential path.
                                let (int_findings, cal_suppressed) =
                                    pipeline::finish_integrated_findings(
                                        int_output.findings,
                                        &source,
                                        axes_hydration.as_ref(),
                                        &pipeline_cfg,
                                        &file_str,
                                    );
                                // Folded into the rule findings they duplicate when settled (#829).
                                result.findings.extend(int_findings);
                                result.suppressed += int_output.suppressed.len() + cal_suppressed;
                        }

                        // Every path that classified findings for this file has run.
                        let suppressed = settle_file_findings(
                            &mut result,
                            &file_path,
                            &source,
                            lang,
                            &parse_cache,
                            hide_out_of_diff
                                .then_some(pipeline_cfg.diff_ranges.as_ref())
                                .flatten(),
                            &repo_scopes.suppress_rules_for(&file_path, &suppress_rules),
                        );
                        (idx, Ok((result, suppressed)))
                    }
                    Err(e) => (idx, Err(e)),
                }
            });
            handles.push((idx, handle));
        }

        // Collect results in file order
        type ParResult = (
            pipeline::FileReviewResult,
            Vec<(crate::finding::Finding, suppress::SuppressionRule)>,
        );
        let mut indexed_results: Vec<Option<ParResult>> = vec![None; opts.files.len()];
        for (task_idx, handle) in handles {
            match handle.await {
                Ok((idx, Ok(result))) => {
                    indexed_results[idx] = Some(result);
                }
                Ok((idx, Err(e))) => {
                    eprintln!(
                        "Error: Review failed for {}: {}",
                        opts.files[idx].display(),
                        e
                    );
                    had_errors = true;
                    failed_files.push(format!(
                        "{}: {}",
                        opts.files[idx].display(),
                        quorum::redact::for_log(&e.to_string(), 200)
                    ));
                }
                Err(e) => {
                    eprintln!("Error: Task panicked: {}", e);
                    had_errors = true;
                    failed_files.push(format!(
                        "{}: review task panicked: {e}",
                        opts.files[task_idx].display()
                    ));
                }
            }
        }

        // Output in file order (sequential -- no interleaving)
        for (result, suppressed_findings) in indexed_results.into_iter().flatten() {
            record_failed_model_calls(
                &result,
                &mut had_errors,
                &mut failed_files,
                &model_calls_failed,
            );
            if !suppressed_findings.is_empty() {
                eprintln!(
                    "Suppressed {} finding(s) in {}",
                    suppressed_findings.len(),
                    result.file_path
                );
            }
            if opts.show_suppressed {
                for (f, rule) in &suppressed_findings {
                    eprint!("{}", suppress::format_suppressed_finding(f, rule));
                }
            }
            if use_compact {
                println!(
                    "{}",
                    output::format_compact_review(&result.file_path, &result.findings)
                );
            } else if !use_json {
                print!(
                    "{}",
                    output::format_review(&result.file_path, &result.findings, &style)
                );
            }
            record_findings(
                &mut all_findings,
                &mut all_review_findings,
                &result.file_path,
                result.findings.clone(),
            );
            file_results.push(result);
        }

        if opts.parallel > 1 && file_results.len() > 1 {
            tracing::debug!(
                files = file_results.len(),
                parallel = opts.parallel,
                "parallel review complete"
            );
        }
    }

    let review_duration = review_start.elapsed();
    if let Some(note) = deep_tools_withheld_note(&deep_exclusions) {
        eprintln!("{note}");
    }
    let context_skipped = pipeline_cfg
        .cross_file
        .as_ref()
        .map_or(0, |x| x.context_skipped());
    if context_skipped > 0 {
        eprintln!(
            "Note: .quorum/review.toml keeps some files from the model, so cross-file context did not search {context_skipped} file(s)."
        );
    }
    // #891: a config the agent's tools met that startup validation did not
    // (no reviewed file is under it). Its files were kept from the model;
    // the config is still broken, so the run says which and exits 3.
    for e in repo_scopes.tool_config_errors() {
        let e = quorum::redact::for_log(&e, 300);
        eprintln!(
            "Error: {e} (met by the deep agent's tools; the files it governs were kept from the model)"
        );
        had_errors = true;
        failed_files.push(e);
    }
    let review_incomplete = quorum::finding::ReviewIncomplete {
        axes_failed: skill_cells_failed.load(std::sync::atomic::Ordering::Relaxed),
        axes_total: skill_cells_total.load(std::sync::atomic::Ordering::Relaxed),
        cells: {
            // Workers push in completion order; sort so re-runs are diffable.
            let mut cells = failed_cells.lock().unwrap().clone();
            cells.sort();
            cells
        },
        scope_excluded: repo_scopes.excluded(),
        files_failed: failed_files.clone(),
        // #801: a failed judge call is a failed part of the review, named
        // and announced like a failed axis cell, and floored to exit 3.
        judge_failed: {
            let mut judge_failed: Vec<String> = file_results
                .iter()
                .flat_map(|r| report_failed_judge_calls(&r.judge_metrics, &r.file_path))
                .collect();
            judge_failed.sort();
            judge_failed
        },
    };

    // What the run's model calls spent, as the provider reported it: every
    // file result, plus the `--deep` files that failed after their turns
    // were billed (#870). The summary line and the review log both read
    // this, so the two cannot disagree (#875 review).
    let run_usage = {
        let mut total = failed_deep_usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for r in &file_results {
            total.accumulate(&r.usage);
        }
        total
    };

    // Aggregated end-of-run summary (one line, always printed to stderr).
    {
        let total_suppressed: usize = file_results.iter().map(|r| r.suppressed).sum();
        let total_findings = all_findings.len();
        // Name the model, but only when one was actually called.
        //
        // A stale `QUORUM_MODEL` export silently downgraded a real review and
        // the only way to notice was grepping a shell config: nothing in the
        // output said which model ran. PR comments have always carried it; the
        // CLI did not.
        //
        // #531: the first version of this named `pipeline_cfg.models` whether
        // or not a request was made, so `env -u QUORUM_API_KEY quorum review`
        // reported `in 0.1s using gpt-5.6` -- what would have run, printed as
        // what did. Token usage is the honest signal: it is evidence of
        // execution rather than of configuration.
        let llm_ran = deep_llm_ran.load(std::sync::atomic::Ordering::Relaxed)
            || file_results
                .iter()
                .any(|r| r.usage.prompt_tokens > 0 || r.usage.completion_tokens > 0);
        // Every failed model call, on every path: axis cells (#761),
        // single-prompt and ensemble calls, `--deep` reviews (#809, #810).
        let any_model_call_failed = review_incomplete.axes_failed
            + model_calls_failed.load(std::sync::atomic::Ordering::Relaxed)
            > 0;
        let engine_label = if !llm_ran && any_model_call_failed {
            // Every model call failed. "AST-only" would read as a review
            // that was configured without a model.
            "with all model calls failed".to_string()
        } else if !llm_ran {
            "AST-only".to_string()
        } else if pipeline_cfg.models.len() > 1 {
            format!("using {}", pipeline_cfg.models.join(","))
        } else {
            format!(
                "using {}",
                pipeline_cfg
                    .models
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "none".to_string())
            )
        };
        let withheld_no_judge: u32 = file_results
            .iter()
            .map(|r| r.judge_metrics.withheld_no_judge)
            .sum();
        let withheld_judge_failed: u32 = file_results
            .iter()
            .map(|r| r.judge_metrics.withheld_judge_failed)
            .sum();
        let hidden_out_of_diff: usize = file_results
            .iter()
            .map(|r| r.hidden_out_of_diff.len())
            .sum();
        // #632: a scope with `axes = []` keeps a file from the model. Say so,
        // or an excluded file reads as a clean one.
        let scope_excluded_n = repo_scopes.excluded().len();
        eprintln!(
            "Reviewed {} file(s) in {:.1}s {}: {} finding(s){}{}{}{}{}{}{}{}",
            file_results.len(),
            review_duration.as_secs_f64(),
            engine_label,
            total_findings,
            if total_suppressed > 0 {
                format!(", {} suppressed", total_suppressed)
            } else {
                String::new()
            },
            if withheld_no_judge > 0 && pipeline_cfg.judge_enabled {
                // The judge was on and still did not see these: files a
                // repo scope keeps from the model, or no judge client.
                format!(", {withheld_no_judge} speculative withheld (not judged)")
            } else if withheld_no_judge > 0 {
                format!(
                    ", {withheld_no_judge} speculative withheld (run with --judge to evaluate them)"
                )
            } else {
                String::new()
            },
            // #533: a judge that ran and returned nothing is a different state
            // from no judge at all, and needs different advice -- this user
            // already passed --judge. Telling them to pass it again is the
            // same failure as a scanner that could not run reporting an empty
            // file.
            if withheld_judge_failed > 0 {
                format!(
                    ", {withheld_judge_failed} speculative withheld (the judge ran but returned no verdict for them)"
                )
            } else {
                String::new()
            },
            if hidden_out_of_diff > 0 {
                format!(
                    ", {hidden_out_of_diff} outside the diff hidden (run with --show-out-of-diff to see them)"
                )
            } else {
                String::new()
            },
            if scope_excluded_n > 0 {
                format!(", {scope_excluded_n} file(s) not sent to the model by .quorum/review.toml")
            } else {
                String::new()
            },
            if review_incomplete.axes_failed > 0 {
                format!(
                    ", {} of {} skill axes failed (review incomplete)",
                    review_incomplete.axes_failed, review_incomplete.axes_total
                )
            } else {
                String::new()
            },
            if review_incomplete.judge_failed.is_empty() {
                String::new()
            } else {
                format!(
                    ", {} judge call(s) failed (review incomplete)",
                    review_incomplete.judge_failed.len()
                )
            },
            {
                // Provider prompt-cache hits, so a layout that is meant to
                // produce them can be seen to. A proxy response-cache replay
                // echoes the original usage, so measure with --no-cache.
                let cached = run_usage.cached_tokens;
                if cached > 0 {
                    format!(", {cached} prompt tokens reported cached by the provider")
                } else {
                    String::new()
                }
            }
        );
    }

    // Record telemetry (best-effort, don't fail the review). Reuses the
    // outer-scope `qhome` resolved via quorum_dir() so review/telemetry/
    // reviews_jsonl all live in the same dir.
    {
        let telem_store = telemetry::TelemetryStore::with_storage(storage_handle.clone());
        let mut finding_counts = std::collections::HashMap::new();
        for f in &all_findings {
            let sev = format!("{:?}", f.severity).to_lowercase();
            *finding_counts.entry(sev).or_insert(0usize) += 1;
        }
        let total_tokens_in = run_usage.prompt_tokens;
        let total_tokens_out = run_usage.completion_tokens;
        let total_tokens_cache_read = run_usage.cached_tokens;
        let telem_entry = telemetry::TelemetryEntry {
            ts: chrono::Utc::now(),
            files: opts
                .files
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            findings: finding_counts,
            model: pipeline_cfg.models.first().cloned().unwrap_or_default(),
            tokens_in: total_tokens_in,
            tokens_out: total_tokens_out,
            duration_ms: review_duration.as_millis() as u64,
            suppressed: file_results.iter().map(|r| r.suppressed).sum(),
            // #843: the v1 names are kept for stored rows; each counter took
            // over the closest v1 meaning: resolved -> searches that put docs
            // in the prompt, resolve_failed -> searches with no docs (404 or
            // nothing within budget), query_failed -> failed searches.
            context7_resolved: file_results
                .iter()
                .map(|r| r.enrichment_metrics.searches_with_docs)
                .sum(),
            context7_resolve_failed: file_results
                .iter()
                .map(|r| r.enrichment_metrics.searches_without_docs)
                .sum(),
            context7_query_failed: file_results
                .iter()
                .map(|r| r.enrichment_metrics.searches_failed)
                .sum(),
            context7_skipped_popular: file_results
                .iter()
                .map(|r| r.enrichment_metrics.skipped_popular)
                .sum(),
            // #123 Layer 1 (Task 10): adoption telemetry for the FpKind
            // taxonomy. Computed over the loaded feedback store (same one
            // pipeline_cfg.feedback was built from). None when no FP
            // entries exist — utilization is undefined, not zero.
            fp_kind_utilization_rate: feedback::compute_fp_kind_utilization_rate(
                &pipeline_cfg.feedback,
            ),
            judge_calls: file_results.iter().map(|r| r.judge_metrics.calls).sum(),
            judge_approved: file_results.iter().map(|r| r.judge_metrics.approved).sum(),
            judge_rejected: file_results.iter().map(|r| r.judge_metrics.rejected).sum(),
            judge_uncertain: file_results.iter().map(|r| r.judge_metrics.uncertain).sum(),
            judge_skipped: file_results.iter().map(|r| r.judge_metrics.skipped).sum(),
            judge_cache_hits: file_results
                .iter()
                .map(|r| r.judge_metrics.cache_hits)
                .sum(),
            judge_latency_ms: file_results
                .iter()
                .map(|r| r.judge_metrics.latency_ms)
                .sum(),
            context7_sections_off_library: file_results
                .iter()
                .map(|r| r.enrichment_metrics.sections_off_library)
                .sum(),
        };
        if let Err(e) = telem_store.record(&telem_entry) {
            tracing::warn!("Failed to record telemetry: {e}");
        }

        // Per-review record for dimensional stats (by-repo, by-caller, rolling).
        let review_log = review_log::ReviewLog::with_storage(storage_handle.clone());
        let first_file = opts.files.first().map(|p| p.as_path());
        let repo = first_file.and_then(review_log::detect_repo);
        let invoked_from = review_log::detect_invoked_from(opts.caller.as_deref());
        let sev_iter = all_findings.iter().map(|f| &f.severity);
        // Merge per-file context telemetry into a single review-level
        // record. Counts/durations are summed; thresholds/flags take the
        // last populated value (all files share the same injector config,
        // so they're identical in practice); ID lists are concatenated.
        // When no file reported telemetry, default to semantic zeros
        // (injector_available=false).
        let mut context_telem = review_log::ContextTelemetry::default();
        let mut any_telem = false;
        for r in &file_results {
            if let Some(t) = &r.context_telemetry {
                any_telem = true;
                context_telem.auto_inject_enabled = t.auto_inject_enabled;
                context_telem.injector_available = t.injector_available;
                context_telem.retrieved_chunk_count = context_telem
                    .retrieved_chunk_count
                    .saturating_add(t.retrieved_chunk_count);
                context_telem.injected_chunk_count = context_telem
                    .injected_chunk_count
                    .saturating_add(t.injected_chunk_count);
                context_telem.injected_tokens = context_telem
                    .injected_tokens
                    .saturating_add(t.injected_tokens);
                context_telem.below_threshold_count = context_telem
                    .below_threshold_count
                    .saturating_add(t.below_threshold_count);
                context_telem.adaptive_threshold_applied =
                    context_telem.adaptive_threshold_applied || t.adaptive_threshold_applied;
                context_telem.effective_prose_threshold = t.effective_prose_threshold;
                context_telem
                    .injected_chunk_ids
                    .extend(t.injected_chunk_ids.iter().cloned());
                for s in &t.injected_sources {
                    if !context_telem.injected_sources.iter().any(|x| x == s) {
                        context_telem.injected_sources.push(s.clone());
                    }
                }
                context_telem.precedence_entries = context_telem
                    .precedence_entries
                    .saturating_add(t.precedence_entries);
                context_telem.render_duration_ms = context_telem
                    .render_duration_ms
                    .saturating_add(t.render_duration_ms);
                context_telem
                    .retrieved_by_leg
                    .saturating_add(&t.retrieved_by_leg);
                context_telem
                    .injected_by_leg
                    .saturating_add(&t.injected_by_leg);
                context_telem.nan_scores_dropped = context_telem
                    .nan_scores_dropped
                    .saturating_add(t.nan_scores_dropped);
                context_telem.suppressed_by_floor = context_telem
                    .suppressed_by_floor
                    .saturating_add(t.suppressed_by_floor);
                context_telem.suppressed_by_calibrator = context_telem
                    .suppressed_by_calibrator
                    .saturating_add(t.suppressed_by_calibrator);
                if context_telem.rerank_score_min.is_none() {
                    context_telem.rerank_score_min = t.rerank_score_min;
                }
                if context_telem.rerank_score_p10.is_none() {
                    context_telem.rerank_score_p10 = t.rerank_score_p10;
                }
                if context_telem.rerank_score_median.is_none() {
                    context_telem.rerank_score_median = t.rerank_score_median;
                }
                if context_telem.rerank_score_p90.is_none() {
                    context_telem.rerank_score_p90 = t.rerank_score_p90;
                }
                // Keep the first non-None hash; if any file rendered a
                // block, we have a representative hash. When multiple
                // files inject, they're distinct blocks — we expose the
                // first one as a sample.
                if context_telem.rendered_prompt_hash.is_none() && t.rendered_prompt_hash.is_some()
                {
                    context_telem.rendered_prompt_hash = t.rendered_prompt_hash.clone();
                }
            }
        }
        if !any_telem {
            context_telem = review_log::ContextTelemetry::default();
        }

        let finding_meta: Vec<review_log::FindingMeta> = file_results
            .iter()
            .flat_map(|fr| {
                // Hidden findings are recorded too: a verdict on one must
                // still resolve to its id, or the hidden set can never be
                // labelled and its precision never measured.
                fr.findings
                    .iter()
                    .chain(fr.hidden_out_of_diff.iter())
                    .flat_map(|f| {
                        // #829: an axis finding folded into this rule finding
                        // is recorded under its own id and title, and lends
                        // its axis to the merged finding's row, so a verdict
                        // on the merged finding reaches the rule and the axis.
                        let axis = f.folded.first();
                        let merged = review_log::FindingMeta {
                            skill_name: f
                                .originating_skill
                                .clone()
                                .or_else(|| axis.and_then(|a| a.originating_skill.clone())),
                            skill_version: f
                                .skill_version
                                .clone()
                                .or_else(|| axis.and_then(|a| a.skill_version.clone())),
                            manifest_sha256: f
                                .manifest_sha256
                                .clone()
                                .or_else(|| axis.and_then(|a| a.manifest_sha256.clone())),
                            ..finding_meta_for(f, &fr.file_path)
                        };
                        std::iter::once(merged)
                            .chain(f.folded.iter().map(|a| finding_meta_for(a, &fr.file_path)))
                    })
                    .collect::<Vec<_>>()
            })
            .collect();

        let record = review_log::ReviewRecord {
            run_id: run_id.clone(),
            timestamp: chrono::Utc::now(),
            quorum_version: env!("CARGO_PKG_VERSION").to_string(),
            repo,
            invoked_from,
            model: pipeline_cfg.models.first().cloned().unwrap_or_default(),
            files_reviewed: opts.files.len() as u32,
            lines_added: None, // diff instrumentation: future work
            lines_removed: None,
            findings_by_severity: review_log::SeverityCounts::from_severities(sev_iter),
            suppressed_by_rule: std::collections::HashMap::new(), // per-rule breakdown: future work
            tokens_in: total_tokens_in,
            tokens_out: total_tokens_out,
            tokens_cache_read: total_tokens_cache_read,
            duration_ms: review_duration.as_millis() as u64,
            flags: review_log::Flags {
                deep: opts.deep,
                parallel_n: opts.parallel as u32,
                ensemble: opts.ensemble,
            },
            mode: if opts.mode == crate::review_mode::ReviewMode::Code {
                None
            } else {
                Some(opts.mode.as_str().to_string())
            },
            context: context_telem,
            finding_ids: quorum::finding::collect_finding_ids(&all_findings),
        };
        if let Err(e) = review_log.record_with_meta(&record, &finding_meta) {
            eprintln!("Warning: failed to write review log: {}", e);
        }

        // Read the severity ledger back. `reviews.jsonl` recorded the 0.28.0
        // collapse (1.17 -> 0.014 crit+high per file) for two months and nothing
        // ever queried it, because querying required a suspicion the tool's own
        // "success" output actively discouraged. Checking here costs one bounded
        // read and makes systemic silence loud on the next review rather than
        // whenever someone thinks to look.
        const REGRESSION_LOOKBACK: usize = 500;
        match review_log.load_recent(REGRESSION_LOOKBACK) {
            Ok(recent) => {
                let by_version = dimensions::group_by_version(&recent);
                if let Some(reg) = dimensions::detect_severity_regression(
                    &by_version,
                    dimensions::DEFAULT_REGRESSION_RATIO,
                    dimensions::DEFAULT_REGRESSION_MIN_FILES,
                ) {
                    eprint!("{}", stats::format_severity_regression(&reg));
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "severity-regression check skipped");
            }
        }
    }

    // A failed file exits 3 through `floor_incomplete` below, after the
    // output and the PR post, so a run where every file failed still tells the
    // PR (codex on #753); an early return here used to skip the post.

    if use_json {
        match output::format_json_grouped_with_meta(
            &file_results,
            &enabled_linters,
            &linter_hints,
            Some(&review_incomplete),
        ) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("Error: JSON serialization failed: {}", e);
                return 3;
            }
        }
    } else if !use_compact {
        // Human mode: surface coverage gaps on stderr after the summary line.
        for line in output::format_hints_human(&linter_hints) {
            eprintln!("{}", line);
        }
    }

    // A review whose skill axes failed is not clean, even with no findings:
    // that combination is exactly what hid the parser regression for two
    // months. Applied before the GitHub branch too, which used to return the
    // unfloored code.
    //
    // #753 / #761, fail fast: a file that failed to review, or any axis cell
    // that failed, is a tool error whatever the other files found. A failed
    // axis used to floor at 1, the same code as "warnings found", so a run
    // whose model calls mostly failed (a spent budget) read as a normal
    // review. Tolerance for transient failures belongs in an explicit retry,
    // not a softer exit code.
    //
    // #801: a failed judge call too. Its findings keep their pre-judge
    // disposition, which is not the review `--judge` asked for.
    let floor_incomplete = |code: i32| {
        if had_errors
            || review_incomplete.axes_failed > 0
            || !review_incomplete.judge_failed.is_empty()
        {
            3
        } else {
            code
        }
    };

    // #811: `--github-pr` asked for a post, so a post that fails, at any
    // step, is exit 3 with the reason, whatever the review found. It used
    // to keep the review's own code, so a clean review whose post never
    // happened exited 0 and a merge gate could not tell. The review's
    // output has already been written above.
    if let Some(pr_number) = opts.github_pr {
        let review_exit = floor_incomplete(output::compute_exit_code(&all_findings));
        let ctx = match github_report::resolve_github_context(
            opts.github_token.as_deref(),
            opts.github_repo.as_deref(),
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "Error: GitHub post failed: {} (exit 3; the review alone exits {})",
                    e, review_exit
                );
                return 3;
            }
        };

        // #775: the same base and client as `report`. A rejected
        // QUORUM_GITHUB_API_BASE posts nothing and is exit 3 (#811), like
        // every other failure in this branch; the error names the variable.
        let api_base = match github_api_base_from_env() {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "Error: GitHub post failed: {} (exit 3; the review alone exits {})",
                    e, review_exit
                );
                return 3;
            }
        };
        let client = match github_api_client() {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "Error: GitHub post failed: {} (exit 3; the review alone exits {})",
                    e, review_exit
                );
                return 3;
            }
        };

        let diff_text = if let Some(ref diff_path) = opts.diff_file {
            match std::fs::read_to_string(diff_path) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!(
                        "Error: GitHub post failed: cannot read diff file: {} (exit 3; the review alone exits {})",
                        e, review_exit
                    );
                    return 3;
                }
            }
        } else {
            match github_report::fetch_pr_diff(
                &client,
                &ctx.owner,
                &ctx.repo,
                pr_number,
                &ctx.token,
                api_base.as_deref(),
            )
            .await
            {
                Ok(d) => d,
                Err(e) => {
                    eprintln!(
                        "Error: GitHub post failed: cannot fetch PR diff: {} (exit 3; the review alone exits {})",
                        e, review_exit
                    );
                    return 3;
                }
            }
        };

        let commit_sha = match github_report::fetch_pr_head_sha(
            &client,
            &ctx.owner,
            &ctx.repo,
            pr_number,
            &ctx.token,
            api_base.as_deref(),
        )
        .await
        {
            Ok(sha) => sha,
            Err(e) => {
                eprintln!(
                    "Error: GitHub post failed: cannot fetch PR head SHA: {} (exit 3; the review alone exits {})",
                    e, review_exit
                );
                return 3;
            }
        };
        // #910: skipped on purpose, so the review's own code stands.
        if let Some(notice) = stale_head_notice(pr_number, opts.head_sha.as_deref(), &commit_sha) {
            eprintln!("{notice}");
            return review_exit;
        }

        let run_id = ulid::Ulid::generate().to_string();
        let version = env!("CARGO_PKG_VERSION").to_string();

        let req = github_report::PostReviewRequest {
            owner: ctx.owner,
            repo: ctx.repo,
            pr_number,
            token: ctx.token,
            findings: all_review_findings.clone(),
            diff_text,
            version,
            run_id,
            commit_sha,
            incomplete: Some(review_incomplete.clone()).filter(|i| i.reportable()),
            api_base_url: api_base,
            bot_login: ctx.bot_login,
            max_inline: opts.max_inline,
        };

        return post_to_pr(&client, &req, review_exit).await;
    }

    floor_incomplete(output::compute_exit_code(&all_findings))
}

/// #910: why this run posts nothing, when the findings are for a commit
/// (`--head-sha`) that is no longer the PR's head. The CI report job runs
/// after the analysis, and a push in between used to put the old commit's
/// findings on the new one. `None` (post) without the flag.
fn stale_head_notice(pr_number: u64, analysed: Option<&str>, current: &str) -> Option<String> {
    let analysed = analysed.filter(|a| *a != current)?;
    Some(format!(
        "Not posting: PR #{pr_number}'s head is now {current}, and these findings are for {analysed}. A review of the new head has to come from its own run."
    ))
}

/// #916: the same skip as [`stale_head_notice`], for a head that moved
/// while the post waited on a rate limit.
fn head_moved_notice(req: &github_report::PostReviewRequest, now: &str) -> String {
    format!(
        "Not posting: PR #{}'s head moved to {now} while waiting on GitHub's rate limit, and these findings are for {}. A review of the new head has to come from its own run.",
        req.pr_number, req.commit_sha
    )
}

/// Post the review to the PR and return the run's exit code. A PR diff that
/// does not parse (#769) posts nothing and is exit 3, floored like a failed
/// file (#753/#761): no comment position read from it could be trusted.
/// Any other post failure is exit 3 too (#811): the post was asked for.
async fn post_to_pr(
    client: &reqwest::Client,
    req: &github_report::PostReviewRequest,
    review_exit: i32,
) -> i32 {
    eprint!(
        "Posting {} findings to PR #{}...",
        req.findings.len(),
        req.pr_number
    );
    match github_report::post_review(client, req).await {
        Ok(result) => {
            if let Some(dismissed) = result.dismissed_previous {
                eprint!(" dismissed review {}...", dismissed);
            }
            eprintln!(" done ({})", result.counts());
            review_exit
        }
        // #910: skipped on purpose, so the review's own code stands.
        Err(github_report::GitHubReportError::HeadMoved { now }) => {
            eprintln!("{}", head_moved_notice(req, &now));
            review_exit
        }
        Err(github_report::GitHubReportError::MalformedDiff(e)) => {
            eprintln!(
                "\nError: GitHub post failed, nothing posted: the PR diff is unusable: {}",
                redact::for_log(&e.to_string(), 2048)
            );
            3
        }
        Err(e) => {
            eprintln!(
                "\nError: GitHub post failed: {} (exit 3; the review alone exits {})",
                e, review_exit
            );
            3
        }
    }
}

/// Relevance gate: a detected linter is only worth surfacing in this review's
/// status when its language is present in `exts`. Avoids dragging clippy into
/// a review of only Python files just because Cargo.toml exists at the root.
fn linter_kind_is_relevant(
    kind: &linter::LinterKind,
    exts: &std::collections::HashSet<String>,
) -> bool {
    use linter::LinterKind::*;
    match kind {
        Ruff => exts.contains("py"),
        Clippy => exts.contains("rs"),
        Eslint => ["ts", "tsx", "js", "jsx", "mjs", "cjs"]
            .iter()
            .any(|e| exts.contains(*e)),
        Yamllint => exts.contains("yaml") || exts.contains("yml"),
        Shellcheck => ["sh", "bash", "zsh", "bats"]
            .iter()
            .any(|e| exts.contains(*e)),
        Hadolint => exts.iter().any(|e| e == "dockerfile") || exts.contains(""),
        Tflint => exts.contains("tf") || exts.contains("tfvars"),
        Golangcilint => exts.contains("go"),
    }
}

async fn run_daemon(opts: cli::DaemonOpts) -> anyhow::Result<()> {
    use tokio::sync::mpsc;

    let watch_dir = opts
        .watch_dir
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));

    eprintln!("quorum daemon starting");
    eprintln!("  Port: {}", opts.port);
    eprintln!("  Watching: {}", watch_dir.display());
    eprintln!("  Cache capacity: {}", opts.cache_size);

    let state = http_server::create_daemon_state(opts.cache_size)?;

    // Start file watcher
    let (tx, rx) = mpsc::unbounded_channel();
    let _watcher = daemon::start_watcher(&watch_dir, tx).ok();
    let cache_for_watcher = state.parse_cache.clone();
    tokio::spawn(async move {
        daemon::run_event_loop(rx, cache_for_watcher).await;
    });

    // Build HTTP server
    let app = http_server::build_router(state.clone());
    let addr = format!("127.0.0.1:{}", opts.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    eprintln!("  Listening on http://{}", addr);
    eprintln!("  Ready. Press Ctrl+C to stop.");

    // Serve until Ctrl+C
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;

    let stats = state.parse_cache.stats();
    eprintln!(
        "Daemon stopped. Cache: {} hits, {} misses, {:.0}% hit rate",
        stats.hits,
        stats.misses,
        stats.hit_rate() * 100.0
    );
    Ok(())
}

/// #792: every review flag the user set that `--daemon` would not honour.
///
/// The daemon reviews with its own process-level configuration; the client
/// sends it only the file, `--model`, `--complexity-threshold` and the diff.
/// A flag outside that set used to be dropped without a word (`--judge` ran
/// no judge), so `run_review` refuses the run when this is non-empty.
///
/// The destructuring below is exhaustive on purpose: do not add `..`. A new
/// `ReviewOpts` field then fails to compile here until it is classified as
/// honoured by the daemon path or refused.
fn daemon_ignored_flags(opts: &cli::ReviewOpts) -> Vec<&'static str> {
    let cli::ReviewOpts {
        // Honoured: read by `run_review_via_daemon` or sent to the daemon.
        files: _,
        json: _,
        no_color: _,
        daemon: _,
        daemon_port: _,
        model: _,
        complexity_threshold: _,
        diff_file: _,
        show_out_of_diff: _,
        // The daemon never sends the whole diff (#800; stderr says so), so
        // turning it off is honoured as it stands.
        no_whole_diff: _,
        // Refused: the daemon path does not read them.
        // #815: the daemon builds its prompts itself and sends no PR
        // description.
        pr_description_file,
        ensemble,
        reasoning_effort,
        deep,
        deep_single_pass,
        deep_tool_calls,
        compact,
        show_suppressed,
        framework,
        skip_context7,
        parallel,
        // The review runs in the daemon process, so the client's trace file
        // would get none of the pipeline's spans.
        trace,
        fast,
        caller,
        mode,
        axes,
        // The daemon shares one LLM client, so cache bypass is a
        // process-level setting (QUORUM_BYPASS_PROXY_CACHE at daemon start).
        no_cache,
        judge,
        judge_model,
        github_pr,
        github_token,
        github_repo,
        head_sha,
        max_inline,
    } = opts;

    let mode_flag = match mode {
        review_mode::ReviewMode::Code => None,
        review_mode::ReviewMode::Plan => Some("--mode plan"),
        review_mode::ReviewMode::Docs => Some("--mode docs"),
        review_mode::ReviewMode::Tests => Some("--mode tests"),
        review_mode::ReviewMode::Release => Some("--mode release"),
    };
    [
        (*deep, "--deep"),
        (*deep_single_pass, "--deep-single-pass"),
        (deep_tool_calls.is_some(), "--deep-tool-calls"),
        (*ensemble, "--ensemble"),
        (!axes.is_empty(), "--axes"),
        (*judge, "--judge"),
        (judge_model.is_some(), "--judge-model"),
        (reasoning_effort.is_some(), "--reasoning-effort"),
        (!framework.is_empty(), "--framework"),
        (*skip_context7, "--skip-context7"),
        (*fast, "--fast"),
        (*parallel != cli::DEFAULT_PARALLEL, "--parallel"),
        (*no_cache, "--no-cache"),
        (*compact, "--compact"),
        (*show_suppressed, "--show-suppressed"),
        (*trace, "--trace"),
        (caller.is_some(), "--caller"),
        (github_pr.is_some(), "--github-pr"),
        (pr_description_file.is_some(), "--pr-description-file"),
        (github_token.is_some(), "--github-token"),
        (github_repo.is_some(), "--github-repo"),
        (head_sha.is_some(), "--head-sha"),
        (
            *max_inline != github_report::DEFAULT_MAX_INLINE,
            "--max-inline",
        ),
    ]
    .into_iter()
    .filter_map(|(set, flag)| set.then_some(flag))
    .chain(mode_flag)
    .collect()
}

/// The refusal for [`daemon_ignored_flags`]: one message naming them all,
/// and the way out.
fn daemon_ignored_flags_message(flags: &[&str]) -> String {
    let mut msg = format!(
        "error: --daemon does not honour {}: the daemon reviews with its own configuration and would ignore {}.\n\
         To use {}, drop --daemon; to review through the daemon, drop {}.",
        flags.join(", "),
        if flags.len() == 1 { "it" } else { "them" },
        if flags.len() == 1 { "it" } else { "them" },
        if flags.len() == 1 { "it" } else { "them" },
    );
    if flags.contains(&"--no-cache") {
        msg.push_str(
            "\nFor --no-cache: the daemon shares one LLM client across requests, so start it \
             with QUORUM_BYPASS_PROXY_CACHE=1 to bypass the proxy cache.",
        );
    }
    if flags.contains(&"--reasoning-effort") {
        msg.push_str(
            "\nFor --reasoning-effort: the daemon shares one LLM client across requests, so start \
             it with QUORUM_REASONING_EFFORT=<effort> to set the effort.",
        );
    }
    msg
}

fn run_review_via_daemon(opts: &cli::ReviewOpts) -> i32 {
    // #792: refused before any request, rather than accepted and ignored.
    let ignored = daemon_ignored_flags(opts);
    if !ignored.is_empty() {
        eprintln!("{}", daemon_ignored_flags_message(&ignored));
        return 3;
    }

    // #786: `--diff-file` is read, parsed and checked against every file
    // here, with the local path's messages, before the daemon is asked. The
    // daemon is sent the text and parses and checks it again: it builds the
    // view the model sees, through `pipeline::change_view` like every path.
    let (diff_text, diff_cfg) = match load_diff_file(opts) {
        Ok(Some(LoadedDiff {
            text,
            parsed,
            ranges,
        })) => (
            Some(text),
            PipelineConfig {
                diff_ranges: ranges,
                parsed_diff: Some(std::sync::Arc::new(parsed)),
                ..Default::default()
            },
        ),
        Ok(None) => (None, PipelineConfig::default()),
        Err(()) => return 3,
    };
    if !diff_matches_every_file(&opts.files, &diff_cfg) {
        return 3;
    }
    // #800: the daemon builds each file's prompt from the file and the diff
    // text alone, so it cannot send the whole diff. Said, not hidden.
    if !opts.no_whole_diff
        && diff_cfg
            .parsed_diff
            .as_deref()
            .is_some_and(|d| pipeline::whole_diff_applies(d, &opts.files))
    {
        eprintln!(
            "Note: --daemon does not send the whole diff (#800): each file is reviewed with its own hunks only. Drop --daemon to include it."
        );
    }
    // #793: the repository's suppression rules, applied here when the
    // daemon's findings are settled, as on the local path. Loaded client
    // side: this process has the repository, the daemon may not. A
    // review.toml that does not load stops the run before any request, as
    // it does locally. Scopes are not applied (the daemon picks its own
    // axes), so the client's skills are not needed; `validate` says so on
    // stderr when the config has any.
    let suppress_rules = match load_run_suppressions(&opts.files) {
        Ok(rules) => rules,
        Err(e) => {
            eprintln!("error: {e}");
            return 3;
        }
    };
    let repo_scopes = RepoScopes::new(Vec::new(), false);
    if let Err(e) = repo_scopes.validate(&opts.files) {
        eprintln!("error: {e}");
        return 3;
    }
    let mut suppressed_count = 0usize;
    // The rescue ranges for hiding out-of-diff findings, as `settle_file_findings`.
    let hide_outside = diff_cfg
        .diff_ranges
        .as_ref()
        .filter(|_| !opts.show_out_of_diff);
    let parse_cache = cache::ParseCache::new(16);
    let mut hidden_out_of_diff = 0usize;

    // The daemon is always local. Bypass ambient system proxies so a proxy
    // cannot turn a healthy loopback daemon into a misleading 4xx/5xx result.
    // #570: no redirect policy set, deliberately. This client talks only to
    // the local daemon on 127.0.0.1, which never redirects, and it carries no
    // credential. Reviewed with the other four clients; left on the default
    // rather than overlooked.
    //
    // Timeout: QUORUM_HTTP_TIMEOUT when set, else reqwest's blocking default
    // (30 s). The blocking client has one timeout, which bounds the request
    // and every body read, so a daemon that stalls mid-body cannot hang the
    // client (#779). There is no separate per-read setting to map
    // QUORUM_HTTP_READ_TIMEOUT to.
    let mut builder = reqwest::blocking::Client::builder().no_proxy();
    if let Some(timeout) = llm_client::HttpTimeouts::total_override_from_env() {
        builder = builder.timeout(timeout);
    }
    let client = match builder.build() {
        Ok(client) => client,
        Err(e) => {
            eprintln!("Error: Could not create daemon HTTP client: {}", e);
            return 3;
        }
    };
    let base = format!("http://127.0.0.1:{}", opts.daemon_port);

    // Same precedence as the local path: --model wins, else the daemon's own
    // configured model. Sent per request so `--daemon --model X` is honoured
    // rather than silently ignored.
    let daemon_models: Vec<String> = opts
        .model
        .iter()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();

    // The largest `/review` body the daemon takes: what its `/health`
    // advertises, else the limit this build's daemon has (#786).
    let mut request_limit = http_server::MAX_REQUEST_BYTES;

    // Check if daemon is running
    match client.get(format!("{}/health", base)).send() {
        Ok(resp) if resp.status().is_success() => {
            // Without a diff the body was never read; one that does not
            // decode leaves the default limit.
            let health = resp.json::<http_server::HealthResponse>();
            if let Ok(Some(limit)) = health.as_ref().map(|h| h.max_request_bytes) {
                request_limit = limit;
            }
            // #786: a daemon older than the `diff` field would ignore it and
            // review the whole file, at full cost. Its `/health` does not
            // advertise the capability, so it is refused before any review.
            if diff_text.is_some() {
                // A body that cannot be read or decoded is reported as
                // such: it says nothing about the daemon's version.
                let health = match health {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!(
                            "Error: the daemon on port {} sent a /health response that could not be read: {}",
                            opts.daemon_port,
                            redact::for_log(&e.to_string(), 500)
                        );
                        return 3;
                    }
                };
                if !health.diff {
                    eprintln!(
                        "Error: the daemon on port {} (version {}) does not support --diff-file. Restart it with this version's `quorum daemon`, or drop --daemon.",
                        opts.daemon_port,
                        redact::for_log(&health.version, 64)
                    );
                    return 3;
                }
            }
        }
        Ok(resp) => {
            eprintln!("Error: Daemon health check returned {}", resp.status());
            eprintln!(
                "Error: Daemon is running on port {} but reported an unhealthy status.",
                opts.daemon_port
            );
            return 3;
        }
        Err(e) => {
            eprintln!("Error: Could not reach daemon health endpoint: {}", e);
            eprintln!(
                "Error: Daemon is not reachable on port {}. Start with: quorum daemon",
                opts.daemon_port
            );
            return 3;
        }
    }

    let use_json = opts.json || !std::io::IsTerminal::is_terminal(&std::io::stdout());
    let style = output::Style::detect(opts.no_color);
    let mut all_findings = Vec::new();
    let mut had_errors = false;
    // Under --diff-file, any file the daemon fails to review stops the run
    // (#786): later files would fail the same way, or cost a review that
    // is then refused. The files completed before it are still written,
    // and the run exits 3 (CodeRabbit and quorum on #794).
    let mut diff_failed = false;

    for file_path in &opts.files {
        let source = match std::fs::read_to_string(file_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Error: Could not read {}: {}", file_path.display(), e);
                had_errors = true;
                continue;
            }
        };

        // With a diff, the absolute path: the daemon matches the diff's
        // paths against the file's git root, and a relative path would be
        // resolved against the daemon's working directory, not this one.
        // Absolute, not canonical: the daemon picks the language from the
        // file name, and a symlink's target may not have one (CodeRabbit on
        // #794); its resolver canonicalizes for the diff match itself.
        // Untrusted input (the path) reaches the terminal: neutralised.
        let shown_path = redact::for_log(&file_path.display().to_string(), 1024);
        let sent_path = match diff_text {
            Some(_) => match std::path::absolute(file_path) {
                Ok(p) => p,
                // Sending the path as given would let the daemon resolve it
                // against its own cwd and match nothing (fail fast).
                Err(e) => {
                    eprintln!(
                        "Error: cannot resolve {shown_path} to an absolute path for the daemon: {e}"
                    );
                    return 3;
                }
            },
            None => file_path.clone(),
        };
        // Whether this client matches the file to the diff; the daemon,
        // which resolves the path itself, must agree.
        let names_file = pipeline::diff_names_file(file_path, &diff_cfg);
        let body = match serde_json::to_vec(&serde_json::json!({
            "file_path": sent_path.to_string_lossy(),
            "code": source,
            "models": daemon_models,
            "complexity_threshold": opts.complexity_threshold,
            "diff": diff_text,
        })) {
            Ok(body) => body,
            Err(e) => {
                eprintln!("Error: cannot encode the request for {shown_path}: {e}");
                return 3;
            }
        };

        // #786: every request carries the file (and, under --diff-file, the
        // whole diff), so it can exceed the daemon's body limit. Checked
        // here, before sending: a daemon that rejects the body may close the
        // connection before it is sent, and the client then sees a transport
        // error, not the 413 (macOS CI on #794). Without a diff it is one
        // failed file, as a 413 was; under --diff-file it stops the run like
        // the other diff failures.
        let body_len = body.len();
        if body_len > request_limit {
            eprintln!(
                "Error: the request for {} ({} KiB of file{}) is over the daemon's request size limit ({} KiB). Drop --daemon for this review.",
                shown_path,
                body_len / 1024,
                if diff_text.is_some() { " and diff" } else { "" },
                request_limit / 1024
            );
            had_errors = true;
            if diff_text.is_some() {
                diff_failed = true;
                break;
            }
            continue;
        }

        match client
            .post(format!("{}/review", base))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
        {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<http_server::ReviewResponse>() {
                    // #786: a daemon older than the `diff` field ignores it
                    // and reviews the whole file. Its answer is not a
                    // diff-scoped review, so it is not shown as one.
                    Ok(review) if diff_text.is_some() && !review.diff_applied => {
                        eprintln!(
                            "Error: the daemon on port {} did not confirm it reviewed {} against --diff-file; it is likely older than this client and reviewed the whole file. Restart it with `quorum daemon`, or drop --daemon.",
                            opts.daemon_port, shown_path
                        );
                        diff_failed = true;
                        break;
                    }
                    // A daemon that resolves the path differently (another
                    // mount namespace) stamps every finding outside the
                    // diff, and they would all be hidden.
                    Ok(review) if diff_text.is_some() && review.diff_names_file != names_file => {
                        eprintln!(
                            "Error: the daemon on port {} did not match {} to the diff as this client did ({} in the diff here, {} there); it resolves the path differently, for example in another mount namespace. Drop --daemon for this review.",
                            opts.daemon_port,
                            shown_path,
                            if names_file { "named" } else { "not named" },
                            if review.diff_names_file {
                                "named"
                            } else {
                                "not named"
                            },
                        );
                        diff_failed = true;
                        break;
                    }
                    Ok(review) => {
                        // The daemon stamped `in_diff`; findings outside the
                        // change are hidden here, and the repository's
                        // suppressions applied, in the one settle step.
                        let file_str = file_path.to_string_lossy();
                        let mut settled = file_result_from_findings(
                            review.findings,
                            &file_str,
                            0,
                            Default::default(),
                        );
                        settle_file_findings(
                            &mut settled,
                            file_path,
                            &source,
                            parser::Language::from_path(file_path),
                            &parse_cache,
                            hide_outside,
                            &repo_scopes.suppress_rules_for(file_path, &suppress_rules),
                        );
                        // `suppressed` also counts suppressed findings that
                        // were hidden outside the diff; the returned list
                        // holds only the shown ones (codex on #804).
                        suppressed_count += settled.suppressed;
                        hidden_out_of_diff += settled.hidden_out_of_diff.len();
                        let findings = settled.findings;
                        let cache_note = if review.cache_hit { " (cached)" } else { "" };
                        if !use_json {
                            eprint!("{}{}", file_str, cache_note);
                            eprintln!();
                            print!("{}", output::format_review(&file_str, &findings, &style));
                        }
                        all_findings.extend(findings);
                    }
                    Err(e) => {
                        had_errors = true;
                        eprintln!(
                            "Error: Invalid response from daemon for {}: {}",
                            shown_path, e
                        );
                        if diff_text.is_some() {
                            diff_failed = true;
                            break;
                        }
                    }
                }
            }
            // #786: every request carries the file and the whole diff, so a
            // large patch can exceed the daemon's body limit. Said plainly,
            // and fatal like the other diff failures. Without a diff a 413 is
            // one failed file, reported by the arm below, as before.
            // The fallback for a limit the pre-check above did not know.
            Ok(resp)
                if resp.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE
                    && diff_text.is_some() =>
            {
                eprintln!(
                    "Error: the daemon refused the request for {} as too large (413, {} KiB of file and diff). Drop --daemon for this review.",
                    shown_path,
                    body_len / 1024
                );
                diff_failed = true;
                break;
            }
            Ok(resp) => {
                had_errors = true;
                // #758: the daemon's error body carries the reason (for
                // example an unreadable feedback store). The status alone
                // left the user with nothing to act on.
                let status = resp.status();
                // Bounded: only the first 500 characters are shown, so a
                // large or endless body must not be read into memory.
                let mut body = Vec::new();
                let reason = match std::io::Read::read_to_end(
                    &mut std::io::Read::take(resp, 8 * 1024),
                    &mut body,
                ) {
                    Ok(_) => String::from_utf8_lossy(&body).into_owned(),
                    Err(e) => format!("(could not read the response body: {e})"),
                };
                let reason = reason.trim();
                if reason.is_empty() {
                    eprintln!("Error: Daemon returned {status}");
                } else {
                    eprintln!(
                        "Error: Daemon returned {status} for {}: {}",
                        shown_path,
                        quorum::redact::for_log(reason, 500)
                    );
                }
                // Under --diff-file any failed file stops the run with exit
                // 3, as the diff failures above do.
                if diff_text.is_some() {
                    diff_failed = true;
                    break;
                }
            }
            Err(e) => {
                eprintln!("Error: Failed to connect to daemon: {}", e);
                if diff_text.is_some() {
                    diff_failed = true;
                    break;
                }
                return 3;
            }
        }
    }

    if use_json {
        match output::format_json(&all_findings) {
            Ok(json) => println!("{}", json),
            Err(e) => {
                eprintln!("Error: {}", e);
                return 3;
            }
        }
    }
    if hidden_out_of_diff > 0 {
        eprintln!(
            "{hidden_out_of_diff} outside the diff hidden (run with --show-out-of-diff to see them)"
        );
    }
    if suppressed_count > 0 {
        eprintln!("{suppressed_count} suppressed by the repository's .quorum rules");
    }

    if diff_failed {
        return 3;
    }
    // #795: a file that failed to review makes the run exit 3 even when
    // other files have findings, as on the CLI path (#753). Completed files'
    // findings are still written above.
    if had_errors {
        3
    } else {
        output::compute_exit_code(&all_findings)
    }
}

#[cfg(test)]
mod daemon_ignored_flags_tests {
    use super::{cli, daemon_ignored_flags, daemon_ignored_flags_message};
    use clap::Parser;

    fn ignored(extra: &[&str]) -> Vec<&'static str> {
        let mut args = vec!["quorum", "--daemon"];
        args.extend_from_slice(extra);
        args.push("f.rs");
        daemon_ignored_flags(&cli::ReviewOpts::try_parse_from(args).unwrap())
    }

    /// Every flag the daemon path does not read, set, is named; one set
    /// flag names only itself.
    #[test]
    fn each_refused_flag_is_named() {
        let cases: &[(&[&str], &str)] = &[
            (&["--judge"], "--judge"),
            (&["--judge-model", "m"], "--judge-model"),
            (&["--deep"], "--deep"),
            (&["--ensemble"], "--ensemble"),
            (&["--axes", "security"], "--axes"),
            (&["--reasoning-effort", "high"], "--reasoning-effort"),
            (&["--framework", "home-assistant"], "--framework"),
            (&["--skip-context7"], "--skip-context7"),
            (&["--fast"], "--fast"),
            (&["--parallel", "2"], "--parallel"),
            (&["--no-cache"], "--no-cache"),
            (&["--compact"], "--compact"),
            (&["--show-suppressed"], "--show-suppressed"),
            (&["--trace"], "--trace"),
            (&["--caller", "x"], "--caller"),
            (&["--github-pr", "1"], "--github-pr"),
            (
                &["--pr-description-file", "pr.txt"],
                "--pr-description-file",
            ),
            (&["--github-token", "t"], "--github-token"),
            (&["--github-repo", "o/r"], "--github-repo"),
            (&["--mode", "plan"], "--mode plan"),
            (&["--mode", "docs"], "--mode docs"),
            (&["--mode", "tests"], "--mode tests"),
            (&["--mode", "release"], "--mode release"),
        ];
        for (args, flag) in cases {
            assert_eq!(ignored(args), vec![*flag], "args: {args:?}");
        }
    }

    /// The flags the daemon path honours, and defaults spelled out, refuse
    /// nothing.
    #[test]
    fn honoured_flags_and_defaults_are_not_refused() {
        assert!(ignored(&[]).is_empty());
        assert!(
            ignored(&[
                "--json",
                "--no-color",
                "--daemon-port",
                "9000",
                "--model",
                "a,b",
                "--complexity-threshold",
                "10",
                "--diff-file",
                "d.patch",
                "--show-out-of-diff",
                "--mode",
                "code",
                "--parallel",
                "4",
            ])
            .is_empty()
        );
    }

    #[test]
    fn message_names_every_flag_and_the_way_out() {
        let msg = daemon_ignored_flags_message(&["--judge", "--deep"]);
        assert!(msg.contains("--judge, --deep"), "{msg}");
        assert!(msg.contains("drop --daemon"), "{msg}");
        assert!(!msg.contains("QUORUM_BYPASS_PROXY_CACHE"), "{msg}");
        let msg = daemon_ignored_flags_message(&["--no-cache"]);
        assert!(msg.contains("QUORUM_BYPASS_PROXY_CACHE=1"), "{msg}");
        assert!(!msg.contains("QUORUM_REASONING_EFFORT"), "{msg}");
        let msg = daemon_ignored_flags_message(&["--reasoning-effort"]);
        assert!(msg.contains("QUORUM_REASONING_EFFORT=<effort>"), "{msg}");
    }
}

#[cfg(test)]
mod daemon_review_tests {
    use super::*;

    /// #781: when `current_exe()` fails there is no directory beside the
    /// binary; the working directory must never be read in its place.
    #[test]
    fn a_failed_current_exe_gives_no_beside_binary_dir() {
        let err = beside_binary_dir(Err(std::io::Error::other("no exe")));
        assert!(err.is_err(), "got {err:?}, not an error");
        let ok = beside_binary_dir(Ok(std::path::PathBuf::from("/opt/q/bin/quorum")));
        assert_eq!(ok.unwrap(), std::path::PathBuf::from("/opt/q/bin"));
    }
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    /// What the mock daemon actually did, returned rather than panicked.
    ///
    /// Issue #518. Every operation on a *client* socket here can fail for a
    /// reason that is not a defect: several of these tests deliberately drive
    /// `run_review_via_daemon` down an early-return path, so the client is
    /// *expected* to hang up partway through. When the scaffolding panicked on
    /// that, `server.join().unwrap()` re-raised it and the test failed without
    /// ever reaching its assertion -- a behavioural regression is what it
    /// looked like, and a timing race is what it was. It failed only on Linux,
    /// where the client-close/server-accept ordering loses more often.
    ///
    /// The class is worth naming: test *scaffolding* held to a lower standard
    /// than the test. The better-known form is an assertion that passes
    /// without testing anything; this is the mirror image, scaffolding that
    /// fails without testing anything, and looking for vacuous assertions does
    /// not find it.
    #[derive(Debug, Default)]
    struct ServerLog {
        /// Raw request text per accepted connection, so a test can assert on
        /// what the client actually put on the wire.
        requests: Vec<String>,
        /// Loop iterations that accepted a connection and ran to the end.
        ///
        /// Distinct from `responses_served` on purpose. An iteration can
        /// complete without a single byte reaching the client -- that is the
        /// normal outcome when the peer has hung up, and it is what the
        /// hung-up-client regression test below deliberately produces.
        iterations_completed: usize,
        /// Responses whose body actually reached the client.
        ///
        /// Counted from `write_response`'s return value rather than
        /// incremented per iteration. An earlier version incremented
        /// unconditionally after a fully best-effort write, so it measured
        /// iterations while reading as deliveries -- which silently weakened
        /// every assertion built on it, including the two added to catch a
        /// client that never reaches the review request.
        responses_served: usize,
        /// Why the server stopped before serving every queued response.
        stopped_early: Option<String>,
    }

    /// Write one response, returning whether the body actually reached the
    /// client.
    ///
    /// Best-effort throughout: a closed peer means the client already gave up,
    /// which for several cases here is the behaviour under test rather than a
    /// failure. The return value is what `ServerLog::responses_served` counts,
    /// so a silently-dropped write cannot be mistaken for a delivered one.
    fn write_response(stream: &mut TcpStream, status: u16, body: &str) -> bool {
        let reason = match status {
            200 => "OK",
            500 => "Internal Server Error",
            _ => "Response",
        };
        let written = write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .is_ok();
        let flushed = stream.flush().is_ok();
        // A failed shutdown does not un-send a body that already went out, so
        // it is not part of the delivery verdict.
        let _ = stream.shutdown(Shutdown::Write);
        written && flushed
    }

    fn daemon_server(responses: Vec<(u16, String)>) -> (u16, JoinHandle<ServerLog>) {
        // Setup failures stay fatal: if the listener cannot be created, the
        // test genuinely cannot run and silence would be worse.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = thread::spawn(move || {
            let mut log = ServerLog::default();

            for (status, body) in responses {
                let accepted = (0..500).find_map(|_| match listener.accept() {
                    Ok(connection) => Some(Ok(connection)),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        None
                    }
                    Err(error) => Some(Err(error)),
                });

                let (mut stream, _) = match accepted {
                    Some(Ok(connection)) => connection,
                    Some(Err(error)) => {
                        log.stopped_early = Some(format!("accept failed: {error}"));
                        return log;
                    }
                    None => {
                        log.stopped_early = Some("client made no further requests".to_owned());
                        return log;
                    }
                };

                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                log.requests.push(read_request(&mut stream));
                if write_response(&mut stream, status, &body) {
                    log.responses_served += 1;
                }
                log.iterations_completed += 1;
            }

            log
        });

        (port, handle)
    }

    /// Join the mock server, failing only on a genuine panic in its thread.
    ///
    /// Distinct from the old `server.join().unwrap()` in what it *cannot* do:
    /// a client that hung up early no longer reaches this as a panic, so a
    /// failure here means the scaffolding itself broke, not the client.
    /// Read one HTTP request: headers, then the body up to Content-Length.
    /// reqwest may write headers and body separately, so a single read can
    /// return the headers alone.
    fn read_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let text = String::from_utf8_lossy(&buf).into_owned();
            if let Some(split) = text.find("\r\n\r\n") {
                let content_length = text[..split]
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("Content-Length: ")
                            .or(l.strip_prefix("content-length: "))
                    })
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= split + 4 + content_length {
                    return text;
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return String::from_utf8_lossy(&buf).into_owned(),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    fn join_server(server: JoinHandle<ServerLog>) -> ServerLog {
        server.join().expect("mock daemon thread panicked")
    }

    fn review_opts(port: u16, files: &[PathBuf]) -> cli::ReviewOpts {
        let mut args = vec![
            "quorum".to_owned(),
            "--daemon".to_owned(),
            "--json".to_owned(),
            "--daemon-port".to_owned(),
            port.to_string(),
        ];
        args.extend(files.iter().map(|path| path.to_string_lossy().into_owned()));
        cli::ReviewOpts::try_parse_from(args).unwrap()
    }

    fn valid_response(findings: &[quorum::finding::Finding]) -> String {
        serde_json::json!({
            "findings": findings,
            "cache_hit": false,
        })
        .to_string()
    }

    /// The scaffolding regression test for #518.
    ///
    /// The race that caused the original Linux-only failure is not
    /// reproducible on demand, but the *class* is: a client that hangs up
    /// before the server finishes with the socket. Every write the mock makes
    /// then fails, and the old code unwrapped them, so the panic surfaced
    /// through `server.join().unwrap()` as a failure of whichever test
    /// happened to be running -- looking like a behavioural regression rather
    /// than a scaffolding race.
    ///
    /// This pins the invariant directly: a hung-up client is a supported
    /// state, not a test failure.
    ///
    /// The oversized body is what makes it deterministic rather than
    /// timing-dependent. A small response to a dropped peer is simply buffered
    /// by the kernel and the write succeeds, so the first formulation of this
    /// test passed against the buggy code -- it reproduced the situation but
    /// not the failure. Writing more than the socket buffer can hold forces
    /// the write to observe the dead peer. Verified in both directions:
    /// restoring the `.unwrap()` calls in `write_response` makes this fail
    /// with the same panic-in-server-thread shape seen in CI.
    #[test]
    fn a_client_that_hangs_up_does_not_panic_the_mock_server() {
        // Far larger than any socket buffer, so the server's write cannot
        // complete into the kernel and must observe the dead peer.
        let big = "x".repeat(8 * 1024 * 1024);
        let (port, server) = daemon_server(vec![(200, big)]);

        drop(TcpStream::connect(("127.0.0.1", port)).expect("connect to mock daemon"));

        // The assertion is that joining does not panic.
        let log = join_server(server);
        assert_eq!(
            log.iterations_completed, 1,
            "the server should complete its iteration against a dead peer \
             rather than abort; stopped_early={:?}",
            log.stopped_early
        );
        // And it must not claim delivery. The oversized body is chosen so the
        // write cannot complete -- if this is ever 1, either the premise of
        // this test has quietly stopped holding or the counter is lying again.
        assert_eq!(
            log.responses_served, 0,
            "an 8 MB body to a dropped peer cannot have been delivered"
        );
    }

    #[test]
    fn unreadable_file_is_a_tool_error() {
        let (port, server) = daemon_server(vec![(200, "ok".to_owned())]);
        let missing = Path::new("this-file-does-not-exist-for-quorum-493.rs").to_owned();
        let result = run_review_via_daemon(&review_opts(port, &[missing]));
        let _log = join_server(server);
        assert_eq!(result, 3);
    }

    /// The server side is tested in `http_server`; this pins the client
    /// side of the same wire. With `#[serde(default)]` on the request, a
    /// renamed or misspelled key is a silent no-op that looks like a clean
    /// file, so the key the client sends is asserted by name.
    #[test]
    fn daemon_request_carries_complexity_threshold() {
        let (port, server) =
            daemon_server(vec![(200, "ok".to_owned()), (200, valid_response(&[]))]);
        let file = tempfile::NamedTempFile::new().unwrap();
        let args = [
            "quorum",
            "--daemon",
            "--json",
            "--daemon-port",
            &port.to_string(),
            "--complexity-threshold",
            "10",
            &file.path().to_string_lossy(),
        ];
        let opts = cli::ReviewOpts::try_parse_from(args).unwrap();
        let result = run_review_via_daemon(&opts);
        let log = join_server(server);
        assert_eq!(result, 0, "stopped_early={:?}", log.stopped_early);
        let review = &log.requests[1];
        let body = &review[review.find("\r\n\r\n").expect("request has a body") + 4..];
        let json: serde_json::Value = serde_json::from_str(body).expect("review body is JSON");
        assert_eq!(json["complexity_threshold"], 10, "body: {body}");
    }

    #[test]
    fn daemon_http_error_is_a_tool_error() {
        let (port, server) = daemon_server(vec![
            (200, "ok".to_owned()),
            (500, "daemon failed".to_owned()),
        ]);
        let file = tempfile::NamedTempFile::new().unwrap();
        let result = run_review_via_daemon(&review_opts(port, &[file.path().to_owned()]));
        let log = join_server(server);
        assert_eq!(result, 3);
        // The client must actually reach the review request, not just the
        // health check -- otherwise this passes for the wrong reason. The old
        // scaffolding turned this into a 5s timeout and a confusing panic;
        // now it is an assertion that says what it means.
        assert_eq!(
            log.responses_served, 2,
            "expected health check + review request; stopped_early={:?}",
            log.stopped_early
        );
    }

    #[test]
    fn invalid_success_response_is_a_tool_error() {
        let (port, server) = daemon_server(vec![
            (200, "ok".to_owned()),
            (200, "not valid review json".to_owned()),
        ]);
        let file = tempfile::NamedTempFile::new().unwrap();
        let result = run_review_via_daemon(&review_opts(port, &[file.path().to_owned()]));
        let log = join_server(server);
        assert_eq!(result, 3);
        assert_eq!(
            log.responses_served, 2,
            "expected health check + review request; stopped_early={:?}",
            log.stopped_early
        );
    }

    #[test]
    fn a_failed_daemon_file_is_exit_3_even_with_findings() {
        let finding = quorum::finding::FindingBuilder::new()
            .severity(quorum::finding::Severity::Info)
            .build();
        let (port, server) = daemon_server(vec![
            (200, "ok".to_owned()),
            (200, valid_response(&[finding])),
            (200, "not valid review json".to_owned()),
        ]);
        let first = tempfile::NamedTempFile::new().unwrap();
        let second = tempfile::NamedTempFile::new().unwrap();
        let result = run_review_via_daemon(&review_opts(
            port,
            &[first.path().to_owned(), second.path().to_owned()],
        ));
        let _log = join_server(server);
        // #795: a file that failed to review is exit 3, as on the CLI path
        // (#753), even when another file has findings.
        assert_eq!(result, 3);
    }
}

/// The finding id and attribution a `quorum feedback` verdict links to, via
/// [`review_log::ReviewLog::open_for_feedback`] and
/// [`review_log::ReviewLog::link_verdict`] (#758).
fn link_feedback_verdict(
    quorum_home: &std::path::Path,
    finding_id: Option<String>,
    file: &str,
    finding: &str,
) -> anyhow::Result<(Option<String>, Option<review_log::FindingAttribution>)> {
    review_log::ReviewLog::open_for_feedback(quorum_home)?.link_verdict(finding_id, file, finding)
}

/// What `quorum feedback` prints when linking failed; nothing was recorded.
fn verdict_not_recorded(e: &anyhow::Error) -> String {
    format!("Error: {e:#}\nThe verdict was not recorded.")
}

/// Core feedback logic -- testable with custom feedback path.
/// `json`: explicit `--json` flag (when true, force JSON output even on a TTY).
#[allow(clippy::too_many_arguments)]
fn run_feedback_inner(
    file: &str,
    finding: &str,
    verdict_str: &str,
    reason: &str,
    model: Option<&str>,
    blamed_chunks: Option<&str>,
    category: Option<&str>,
    fp_kind: Option<feedback::FpKind>,
    in_diff: Option<bool>,
    provenance: Option<feedback::Provenance>,
    json: bool,
    feedback_path: &std::path::Path,
    finding_id_override: Option<String>,
    // Quorum state directory used for finding-id/rule-id resolution.
    //
    // #503: injected rather than read from `quorum_dir()` inside. Reading it
    // here made every unit test open the real `~/.quorum/quorum.db`, even
    // though each already passed an isolated `feedback_path` -- the hidden
    // second dependency was the one that actually shared state across tests.
    quorum_home: Option<&std::path::Path>,
    // #736: the reviewer that raised the finding, when the caller judged it.
    found_by: Option<&str>,
) -> (i32, String) {
    let found_by = found_by.map(|a| a.trim().to_ascii_lowercase());
    if found_by.as_deref() == Some("") {
        return (3, "Error: --found-by needs a reviewer name".into());
    }
    let mut verdict = match cli::parse_verdict(verdict_str) {
        Ok(v) => v,
        Err(e) => {
            return (3, format!("Error: {}", e));
        }
    };

    // Merge --blamed-chunks into a ContextMisleading verdict. For other
    // verdicts, silently ignore the flag (the plan says we shouldn't error
    // on spurious use — existing validation behavior is unchanged).
    let parsed_chunks = match cli::parse_blamed_chunks(blamed_chunks) {
        Ok(v) => v,
        Err(e) => {
            return (3, format!("Error: {}", e));
        }
    };
    if let feedback::Verdict::ContextMisleading { blamed_chunk_ids } = &mut verdict {
        *blamed_chunk_ids = parsed_chunks;
    }

    // Auto-resolve finding_id from the review log when not explicitly provided.
    // #523: resolve rule_id from the same match. It was written as None on
    // every row, which is why `stats --by-rule` was empty by construction.
    // #553: resolve once. This used to resolve the title three times per
    // verdict (resolve_rule_id resolved it internally, then this block did
    // it again), each a full scan of review_finding_ids.
    // The resolved finding also carries what produced it (model, axis,
    // in_diff, category); a flag still wins, since the person recording may
    // know better, but the default is what the review recorded rather than
    // nothing.
    // #758: a review log that cannot be opened or read fails the command.
    // Both used to read as "no match", so the verdict was recorded unlinked
    // and nothing said why. Only a lookup that ran and found nothing is None.
    let (finding_id, attribution) = match quorum_home {
        None => (finding_id_override, None),
        Some(quorum_home) => {
            match link_feedback_verdict(quorum_home, finding_id_override, file, finding) {
                Ok(linked) => linked,
                Err(e) => return (3, verdict_not_recorded(&e)),
            }
        }
    };
    let attribution = attribution.unwrap_or_default();
    let rule_id = attribution.rule_id.clone();

    let entry = feedback::FeedbackEntry {
        found_by,
        file_path: file.to_string(),
        finding_title: finding.to_string(),
        // Mirror record_external/MCP normalization: trim and treat blank as
        // missing so analytics buckets don't fragment by ingestion path.
        // #499: blank, never "manual". A placeholder that parses as a real
        // category is worse than an absent one -- the precedent matcher can
        // skip a blank, but it cannot tell a laundered default from a real
        // Maintainability verdict.
        // A given --category wins even when blank (#499: blank stays blank);
        // only an absent flag inherits what the model stated.
        finding_category: match category {
            Some(c) => c.trim().to_string(),
            None => attribution.category.clone().unwrap_or_default(),
        },
        verdict: verdict.clone(),
        reason: reason.to_string(),
        model: model
            .map(|s| s.to_string())
            .or_else(|| attribution.model.clone()),
        timestamp: chrono::Utc::now(),
        provenance: provenance.unwrap_or(feedback::Provenance::Human),
        fp_kind,
        finding_id,
        rule_id,
        in_diff: in_diff.or(attribution.in_diff),
        skill_name: attribution.skill_name.clone(),
        skill_version: attribution.skill_version.clone(),
        manifest_sha256: attribution.manifest_sha256.clone(),
    };

    let store = feedback::FeedbackStore::new(feedback_path.to_path_buf());
    if let Err(e) = store.record(&entry) {
        return (3, format!("Error: Failed to write feedback: {}", e));
    }

    let total = store.count().unwrap_or(0);
    let verdict_label = match &entry.verdict {
        feedback::Verdict::Tp => "tp".to_string(),
        feedback::Verdict::Fp => "fp".to_string(),
        feedback::Verdict::Partial => "partial".to_string(),
        feedback::Verdict::Wontfix => "wontfix".to_string(),
        feedback::Verdict::ContextMisleading { .. } => "context_misleading".to_string(),
    };

    // Format output based on mode. Explicit `--json` wins over TTY
    // detection; otherwise we only fall into JSON when stdout is a pipe
    // and compact mode hasn't been requested.
    let use_compact = output::should_use_compact(false);
    let use_json = json || (!use_compact && !std::io::IsTerminal::is_terminal(&std::io::stdout()));

    let linked = entry.finding_id.as_deref();
    let linked_suffix = linked
        .map(|fid| format!("|linked:{fid}"))
        .unwrap_or_default();
    let output = if use_json {
        let mut json_obj = serde_json::json!({
            "verdict": verdict_label,
            "file_path": entry.file_path,
            "finding_title": entry.finding_title,
            "total": total,
        });
        if let Some(fid) = linked {
            json_obj["linked"] = serde_json::json!(fid);
        }
        serde_json::to_string(&json_obj).unwrap_or_default()
    } else if use_compact {
        format!(
            "feedback:{}|{}|{}{}",
            verdict_label, entry.file_path, entry.finding_title, linked_suffix
        )
    } else {
        let link_info = linked
            .map(|fid| format!(", linked: {fid}"))
            .unwrap_or_default();
        format!(
            "Recorded: {} for \"{}\" in {} ({} entries{})",
            verdict_label, entry.finding_title, entry.file_path, total, link_info,
        )
    };

    (0, output)
}

/// `QUORUM_GITHUB_API_BASE`, read by `feedback --pull`, `report` and
/// `review --github-pr`. Every request to it carries the GitHub token (in CI,
/// one that can write to pull requests), so it passes the same validator as
/// `QUORUM_BASE_URL` (#775): https, no credentials, no private address
/// unless `QUORUM_ALLOW_PRIVATE_BASE_URL` is set, and a host on the GitHub
/// allowlist (api.github.com plus `QUORUM_GITHUB_API_HOSTS`).
fn github_api_base_from_env() -> Result<Option<String>, String> {
    match std::env::var("QUORUM_GITHUB_API_BASE") {
        Ok(b) => {
            llm_client::validate_base_url(&b, &llm_client::BaseUrlPolicy::github_from_env())
                .map_err(|e| format!("QUORUM_GITHUB_API_BASE rejected: {e}"))?;
            Ok(Some(b))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("QUORUM_GITHUB_API_BASE rejected: not valid Unicode".to_string())
        }
    }
}

/// The HTTP client for GitHub API calls: every redirect hop must pass the
/// same policy as the base (CodeRabbit on #744, #775), and at most three are
/// followed (#570; api.github.com legitimately redirects renamed repos).
fn github_api_client() -> Result<reqwest::Client, String> {
    let policy = llm_client::BaseUrlPolicy::github_from_env();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(move |a| {
            if a.previous().len() > 3 {
                a.error("too many redirects")
            } else if llm_client::validate_base_url(a.url().as_str(), &policy).is_ok() {
                a.follow()
            } else {
                a.stop()
            }
        }))
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| format!("failed to initialize HTTP client: {e}"))
}

/// `quorum feedback --pull owner/repo#N` (#734).
async fn run_feedback_pull(opts: cli::FeedbackOpts) -> i32 {
    let spec = opts.pull.as_deref().unwrap_or_default();
    let (repo_flag, pr) = match spec.rsplit_once('#') {
        Some((r, n)) => (Some(r), n),
        None => (None, spec),
    };
    let Ok(pr) = pr.trim().parse::<u64>() else {
        eprintln!("Error: --pull takes owner/repo#N or N, got {spec:?}");
        return 3;
    };
    let ctx = match github_report::resolve_github_context(None, repo_flag) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    let api_base = match github_api_base_from_env() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    let client = match github_api_client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            return 3;
        }
    };
    let comments = match github_report::fetch_review_comments(
        &client,
        &ctx.owner,
        &ctx.repo,
        pr,
        &ctx.token,
        api_base.as_deref(),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: failed to list review comments: {e}");
            return 3;
        }
    };

    // #775: one replier whose access cannot be checked, or one verdict that
    // does not record, is named and makes the pull exit 3 at the end; it
    // does not stop the other verdicts. In CI the review is posted after
    // the pull either way, so a stuck reply must not cost every verdict.
    let mut failures = 0usize;
    let mut writers = std::collections::HashSet::new();
    let mut unverified = std::collections::HashSet::new();
    for login in feedback_pull::candidate_repliers(&comments) {
        match github_report::has_push_access(
            &client,
            &ctx.owner,
            &ctx.repo,
            &login,
            &ctx.token,
            api_base.as_deref(),
        )
        .await
        {
            Ok(true) => {
                writers.insert(login);
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!(
                    "Error: failed to check push access for {login}: {e}; their replies are left for the next pull"
                );
                failures += 1;
                unverified.insert(login);
            }
        }
    }

    let home = quorum_dir();
    // GitHub owner and repo names are case-insensitive (CodeRabbit on #744).
    let repo_key = format!("{}/{}", ctx.owner, ctx.repo).to_ascii_lowercase();
    let ledger_path = home.join("feedback_pulled.jsonl");
    if let Err(e) = std::fs::create_dir_all(&home) {
        eprintln!("Error: {}: {e}", home.display());
        return 3;
    }
    // One pull at a time: read, plan and record are not atomic otherwise.
    let lock = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(quorum::file_util::sidecar_lock_path(&ledger_path))
        .and_then(|f| fs2::FileExt::lock_exclusive(&f).map(|()| f))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Error: could not lock the pull ledger: {e}");
            return 3;
        }
    };
    let ledger_text = match std::fs::read_to_string(&ledger_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            eprintln!("Error: cannot read {}: {e}", ledger_path.display());
            return 3;
        }
    };
    let ingested = feedback_pull::pulled_comment_ids(&ledger_text, &repo_key);
    let mut planned = feedback_pull::plan(&comments, &ingested, &writers);
    // A comment an unverified login replied to waits: their reply may be
    // the earliest trusted one, and a verdict is recorded once, ever (#514).
    planned.retain(|p| {
        !comments.iter().any(|c| {
            c.in_reply_to_id == Some(p.parent_comment_id) && unverified.contains(&c.author_login)
        })
    });
    // Only this PR's comments: the ledger spans every PR in the repository.
    let already = comments.iter().filter(|c| ingested.contains(&c.id)).count();
    let feedback_path = home.join("feedback.jsonl");
    let mut recorded = 0;
    // A crash mid-append leaves a row with no newline; start on a fresh line
    // so the next entry is not glued to it and lost (CodeRabbit on #744).
    let mut torn_tail = !ledger_text.is_empty() && !ledger_text.ends_with('\n');
    for p in &planned {
        // Ledger first: if recording then fails, the verdict is lost and can
        // be recorded by hand; the other order could record it twice, and
        // rows cannot be retracted (#514).
        let line = serde_json::json!({"repo": repo_key, "pr": pr, "comment_id": p.parent_comment_id, "reply_id": p.reply_id});
        if let Err(e) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ledger_path)
            .and_then(|mut f| {
                let lead = if std::mem::take(&mut torn_tail) {
                    "\n"
                } else {
                    ""
                };
                std::io::Write::write_all(&mut f, format!("{lead}{line}\n").as_bytes())
            })
        {
            eprintln!("Error: could not update {}: {e}", ledger_path.display());
            return 3;
        }
        let (code, out) = run_feedback_inner(
            &p.file,
            &p.finding.title,
            p.verdict.verdict,
            &p.verdict.reason,
            p.finding.model.as_deref(),
            None,
            Some(&p.finding.category),
            p.verdict.fp_kind.clone(),
            None,
            Some(feedback::Provenance::Human),
            true,
            &feedback_path,
            None,
            // No local finding-id resolution: the review log spans repositories
            // and matches on path+title only, so it could link this verdict to
            // another repository's finding (CodeRabbit on #744). The comment
            // already carries title, category and model.
            None,
            None,
        );
        if code != 0 {
            eprintln!(
                "{out}\nError: comment {} is marked pulled but its verdict was not recorded; record it with `quorum feedback --file {} --finding {:?} --verdict {} --reason ...`",
                p.parent_comment_id, p.file, p.finding.title, p.verdict.verdict
            );
            failures += 1;
            continue;
        }
        recorded += 1;
        println!("{out}");
    }
    eprintln!("Pulled {recorded} verdict(s) from {repo_key}#{pr} ({already} already pulled)");
    drop(lock);
    if failures > 0 {
        eprintln!("Error: {failures} failure(s) while pulling verdicts; see above");
        return 3;
    }
    0
}

/// CLI entry point for `quorum feedback`.
fn run_feedback(opts: cli::FeedbackOpts) -> i32 {
    let feedback_path = quorum_dir().join("feedback.jsonl");

    // External-agent path: branch when --from-agent is provided. Uses
    // record_external so Provenance::External is serialized, bypassing the
    // default Human path.
    if let Some(agent) = opts.from_agent.as_deref() {
        let verdict = match cli::parse_verdict(&opts.verdict) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Error: {}", e);
                return 3;
            }
        };
        // Explicit --finding-id bypasses auto-resolve; otherwise fall back
        // to auto-resolution from the review log.
        // #758: a lookup that failed is an error, not "no match".
        // The External path records no attribution, so only the id is kept.
        let finding_id = match opts.finding_id.clone() {
            Some(fid) => Some(fid),
            None => match link_feedback_verdict(&quorum_dir(), None, &opts.file, &opts.finding) {
                Ok((fid, _)) => fid,
                Err(e) => {
                    eprintln!("{}", verdict_not_recorded(&e));
                    return 3;
                }
            },
        };
        let input = feedback::ExternalVerdictInput {
            file_path: opts.file.clone(),
            finding_title: opts.finding.clone(),
            finding_category: opts.category.clone(),
            verdict,
            reason: opts.reason.clone(),
            agent: agent.to_string(),
            agent_model: opts.agent_model.clone(),
            confidence: opts.confidence,
            in_diff: opts.in_diff,
            finding_id: finding_id.clone(),
        };
        if let Some(parent) = feedback_path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            tracing::warn!("Failed to create feedback directory: {e}");
        }
        let store = feedback::FeedbackStore::new(feedback_path);
        match store.record_external(input) {
            Ok(_) => {
                // Match run_feedback_inner's output contract: compact when
                // CLAUDE_CODE / non-tty piped detection wants it; JSON when
                // piped without compact override; human text on a TTY.
                let total = store.count().unwrap_or(0);
                let use_compact = output::should_use_compact(false);
                // Honor explicit --json even on a TTY, matching the CLI
                // contract; fall back to TTY detection when the flag is off.
                let use_json = opts.json
                    || (!use_compact && !std::io::IsTerminal::is_terminal(&std::io::stdout()));
                let verdict_lower = opts.verdict.to_lowercase();
                let verdict_label: &str = match verdict_lower.as_str() {
                    "tp" => "tp",
                    "fp" => "fp",
                    "partial" => "partial",
                    "wontfix" => "wontfix",
                    "context_misleading" => "context_misleading",
                    _ => verdict_lower.as_str(),
                };
                if use_json {
                    let mut json_obj = serde_json::json!({
                        "verdict": verdict_label,
                        "file_path": opts.file,
                        "finding_title": opts.finding,
                        "agent": agent,
                        "provenance": "external",
                        "total": total,
                    });
                    if let Some(ref fid) = finding_id {
                        json_obj["linked"] = serde_json::json!(fid);
                    }
                    println!("{}", serde_json::to_string(&json_obj).unwrap_or_default());
                } else if use_compact {
                    let linked_suffix = finding_id
                        .as_ref()
                        .map(|fid| format!("|linked:{fid}"))
                        .unwrap_or_default();
                    println!(
                        "feedback:{}|{}|{}|external:{}{}",
                        verdict_label, opts.file, opts.finding, agent, linked_suffix
                    );
                } else {
                    let link_info = finding_id
                        .as_ref()
                        .map(|fid| format!(", linked: {fid}"))
                        .unwrap_or_default();
                    println!(
                        "Recorded external verdict from agent {} ({} entries{}).",
                        agent, total, link_info
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("Error: Failed to record external verdict: {}", e);
                3
            }
        }
    } else {
        if let Some(parent) = feedback_path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            tracing::warn!("Failed to create feedback directory: {e}");
        }
        // Derive fp_kind from CLI flags. Errors only when verdict=fp and
        // a kind was specified that requires associated data (e.g.
        // compensating-control needs --fp-reference). Returns None silently
        // when verdict != fp; warn the user so the dropped flag is visible.
        let fp_kind = match opts.to_fp_kind() {
            Ok(k) => {
                if opts.fp_kind.is_some() && k.is_none() {
                    tracing::warn!(
                        "--fp-kind was provided but verdict is not fp; ignoring the flag"
                    );
                }
                k
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                return 3;
            }
        };
        let (exit_code, output) = run_feedback_inner(
            &opts.file,
            &opts.finding,
            &opts.verdict,
            &opts.reason,
            opts.model.as_deref(),
            opts.blamed_chunks.as_deref(),
            opts.category.as_deref(),
            fp_kind,
            opts.in_diff,
            opts.provenance,
            opts.json,
            &feedback_path,
            opts.finding_id.clone(),
            Some(quorum_dir().as_path()),
            opts.found_by.as_deref(),
        );
        if exit_code != 0 {
            eprintln!("{}", output);
        } else {
            println!("{}", output);
        }
        exit_code
    }
}

/// Load a JSONL file line-by-line, skipping unparseable lines.
/// Returns `Ok(vec![])` for missing files, propagates other I/O errors.
/// Outcome of a `calibrator_traces.jsonl` rewrite (#549).
#[derive(Debug, Default, Clone)]
pub struct TraceRewriteReport {
    pub rows_in: usize,
    pub rows_out: usize,
    /// Lines that did not parse. Preserved verbatim, never dropped.
    pub unparseable: usize,
    /// True when the sidecar lock was held by someone else and we declined.
    pub declined: bool,
}

/// Rewrite `calibrator_traces.jsonl`, replacing the parsed rows in order while
/// preserving every line that did not parse (#549).
///
/// Three properties, all learned from #480/#494/#526 on `feedback.jsonl`:
///
/// - **Sidecar lock.** The appender in `pipeline.rs` holds an `fs2` lock on
///   the trace file. Renaming a replacement over it orphans the inode that
///   appender is writing to, and the trace is lost with a successful write.
///   The previous version of this code took no lock at all.
/// - **Line preservation.** `load_jsonl` drops unparseable and blank lines, so
///   rebuilding the file from parsed rows deleted them. Every line is carried
///   through instead.
/// - **Refuse to shrink.** `rows_in`/`rows_out` make "nothing was dropped" an
///   assertion rather than an assumption.
fn rewrite_traces_preserving_lines(
    traces_path: &std::path::Path,
    replacements: &[serde_json::Value],
) -> Result<TraceRewriteReport, String> {
    use fs2::FileExt;
    let mut report = TraceRewriteReport::default();

    let lock_path = quorum::file_util::sidecar_lock_path(traces_path);
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("failed to open trace lock {}: {e}", lock_path.display()))?;
    if let Err(e) = lock_file.try_lock_exclusive() {
        // Only a held lock is a reason to yield. Any other failure (EBADF,
        // ENOLCK, an NFS mount without locking) must surface, or a broken
        // lock looks like a clean no-op and `calibrate` exits 0.
        if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            report.declined = true;
            return Ok(report);
        }
        return Err(format!("failed to lock {}: {e}", lock_path.display()));
    }

    let content = std::fs::read_to_string(traces_path)
        .map_err(|e| format!("failed to read {}: {e}", traces_path.display()))?;

    // Replacements are supplied in the order `load_jsonl` produced them, which
    // is the order parsed lines appear in the file. Walk both together.
    let mut next = replacements.iter();
    let mut out = String::new();
    for line in content.lines() {
        report.rows_in += 1;
        if line.trim().is_empty() {
            // Verbatim: a whitespace-only line keeps its bytes, not just its
            // slot. The row count cannot see the difference.
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if serde_json::from_str::<serde_json::Value>(line).is_ok() {
            match next.next() {
                Some(v) => {
                    out.push_str(
                        &serde_json::to_string(v)
                            .map_err(|e| format!("failed to serialize trace: {e}"))?,
                    );
                    out.push('\n');
                }
                // More parsed lines than replacements: keep the original.
                None => {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        } else {
            report.unparseable += 1;
            out.push_str(line);
            out.push('\n');
        }
        report.rows_out += 1;
    }
    // Blank lines are written but not counted above; recount from the buffer.
    report.rows_out = out.lines().count();

    if report.rows_out != report.rows_in {
        let _ = lock_file.unlock();
        return Err(format!(
            "refusing to write {} row(s) when {} were read; no changes made to {}",
            report.rows_out,
            report.rows_in,
            traces_path.display()
        ));
    }

    let tmp_path = traces_path.with_file_name(format!(
        "calibrator_traces.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    std::fs::write(&tmp_path, &out)
        .map_err(|e| format!("failed to write {}: {e}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, traces_path).map_err(|e| format!("rename failed: {e}"))?;
    let _ = lock_file.unlock();
    Ok(report)
}

fn load_jsonl(path: &std::path::Path) -> Result<Vec<serde_json::Value>, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("failed to read {}: {e}", path.display())),
    };
    let mut entries = Vec::new();
    let mut skipped = 0usize;
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(v) => entries.push(v),
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(
            path = %path.display(),
            skipped,
            "skipped malformed JSONL lines"
        );
    }
    Ok(entries)
}

// ── backfill-linkage ──────────────────────────────────────────────────

/// What a backfill did, or would do (#526).
///
/// `rows_in` / `rows_out` exist so "nothing was dropped" is an assertion
/// rather than an assumption. A migration that silently drops rows and one
/// that drops none are indistinguishable without counting, which is how 15
/// irreplaceable human/post_fix verdicts went missing for four months.
#[derive(Debug, Default, Clone)]
pub struct BackfillReport {
    pub newly_linked: usize,
    pub candidates: usize,
    /// Lines read from the file, including ones that did not parse.
    pub rows_in: usize,
    /// Lines written back. Must equal `rows_in`.
    pub rows_out: usize,
    /// Lines that failed to deserialize. Preserved verbatim, never dropped.
    pub unparseable: usize,
    /// Row counts by provenance tier, so a preview shows what is at stake.
    pub by_provenance: std::collections::BTreeMap<String, usize>,
    pub dry_run: bool,
}

/// Re-run `resolve_finding_id` on every unlinked feedback entry and
/// atomically rewrite `feedback.jsonl`, preserving every input line.
///
/// See [`BackfillReport`] for what is counted and why.
fn backfill_linkage_inner(quorum_home: &std::path::Path) -> anyhow::Result<BackfillReport> {
    backfill_linkage_with_options(quorum_home, false)
}

/// # Errors
///
/// Anything that stops the backfill, before or during the rewrite (#758):
/// the review log or the lock cannot be opened, feedback.jsonl cannot be
/// read, a lookup fails, or the rewrite cannot be written. feedback.jsonl
/// is left as it was. A lock held by another process and a missing
/// feedback.jsonl are not errors: there is nothing to do.
fn backfill_linkage_with_options(
    quorum_home: &std::path::Path,
    dry_run: bool,
) -> anyhow::Result<BackfillReport> {
    use anyhow::Context;
    use fs2::FileExt;

    let feedback_path = quorum_home.join("feedback.jsonl");
    let mut report = BackfillReport {
        dry_run,
        ..Default::default()
    };

    // No feedback file yet (a fresh install, possibly with no state dir) is
    // nothing to link. Checked before the lock, which cannot be created in a
    // directory that does not exist (Codex on #779).
    if !feedback_path
        .try_exists()
        .with_context(|| format!("cannot check {}", feedback_path.display()))?
    {
        return Ok(report);
    }

    // #494: lock the sidecar, never the data file. The rewrite renames a
    // replacement over `feedback_path`, and an advisory lock held on the old
    // inode does not protect the path afterwards.
    let lock_path = quorum::file_util::sidecar_lock_path(&feedback_path);
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("cannot open the feedback lock {}", lock_path.display()))?;
    if let Err(e) = lock_file.try_lock_exclusive() {
        // Another process holds it: that one is doing the work. Any other
        // lock failure must surface, as in `rewrite_traces_preserving_lines`.
        if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            return Ok(report);
        }
        return Err(e).with_context(|| format!("cannot lock {}", lock_path.display()));
    }

    let content = match std::fs::read_to_string(&feedback_path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = lock_file.unlock();
            return Ok(report);
        }
        Err(e) => {
            let _ = lock_file.unlock();
            return Err(e).with_context(|| format!("cannot read {}", feedback_path.display()));
        }
    };

    // #480: keep every line. Parsed rows can be updated; unparseable ones are
    // carried through verbatim. Nothing is reconstructed from a filtered set,
    // so nothing can be silently dropped -- these are human judgements that
    // cannot be regenerated.
    enum Row {
        Parsed(Box<feedback::FeedbackEntry>),
        Raw(String),
    }
    let mut rows: Vec<Row> = Vec::new();
    for line in content.lines() {
        // Every line counts, blank ones included. Skipping before the
        // increment is what let blank lines vanish while `rows_in ==
        // rows_out` still passed -- the guard cannot see what it never
        // counted. A whitespace-only line is also evidence of a torn write,
        // which is exactly the thing worth not destroying.
        report.rows_in += 1;
        if line.trim().is_empty() {
            rows.push(Row::Raw(line.to_string()));
            continue;
        }
        match serde_json::from_str::<feedback::FeedbackEntry>(line) {
            Ok(e) => {
                *report
                    .by_provenance
                    .entry(format!("{:?}", e.provenance).to_lowercase())
                    .or_default() += 1;
                rows.push(Row::Parsed(Box::new(e)));
            }
            Err(_) => {
                report.unparseable += 1;
                rows.push(Row::Raw(line.to_string()));
            }
        }
    }

    let already_linked = rows
        .iter()
        .filter(|r| matches!(r, Row::Parsed(e) if e.finding_id.is_some()))
        .count();
    let parsed_total = rows.iter().filter(|r| matches!(r, Row::Parsed(_))).count();
    report.candidates = parsed_total - already_linked;

    // Nothing to link: the review log is not needed, so its state cannot
    // fail the run (quorum review of #758).
    if report.candidates == 0 {
        report.rows_out = report.rows_in;
        let _ = lock_file.unlock();
        return Ok(report);
    }
    let log = match review_log::ReviewLog::open_for_feedback(quorum_home) {
        Ok(log) => log,
        Err(e) => {
            let _ = lock_file.unlock();
            return Err(e);
        }
    };

    for row in &mut rows {
        let Row::Parsed(entry) = row else { continue };
        if entry.finding_id.is_some() {
            continue;
        }
        // #758: a lookup that failed is not "no match". Stop before the
        // rewrite rather than leave the rest of the file half-linked.
        match log.resolve_finding_id(&entry.file_path, &entry.finding_title) {
            Ok(Some(fid)) => {
                entry.finding_id = Some(fid);
                report.newly_linked += 1;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = lock_file.unlock();
                return Err(e.context("the finding id lookup in the review log failed"));
            }
        }
    }
    if dry_run || report.newly_linked == 0 {
        report.rows_out = report.rows_in;
        let _ = lock_file.unlock();
        return Ok(report);
    }

    // The rewrite runs under the lock; the lock is released either way.
    let rewrite = || -> anyhow::Result<usize> {
        let tmp_path = feedback_path.with_extension("jsonl.tmp");
        let mut buf = String::new();
        let mut written = 0usize;
        for row in &rows {
            let line = match row {
                Row::Parsed(e) => {
                    serde_json::to_string(e).context("cannot serialize a feedback entry")?
                }
                // #480: verbatim. A line we could not parse is still someone's
                // verdict, and re-emitting it unchanged is the only safe move.
                Row::Raw(raw) => raw.clone(),
            };
            buf.push_str(&line);
            buf.push('\n');
            written += 1;
        }

        // #526: refuse to shrink the corpus. This cannot currently fail --
        // the loop is one line out per line in -- which is exactly why it is
        // an assertion: a future refactor that filters here would otherwise
        // drop rows as silently as the one this replaces.
        anyhow::ensure!(
            written == report.rows_in,
            "refusing to write {written} row(s) when {} were read",
            report.rows_in
        );

        std::fs::write(&tmp_path, &buf)
            .with_context(|| format!("cannot write {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, &feedback_path)
            .with_context(|| format!("cannot rename {} over feedback.jsonl", tmp_path.display()))?;
        Ok(written)
    };
    let written = rewrite();
    let _ = lock_file.unlock();
    report.rows_out =
        written.with_context(|| format!("no changes made to {}", feedback_path.display()))?;
    Ok(report)
}

/// CLI entry point for `quorum backfill-linkage`.
fn run_backfill_linkage(opts: cli::BackfillLinkageOpts) -> i32 {
    let quorum_home = quorum_dir();

    // Pre-load counts for the summary.
    let feedback_path = quorum_home.join("feedback.jsonl");
    let store = feedback::FeedbackStore::new(feedback_path);
    let all_entries = match store.load_all() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: cannot read feedback: {e}");
            return 3;
        }
    };
    let total = all_entries.len();
    let already_linked = all_entries
        .iter()
        .filter(|e| e.finding_id.is_some())
        .count();
    drop(all_entries);

    let report = match backfill_linkage_with_options(&quorum_home, opts.dry_run) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("Error: {e:#}\nfeedback.jsonl was not rewritten.");
            return 3;
        }
    };
    let (newly_linked, candidates) = (report.newly_linked, report.candidates);
    if report.unparseable > 0 {
        eprintln!(
            "warning: {} unparseable line(s) preserved verbatim (#480)",
            report.unparseable
        );
    }

    let is_pipe = !std::io::IsTerminal::is_terminal(&std::io::stdout());
    let use_compact = output::should_use_compact(false);
    let use_json = opts.json || (is_pipe && !use_compact);

    if use_json {
        let payload = serde_json::json!({
            "total": total,
            "already_linked": already_linked,
            "candidates": candidates,
            "newly_linked": newly_linked,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap());
    } else if use_compact {
        println!(
            "backfill total={} already_linked={} candidates={} newly_linked={}",
            total, already_linked, candidates, newly_linked
        );
    } else {
        println!("Backfill linkage");
        println!("  Total feedback entries: {}", total);
        println!("  Already linked:         {}", already_linked);
        println!("  Candidates (unlinked):  {}", candidates);
        println!("  Newly linked:           {}", newly_linked);
    }
    0
}

/// Extract the previously-deployed logistic thresholds `(suppress, boost)` from
/// a loaded calibrator model, if it carries a logistic sub-model.
///
/// Pure and unit-testable. Returns `(None, None)` when the model is absent or
/// has no logistic sub-model. Used by `run_calibrate` to report prior-vs-candidate
/// threshold deltas (Phase 1 observability).
fn prior_thresholds(
    model: Option<&calibrator_model::CalibratorModel>,
) -> (Option<f64>, Option<f64>) {
    match model.and_then(|m| m.logistic_model.as_ref()) {
        Some(l) => (Some(l.suppress_threshold), Some(l.boost_threshold)),
        None => (None, None),
    }
}

/// CLI entry point for `quorum calibrate`.
fn run_calibrate(opts: cli::CalibrateOpts) -> i32 {
    if let Err(e) = opts.validate() {
        eprintln!("error: {e}");
        return 3;
    }

    let qhome = quorum_dir();

    let feedback_path = qhome.join("feedback.jsonl");
    let traces_path = qhome.join("calibrator_traces.jsonl");

    let feedback = match load_jsonl(&feedback_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 3;
        }
    };
    let traces = match load_jsonl(&traces_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 3;
        }
    };

    eprintln!(
        "Loaded {} feedback entries, {} trace entries",
        feedback.len(),
        traces.len(),
    );

    if opts.backfill_paths {
        let mut traces_mut = traces;
        let stats = quorum::calibrate::backfill_file_paths(&mut traces_mut, &feedback);
        eprintln!("\nBackfill results:");
        eprintln!("  already had file_path: {}", stats.already_present);
        eprintln!("  feedback (exact):      {}", stats.feedback_exact);
        eprintln!("  feedback (normalized): {}", stats.feedback_normalized);
        eprintln!("  precedent inferred:    {}", stats.precedent_inferred);
        eprintln!("  ambiguous (skipped):   {}", stats.ambiguous);
        eprintln!("  no match (skipped):    {}", stats.no_match);
        eprintln!("  total backfilled:      {}", stats.total_backfilled);

        if stats.total_backfilled == 0 {
            eprintln!("\nNo traces to backfill.");
            return 0;
        }

        if opts.dry_run {
            eprintln!("\n(dry run -- no files written)");
            return 0;
        }

        // Atomic write: backup original, write new
        let bak_path = traces_path.with_extension("jsonl.bak");
        if let Err(e) = std::fs::copy(&traces_path, &bak_path) {
            eprintln!("error: failed to create backup: {e}");
            return 3;
        }
        eprintln!("Backup: {}", bak_path.display());

        let report = match rewrite_traces_preserving_lines(&traces_path, &traces_mut) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: {e}");
                return 3;
            }
        };
        if report.declined {
            eprintln!(
                "another process holds the trace lock; no changes made to {}",
                traces_path.display()
            );
            return 0;
        }
        if report.unparseable > 0 {
            eprintln!(
                "warning: {} unparseable line(s) preserved verbatim",
                report.unparseable
            );
        }
        eprintln!("Rows: {} in, {} out", report.rows_in, report.rows_out);
        eprintln!("Wrote {}", traces_path.display());
        return 0;
    }

    let filter = quorum::calibrate::JoinFilter {
        quorum_version: opts.trace_version.clone(),
        clean_only: opts.clean_only,
        repo: opts.trace_repo.clone(),
        commit_sha: opts.trace_commit.clone(),
        run_id: opts.trace_run_id.clone(),
    };
    let disable_fuzzy = opts.disable_fuzzy
        || std::env::var("QUORUM_DISABLE_FUZZY_MATCHING")
            .ok()
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);
    let (samples, join_stats) = quorum::calibrate::join_feedback_and_traces_with_options(
        &feedback,
        &traces,
        &filter,
        disable_fuzzy,
    );
    let positives = samples.iter().filter(|(_, l)| *l).count();
    let negatives = samples.len() - positives;

    eprintln!(
        "Joined corpus: {} samples ({} TP/partial, {} FP)",
        samples.len(),
        positives,
        negatives,
    );
    eprintln!("\nJoin strategy breakdown:");
    eprintln!("  exact (raw):        {}", join_stats.exact_raw);
    eprintln!("  exact (normalized): {}", join_stats.exact_normalized);
    eprintln!("  path (normalized):  {}", join_stats.path_normalized);
    eprintln!("  suffix matched:     {}", join_stats.suffix_matched);
    eprintln!("  fuzzy (same-file):  {}", join_stats.fuzzy_same_file);
    eprintln!("  title-only (raw):   {}", join_stats.raw_title_only);
    eprintln!("  title-only (norm):  {}", join_stats.normalized_title_only);
    eprintln!("  ambiguous skipped:  {}", join_stats.ambiguous_skipped);
    eprintln!("  below threshold:    {}", join_stats.below_threshold);
    eprintln!("  unmatched:          {}", join_stats.unmatched);

    // The deployed model, loaded once: a damaged file fails the run here and
    // is never read as "nothing deployed" (#757), which would drop a deployed
    // logistic and real_score without a word.
    let deployed_model_path = qhome.join("calibrator_model.toml");
    let Some(deployed_model) = state_file_or_report(
        quorum::calibrator_model::CalibratorModel::load_from(&deployed_model_path),
    ) else {
        return 3;
    };

    // Compute composite model from feedback
    let mut composite_model = quorum::calibrate::compute_calibrator_model(&feedback);

    // #748: the feedback-trained score that decides "disputed". It needs only
    // feedback rows, not joined traces, so it trains even when the join is empty.
    // computed_at of a deployed logistic carried forward below; its rate maps
    // must not be refreshed under it (codex on #749).
    let mut carried_logistic_at: Option<String> = None;
    if let Some(m) = composite_model.as_mut() {
        let entries: Vec<quorum::feedback::FeedbackEntry> = feedback
            .iter()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect();
        m.real_score = quorum::real_score::train(&entries, &chrono::Utc::now().to_rfc3339());
        // Keep what is deployed when this run cannot replace it: the old
        // logistic stays in shadow, and a failed retrain (too few verdicts)
        // must not drop a working real_score.
        if let Some(mut prior) = deployed_model.clone() {
            // The decision stacker was removed (#748): a deployed
            // `[real_score.decision]` is never serialized, so the new model
            // file has none, and the run says so.
            if prior
                .real_score
                .as_ref()
                .is_some_and(|r| r.retired_decision.is_some())
            {
                eprintln!(
                    "Real score: the removed decision stacker ([real_score.decision]) is not \
                     carried into the new model"
                );
            }
            let real_score = m.real_score.take().or(prior.real_score.take());
            // The deployed logistic reads the maps it was trained with
            // (word_lor, rates, global prior); keep that state whole rather
            // than pairing its coefficients with fresh maps (CodeRabbit on #749).
            if m.logistic_model.is_none() && prior.logistic_model.is_some() {
                carried_logistic_at = prior.logistic_model.as_ref().map(|l| l.computed_at.clone());
                *m = prior;
            }
            m.real_score = real_score;
        }
        match &m.real_score {
            Some(rs) => eprintln!(
                "Real score: trained on {} verdicts ({} fp); disputes below P(real) {:.3}",
                rs.n_samples, rs.n_false, rs.threshold
            ),
            None => eprintln!(
                "Real score: not trained (needs {} tp/wontfix/fp verdicts with both outcomes)",
                quorum::real_score::MIN_SAMPLES
            ),
        }
    }

    // Feature importance diagnostics (early exit when --feature-importance)
    if opts.feature_importance {
        if let Some(ref model) = composite_model {
            let joined = quorum::calibrate::extract_joined_samples(
                &feedback,
                &traces,
                model,
                &filter,
                disable_fuzzy,
            );
            if joined.is_empty() {
                eprintln!("No joined samples available for feature importance.");
                return 0;
            }
            let refs: Vec<&quorum::calibrate::JoinedSample> = joined.iter().collect();
            let stats = quorum::calibrate::compute_fold_local_stats(&refs);
            let expanded: Vec<(quorum::calibrate::ExpandedFeatures, bool)> = joined
                .iter()
                .map(|s| quorum::calibrate::extract_single_expanded(s, &stats))
                .collect();
            let n_fp = expanded.iter().filter(|(_, l)| *l).count();
            let n_tp = expanded.len() - n_fp;
            let baseline = n_fp as f64 / expanded.len() as f64;

            eprintln!("Feature importance ({} FP, {} non-FP):", n_fp, n_tp);
            let scores = quorum::calibrate::feature_importance_scores(&expanded);
            let names = quorum::calibrate::ExpandedFeatures::feature_names();
            for (idx, ap) in &scores {
                let lift = ap - baseline;
                let marker = if lift < 0.02 {
                    "  [below threshold]"
                } else {
                    ""
                };
                eprintln!(
                    "  {:35} AP={:.4}  (lift {:+.4}){}",
                    names[*idx], ap, lift, marker
                );
            }
        } else {
            eprintln!(
                "No composite model available (insufficient feedback for feature importance)."
            );
        }
        return 0;
    }

    // Learn weights from data when requested
    if opts.learn_weights
        && let Some(ref mut model) = composite_model
    {
        // Try logistic calibrator first
        let joined = quorum::calibrate::extract_joined_samples(
            &feedback,
            &traces,
            model,
            &filter,
            disable_fuzzy,
        );

        // Prior thresholds and prior->candidate deltas come from the deployed
        // model loaded at the top of run_calibrate: composite_model is built
        // fresh from feedback (its logistic_model is None), so it has none.
        let (prior_suppress, prior_boost) = prior_thresholds(deployed_model.as_ref());

        // #459: the id-vs-text split. Reported unconditionally, including
        // when it is 0 -- a silent zero is exactly what this issue exists to
        // make visible.
        let (id_joins, text_joins) = quorum::calibrate::join_tier_counts(&joined);
        let id_pct = if joined.is_empty() {
            0.0
        } else {
            100.0 * id_joins as f64 / joined.len() as f64
        };
        eprintln!(
            "\nTraining join tiers: {} by id ({:.1}%), {} by text cascade",
            id_joins, id_pct, text_joins
        );

        match quorum::calibrate::learn_logistic(&joined, 5) {
            Some(result) => {
                eprintln!(
                    "\nLogistic model ({} FP, {} non-FP, 5-fold GroupKFold):",
                    result.n_fp,
                    result.n_samples - result.n_fp
                );
                eprintln!(
                    "  Selected features ({}/{}): {:?}",
                    result.selected_feature_names.len(),
                    quorum::calibrate::ExpandedFeatures::feature_names().len(),
                    result.selected_feature_names
                );
                eprintln!("  AP (OOF):      {:.4}", result.ap_score);
                eprintln!("  AP (baseline): {:.4}", result.baseline_ap);
                eprintln!(
                    "  Lift:          {:+.4}",
                    result.ap_score - result.baseline_ap
                );
                eprintln!(
                    "  FP recall @ 99% TP recall: {:.4}",
                    result.fp_recall_at_99_tp_recall
                );
                // Phase 1 is observability-first: there is NO hold guard yet, so
                // the deployed value is ALWAYS the freshly-computed candidate.
                // The label makes that explicit so nobody assumes a guard is
                // gating deployment. The [prior ...] bracket is omitted on first
                // run (no prior model on disk).
                let suppress_delta = prior_suppress.map(|p| result.suppress_threshold - p);
                let boost_delta = prior_boost.map(|p| result.boost_threshold - p);

                match prior_suppress {
                    Some(p) => eprintln!(
                        "  Suppress threshold: {:.4} deployed (= candidate; no hold guard in Phase 1)  [prior {:.4}, d={:+.4}]",
                        result.suppress_threshold,
                        p,
                        result.suppress_threshold - p
                    ),
                    None => eprintln!(
                        "  Suppress threshold: {:.4} deployed (= candidate; no hold guard in Phase 1)",
                        result.suppress_threshold
                    ),
                }
                match prior_boost {
                    Some(p) => eprintln!(
                        "  Boost threshold:    {:.4} deployed (= candidate; no hold guard in Phase 1)  [prior {:.4}, d={:+.4}]",
                        result.boost_threshold,
                        p,
                        result.boost_threshold - p
                    ),
                    None => eprintln!(
                        "  Boost threshold:    {:.4} deployed (= candidate; no hold guard in Phase 1)",
                        result.boost_threshold
                    ),
                }

                tracing::info!(
                    threshold = "suppress",
                    prior = ?prior_suppress,
                    candidate = result.suppress_threshold,
                    deployed = result.suppress_threshold,
                    delta = ?suppress_delta,
                    "threshold report"
                );
                tracing::info!(
                    threshold = "boost",
                    prior = ?prior_boost,
                    candidate = result.boost_threshold,
                    deployed = result.boost_threshold,
                    delta = ?boost_delta,
                    "threshold report"
                );

                let lm = quorum::calibrator_model::LogisticModel {
                    computed_at: chrono::Utc::now().to_rfc3339(),
                    n_samples: result.n_samples,
                    n_fp: result.n_fp,
                    selected_features: result.selected_feature_names,
                    coefficients: result.coefficients,
                    intercept: result.intercept,
                    feature_means: result.feature_means,
                    feature_stddevs: result.feature_stddevs,
                    suppress_threshold: result.suppress_threshold,
                    boost_threshold: result.boost_threshold,
                    ap_score: result.ap_score,
                    fp_recall_at_99_tp_recall: result.fp_recall_at_99_tp_recall,
                    baseline_ap: result.baseline_ap,
                };
                model.logistic_model = Some(lm);
                eprintln!("  -> Logistic model applied");
            }
            None => {
                eprintln!("\n  Logistic model: insufficient data or no improvement over baseline.");
                eprintln!("  Falling back to grid search...");

                // Fallback: existing grid search
                let features = quorum::calibrate::extract_join_features(
                    &feedback,
                    &traces,
                    model,
                    &filter,
                    disable_fuzzy,
                );
                match quorum::calibrate::learn_weights(&features, 5) {
                    Some(result) => {
                        let mean_cv_auc = if result.fold_aucs.is_empty() {
                            0.0
                        } else {
                            result.fold_aucs.iter().sum::<f64>() / result.fold_aucs.len() as f64
                        };
                        let lift = result.pr_auc - result.baseline_auc;
                        eprintln!("\nWeight learning ({} samples):", features.len());
                        eprintln!(
                            "  score={:.2}  word_lor={:.2}  family_fp_inv={:.2}  language_fp_inv={:.2}",
                            result.weights.score,
                            result.weights.word_lor,
                            result.weights.family_fp_inv,
                            result.weights.language_fp_inv,
                        );
                        eprintln!("  PR-AUC (full):     {:.4}", result.pr_auc);
                        eprintln!("  PR-AUC (baseline): {:.4}", result.baseline_auc);
                        eprintln!("  PR-AUC (5-fold):   {:.4}", mean_cv_auc);
                        eprintln!("  Lift over baseline: {:.4}", lift);
                        eprintln!(
                            "  Fold stability:    {}",
                            if result.stable {
                                "stable (all folds within 20%)"
                            } else {
                                "UNSTABLE (fold weights diverge >20%)"
                            }
                        );
                        let min_lift = 0.005;
                        if lift < min_lift {
                            eprintln!("  -> No improvement over baseline (lift < {min_lift})");
                        } else if result.stable {
                            model.weights = result.weights;
                            model.meta.learned_weights = Some(true);
                            eprintln!("  -> Weights applied to model");
                        } else {
                            eprintln!("  -> Using hardcoded weights (unstable folds)");
                        }
                    }
                    None => {
                        eprintln!(
                            "\nWeight learning: skipped (need >=50 samples, have {})",
                            features.len()
                        );
                    }
                }
            }
        }
    }

    let scoring_samples = if let Some(ref model) = composite_model {
        eprintln!(
            "\nComposite model: {} word_lor entries, {} family rates, {} language rates",
            model.word_lor.len(),
            model.family_fp_rate.len(),
            model.language_fp_rate.len(),
        );
        quorum::calibrate::rescore_samples_with_model(
            &feedback,
            &traces,
            model,
            &filter,
            disable_fuzzy,
        )
    } else {
        eprintln!("\nComposite model: not computed (no eligible feedback)");
        samples.clone()
    };

    let mut config = quorum::calibrate::compute_thresholds(
        &scoring_samples,
        opts.suppress_precision,
        opts.boost_precision,
    );
    if composite_model.is_some() {
        config.composite_model = true;
    }

    // Print summary
    println!("--- Calibrator Threshold Report ---");
    println!("Corpus size:    {}", samples.len());
    println!("Class balance:  {} TP, {} FP", positives, negatives);
    println!(
        "Precision targets: suppress={:.2}, boost={:.2}",
        opts.suppress_precision, opts.boost_precision
    );
    println!();

    if let Some(ref s) = config.suppress {
        println!(
            "Suppress: threshold={:.4} (precision_target={:.2})",
            s.threshold, s.precision_target
        );
    } else {
        println!("Suppress: not computed (insufficient data or precision target unachievable)");
    }

    if let Some(ref b) = config.boost {
        println!(
            "Boost:    threshold={:.4} (precision_target={:.2})",
            b.threshold, b.precision_target
        );
    } else {
        println!("Boost:    not computed (insufficient data or precision target unachievable)");
    }

    // Populate rate maps from full corpus stats
    {
        let joined_for_maps = composite_model.as_ref().map(|model| {
            quorum::calibrate::extract_joined_samples(
                &feedback,
                &traces,
                model,
                &filter,
                disable_fuzzy,
            )
        });
        let still_carried = composite_model
            .as_ref()
            .and_then(|m| m.logistic_model.as_ref())
            .is_some_and(|l| carried_logistic_at.as_deref() == Some(l.computed_at.as_str()));
        if let (Some(model), Some(joined)) = (&mut composite_model, joined_for_maps)
            && !joined.is_empty()
            && !still_carried
        {
            let refs: Vec<&quorum::calibrate::JoinedSample> = joined.iter().collect();
            let all_stats = quorum::calibrate::compute_fold_local_stats(&refs);
            quorum::calibrate::store_rate_maps_in_model(model, &all_stats);
            eprintln!(
                "Rate maps: {} categories, {} severities, {} models, {} files",
                model.category_fp_rate_map.as_ref().map_or(0, |m| m.len()),
                model.severity_fp_rate.as_ref().map_or(0, |m| m.len()),
                model.model_fp_rate.as_ref().map_or(0, |m| m.len()),
                model.file_fp_rate.as_ref().map_or(0, |m| m.len()),
            );
        }
    }

    let has_logistic = composite_model
        .as_ref()
        .is_some_and(|m| m.logistic_model.is_some() || m.real_score.is_some());
    // #748: with no model of its own (no eligible feedback), this run would
    // leave the deployed file alone, removed stacker included. Rewrite it
    // as it is: `[real_score.decision]` is never serialized (CodeRabbit on
    // #819).
    let legacy_rewrite = deployed_model.as_ref().filter(|m| {
        composite_model.is_none()
            && m.real_score
                .as_ref()
                .is_some_and(|r| r.retired_decision.is_some())
    });
    let model_out = composite_model.as_ref().or(legacy_rewrite);

    if opts.dry_run {
        eprintln!("\n(dry run -- no file written)");
    } else if config.suppress.is_none()
        && config.boost.is_none()
        && !has_logistic
        && legacy_rewrite.is_none()
    {
        eprintln!("\nNo thresholds computed (insufficient data). Existing config preserved.");
    } else {
        // Serialize and check everything, then stage both files before
        // replacing either (#757): a failure before the renames leaves the
        // deployed pair as it was. See `write_all_atomic` for what a failed
        // rename can still do.
        let Some(files) = state_file_or_report(calibrate_outputs(&qhome, model_out, &config))
        else {
            return 3;
        };
        let Some(()) = state_file_or_report(quorum::calibrator_files::write_all_atomic(&files))
        else {
            return 3;
        };
        for (path, _) in &files {
            eprintln!("Wrote {}", path.display());
        }
        if legacy_rewrite.is_some() {
            eprintln!(
                "Real score: rewrote calibrator_model.toml without the removed decision stacker \
                 ([real_score.decision]); nothing else in it changed"
            );
        }
        if config.suppress.is_none() && config.boost.is_none() {
            eprintln!(
                "No thresholds computed; kept {}",
                qhome.join("calibrator_thresholds.toml").display()
            );
        }
    }

    0
}

#[cfg(test)]
mod threshold_loading_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn config_loads_thresholds_from_toml_into_calibrator() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("calibrator_thresholds.toml");
        std::fs::write(
            &path,
            "[suppress]\nprecision_target = 0.95\nthreshold = 0.30\n\n[boost]\nprecision_target = 0.85\nthreshold = 0.78\n",
        )
        .unwrap();
        let tc = quorum::threshold_config::ThresholdConfig::load_from(&path).unwrap();
        assert!(tc.is_some(), "TOML should load successfully");
        let tc = tc.unwrap();

        let calibrator_config = calibrator::CalibratorConfig {
            suppress_threshold: tc.suppress.map(|p| p.threshold),
            boost_threshold: tc.boost.map(|p| p.threshold),
            ..Default::default()
        };

        assert!(
            (calibrator_config.suppress_threshold.unwrap() - 0.30).abs() < 1e-9,
            "suppress_threshold should be loaded from TOML"
        );
        assert!(
            (calibrator_config.boost_threshold.unwrap() - 0.78).abs() < 1e-9,
            "boost_threshold should be loaded from TOML"
        );
    }

    #[test]
    fn missing_toml_leaves_config_at_defaults() {
        let dir = TempDir::new().unwrap();
        let tc = quorum::threshold_config::ThresholdConfig::load_from(
            &dir.path().join("calibrator_thresholds.toml"),
        )
        .unwrap();
        assert!(tc.is_none());

        let config = calibrator::CalibratorConfig::default();
        assert!(config.suppress_threshold.is_none());
        assert!(config.boost_threshold.is_none());
        assert!(config.force_threshold.is_none());
    }

    #[test]
    fn force_threshold_env_override_applies() {
        let mut config = calibrator::CalibratorConfig::default();
        // Simulate QUORUM_FORCE_THRESHOLD env var parsing
        let force_val = "0.65";
        if let Ok(t) = force_val.parse::<f64>() {
            config.force_threshold = Some(t);
        }
        assert!(
            (config.force_threshold.unwrap() - 0.65).abs() < 1e-9,
            "force_threshold should be set from parsed env value"
        );
    }
}

#[cfg(test)]
mod deep_tool_root_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn deep_tool_root_uses_files_project_root_not_cwd() {
        // Create a fake project with a Cargo.toml marker and a source file.
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("proj");
        let src = project.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(project.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let file = src.join("lib.rs");
        std::fs::write(&file, "").unwrap();

        // Helper must return project root, NOT current_dir.
        let root = deep_tool_root(&file);
        assert_eq!(root, project, "tool root should match file's project root");
    }
}

#[cfg(test)]
mod feedback_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn feedback_records_tp_verdict() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _output) = run_feedback_inner(
            "src/auth.rs",
            "SQL injection",
            "tp",
            "Fixed with params",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("SQL injection"));
        assert!(contents.contains("\"verdict\":\"tp\""));
        assert!(contents.contains("src/auth.rs"));
    }

    #[test]
    fn feedback_invalid_verdict_returns_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, output) = run_feedback_inner(
            "src/auth.rs",
            "SQL injection",
            "maybe",
            "Not sure",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 3);
        assert!(output.contains("Invalid verdict"));
    }

    #[test]
    fn feedback_provenance_is_human() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _) = run_feedback_inner(
            "src/auth.rs",
            "SQL injection",
            "tp",
            "Real issue",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"provenance\":\"human\""));
    }

    #[test]
    fn feedback_provenance_post_fix() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _) = run_feedback_inner(
            "src/auth.rs",
            "SQL injection",
            "tp",
            "Fixed in this branch",
            None,
            None,
            None,
            None,
            None,
            Some(feedback::Provenance::PostFix),
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"provenance\":\"post_fix\""));
    }

    #[test]
    fn feedback_category_defaults_to_blank_not_manual() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _) = run_feedback_inner(
            "src/auth.rs",
            "Test finding",
            "fp",
            "Not real",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        let contents = std::fs::read_to_string(&path).unwrap();
        // #499: an omitted --category records blank. "manual" parsed as a
        // real Maintainability category and false-matched every genuine
        // Maintainability precedent; blank correctly matches nothing.
        assert!(contents.contains("\"finding_category\":\"\""));
        assert!(!contents.contains("manual"));
    }

    #[test]
    fn feedback_output_contains_key_fields() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (_, output) = run_feedback_inner(
            "src/auth.rs",
            "SQL injection",
            "tp",
            "Fixed",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert!(output.contains("tp"));
        assert!(output.contains("src/auth.rs"));
        assert!(output.contains("SQL injection"));
    }

    #[test]
    fn feedback_json_output_parseable() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, output) = run_feedback_inner(
            "src/auth.rs",
            "SQL injection",
            "fp",
            "Not a real issue",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        // In test environment stdout is not a TTY, so output should be JSON
        if output.starts_with('{') {
            let v: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(v["verdict"], "fp");
            assert_eq!(v["file_path"], "src/auth.rs");
            assert_eq!(v["finding_title"], "SQL injection");
            assert!(v["total"].is_number());
        }
    }

    #[test]
    fn feedback_with_model() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _) = run_feedback_inner(
            "src/auth.rs",
            "Test finding",
            "tp",
            "Real",
            Some("gpt-5.4"),
            None,
            None,
            None,
            None,
            None,
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("gpt-5.4"));
    }

    #[test]
    fn feedback_cli_records_context_misleading_with_blamed_chunks() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _) = run_feedback_inner(
            "src/auth.rs",
            "Missing null check",
            "context_misleading",
            "Injected context described v1 API, code uses v2",
            None,
            Some("chunk-abc,chunk-def"),
            None,
            None, // fp_kind
            None, // in_diff
            None, // provenance
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 0);
        let contents = std::fs::read_to_string(&path).unwrap();
        // Serialized struct variant: {"context_misleading":{"blamed_chunk_ids":[...]}}
        assert!(
            contents.contains("context_misleading"),
            "verdict tag missing; got: {}",
            contents
        );
        assert!(
            contents.contains("chunk-abc"),
            "first chunk id missing; got: {}",
            contents
        );
        assert!(
            contents.contains("chunk-def"),
            "second chunk id missing; got: {}",
            contents
        );

        // Round-trip through the store to assert exact structure.
        let store = feedback::FeedbackStore::new(path);
        let all = store.load_all().unwrap();
        assert_eq!(all.len(), 1);
        match &all[0].verdict {
            feedback::Verdict::ContextMisleading { blamed_chunk_ids } => {
                assert_eq!(
                    blamed_chunk_ids,
                    &vec!["chunk-abc".to_string(), "chunk-def".to_string()]
                );
            }
            other => panic!("expected ContextMisleading, got {:?}", other),
        }
    }

    #[test]
    fn feedback_cli_rejects_empty_entry_in_blamed_chunks() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, output) = run_feedback_inner(
            "src/auth.rs",
            "Missing null check",
            "context_misleading",
            "r",
            None,
            Some("a,,b"),
            None,
            None, // fp_kind
            None, // in_diff
            None, // provenance
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(exit_code, 3, "expected tool error on malformed chunk list");
        assert!(
            output.to_lowercase().contains("empty"),
            "error must mention empty entry; got: {}",
            output
        );
        // Nothing should have been written.
        assert!(!path.exists() || std::fs::read_to_string(&path).unwrap().is_empty());
    }

    #[test]
    fn feedback_cli_context_misleading_with_no_blamed_chunks_uses_empty_vec() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feedback.jsonl");
        let (exit_code, _) = run_feedback_inner(
            "src/auth.rs",
            "Missing null check",
            "context_misleading",
            "No specific chunks identified",
            None,
            None, // user omitted --blamed-chunks entirely
            None,
            None, // fp_kind
            None, // in_diff
            None, // provenance
            false,
            &path,
            None, // finding_id_override
            Some(dir.path()),
            None,
        );
        assert_eq!(
            exit_code, 0,
            "omitted --blamed-chunks must succeed with an empty default"
        );

        let store = feedback::FeedbackStore::new(path);
        let all = store.load_all().unwrap();
        assert_eq!(all.len(), 1);
        match &all[0].verdict {
            feedback::Verdict::ContextMisleading { blamed_chunk_ids } => {
                assert!(
                    blamed_chunk_ids.is_empty(),
                    "absent flag must produce empty Vec, not populate with a placeholder"
                );
            }
            other => panic!("expected ContextMisleading, got {:?}", other),
        }
    }
}

#[cfg(test)]
mod join_health_tests {
    use super::*;
    use tempfile::TempDir;

    /// Write `content` (already JSONL-formatted) to `dir/<name>` for the
    /// fixture-driven format_join_health tests. Builders rather than
    /// inline JSON literals so test intent reads top-to-bottom.
    fn write_jsonl(dir: &std::path::Path, name: &str, lines: &[&str]) {
        let path = dir.join(name);
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn join_health_empty_dir_reports_no_feedback() {
        let dir = TempDir::new().unwrap();
        let out = format_join_health(dir.path());
        assert!(out.contains("Linkage health"));
        assert!(out.contains("Reviews: 0"));
        assert!(out.contains("Feedback: 0"));
        assert!(out.contains("(no feedback entries)"));
    }

    #[test]
    fn join_health_below_85_percent_emits_fallback_banner() {
        let dir = TempDir::new().unwrap();
        // 1 review with 1 finding_id; 2 feedback entries (1 linked, 1 legacy).
        // Linkage = 50% → below threshold.
        write_jsonl(
            dir.path(),
            "reviews.jsonl",
            &[
                r#"{"run_id":"R1","timestamp":"2026-01-01T00:00:00Z","quorum_version":"0.1","repo":null,"invoked_from":"tty","model":"gpt","files_reviewed":1,"lines_added":null,"lines_removed":null,"findings_by_severity":{"critical":0,"high":0,"medium":0,"low":0,"info":0},"tokens_in":0,"tokens_out":0,"duration_ms":0,"finding_ids":["FID-LINKED"]}"#,
            ],
        );
        write_jsonl(
            dir.path(),
            "feedback.jsonl",
            &[
                r#"{"file_path":"x.rs","finding_title":"t","finding_category":"c","verdict":"tp","reason":"r","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human","finding_id":"FID-LINKED"}"#,
                r#"{"file_path":"y.rs","finding_title":"t","finding_category":"c","verdict":"fp","reason":"r","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human"}"#,
            ],
        );

        let out = format_join_health(dir.path());
        assert!(out.contains("Reviews: 1 with 1 findings"), "got:\n{out}");
        assert!(
            out.contains("Feedback: 2 entries (1 linked, 1 unlinked legacy)"),
            "got:\n{out}"
        );
        assert!(out.contains("50%"), "rate must show as 50%: got:\n{out}");
        assert!(
            out.contains("below 85% threshold"),
            "fallback banner missing: got:\n{out}"
        );
    }

    #[test]
    fn join_health_surfaces_review_log_read_error_instead_of_silent_zeros() {
        // Regression: ensure format_join_health surfaces storage errors
        // rather than silently reporting "0 reviews". Write corrupt data
        // to quorum.db and block recovery by placing a directory at the
        // backup path so rename fails and the corrupt file persists.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("quorum.db"), b"not a database").unwrap();
        std::fs::create_dir(dir.path().join("quorum.db.corrupt")).unwrap();

        let out = format_join_health(dir.path());
        assert!(
            out.to_lowercase().contains("error"),
            "must surface read failure; got:\n{out}"
        );
        assert!(
            !out.contains("Reviews: 0 with"),
            "must not falsely report empty dataset; got:\n{out}"
        );
    }

    #[test]
    fn join_health_rate_below_85_that_rounds_to_85_still_shows_fallback() {
        // Regression: rate-then-round comparison gives a false pass at the
        // 85% gate. 169 linked + 31 unlinked = 200 entries → exactly 84.5%
        // linkage. Rust's f64::round is round-half-away-from-zero, so
        // (84.5).round() == 85.0. The threshold check must compare the
        // unrounded rate, not the rendered integer percent.
        let dir = TempDir::new().unwrap();
        let ids: Vec<String> = (0..169).map(|i| format!("\"FID-{i}\"")).collect();
        let id_array = format!("[{}]", ids.join(","));
        write_jsonl(
            dir.path(),
            "reviews.jsonl",
            &[&format!(
                r#"{{"run_id":"R1","timestamp":"2026-01-01T00:00:00Z","quorum_version":"0.1","repo":null,"invoked_from":"tty","model":"gpt","files_reviewed":1,"lines_added":null,"lines_removed":null,"findings_by_severity":{{"critical":0,"high":0,"medium":0,"low":0,"info":0}},"tokens_in":0,"tokens_out":0,"duration_ms":0,"finding_ids":{}}}"#,
                id_array
            )],
        );
        let mut fb_lines: Vec<String> = (0..169).map(|i| {
            format!(r#"{{"file_path":"x.rs","finding_title":"t","finding_category":"c","verdict":"tp","reason":"r","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human","finding_id":"FID-{}"}}"#, i)
        }).collect();
        for _ in 0..31 {
            fb_lines.push(r#"{"file_path":"y.rs","finding_title":"t","finding_category":"c","verdict":"fp","reason":"r","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human"}"#.to_string());
        }
        let fb_refs: Vec<&str> = fb_lines.iter().map(|s| s.as_str()).collect();
        write_jsonl(dir.path(), "feedback.jsonl", &fb_refs);

        let out = format_join_health(dir.path());
        assert!(
            out.contains("below 85% threshold"),
            "84.5% must trigger fallback banner; got:\n{out}"
        );
    }

    #[test]
    fn join_health_at_or_above_85_percent_omits_fallback_banner() {
        let dir = TempDir::new().unwrap();
        // 9 linked + 1 legacy = 90% linkage, above threshold.
        let mut review_ids = String::from("[");
        for i in 0..9 {
            if i > 0 {
                review_ids.push(',');
            }
            review_ids.push_str(&format!("\"FID-{}\"", i));
        }
        review_ids.push(']');
        write_jsonl(
            dir.path(),
            "reviews.jsonl",
            &[&format!(
                r#"{{"run_id":"R1","timestamp":"2026-01-01T00:00:00Z","quorum_version":"0.1","repo":null,"invoked_from":"tty","model":"gpt","files_reviewed":1,"lines_added":null,"lines_removed":null,"findings_by_severity":{{"critical":0,"high":0,"medium":0,"low":0,"info":0}},"tokens_in":0,"tokens_out":0,"duration_ms":0,"finding_ids":{}}}"#,
                review_ids
            )],
        );

        let mut fb_lines: Vec<String> = (0..9).map(|i| {
            format!(r#"{{"file_path":"x.rs","finding_title":"t","finding_category":"c","verdict":"tp","reason":"r","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human","finding_id":"FID-{}"}}"#, i)
        }).collect();
        fb_lines.push(r#"{"file_path":"y.rs","finding_title":"t","finding_category":"c","verdict":"fp","reason":"r","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human"}"#.to_string());
        let fb_refs: Vec<&str> = fb_lines.iter().map(|s| s.as_str()).collect();
        write_jsonl(dir.path(), "feedback.jsonl", &fb_refs);

        let out = format_join_health(dir.path());
        assert!(out.contains("90%"), "rate must show as 90%: got:\n{out}");
        assert!(
            !out.contains("below 85% threshold"),
            "must NOT show fallback banner at 90%: got:\n{out}"
        );
        assert!(
            out.contains("per-finding precision math active"),
            "got:\n{out}"
        );
    }
}

#[cfg(test)]
mod backfill_linkage_tests {
    use super::*;
    use tempfile::TempDir;

    /// Create a test environment with a SQLite DB containing a review record
    /// with finding metadata, and a feedback.jsonl with an unlinked entry.
    fn setup_backfill_env() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let qhome = dir.path().to_path_buf();

        // Initialize SQLite storage and record a review with finding metadata.
        let conn = quorum::storage::initialize(&qhome).unwrap();
        let log = review_log::ReviewLog::with_storage(conn);
        let record = review_log::ReviewRecord {
            run_id: review_log::ReviewRecord::new_ulid(),
            timestamp: chrono::Utc::now(),
            quorum_version: "0.1".into(),
            repo: None,
            invoked_from: "test".into(),
            model: "test".into(),
            files_reviewed: 1,
            lines_added: None,
            lines_removed: None,
            findings_by_severity: review_log::SeverityCounts::default(),
            suppressed_by_rule: std::collections::HashMap::new(),
            tokens_in: 0,
            tokens_out: 0,
            tokens_cache_read: 0,
            duration_ms: 0,
            flags: review_log::Flags {
                deep: false,
                parallel_n: 1,
                ensemble: false,
            },
            mode: None,
            context: review_log::ContextTelemetry::default(),
            finding_ids: vec!["FIND1".into()],
        };
        let meta = vec![review_log::FindingMeta {
            id: "FIND1".into(),
            title: "SQL injection risk".into(),
            file_path: "src/auth.rs".into(),
            rule_id: None,
            ..Default::default()
        }];
        log.record_with_meta(&record, &meta).unwrap();

        // Write a feedback.jsonl with one unlinked entry that should match.
        let fb_path = qhome.join("feedback.jsonl");
        let fb_line = r#"{"file_path":"src/auth.rs","finding_title":"SQL injection risk","finding_category":"security","verdict":"tp","reason":"fixed","model":null,"timestamp":"2026-01-01T00:00:00Z","provenance":"human"}"#;
        std::fs::write(&fb_path, format!("{fb_line}\n")).unwrap();

        (dir, qhome)
    }

    // ── #549: calibrator_traces.jsonl, same three hazards ───────────────

    fn trace_line(title: &str) -> String {
        format!(
            r#"{{"finding_title":"{title}","finding_category":"security","tp_weight":1.0,"fp_weight":0.0,"wontfix_weight":0.0,"full_suppress_weight":0.0,"soft_fp_weight":0.0,"matched_precedents":[],"action":null,"input_severity":"medium","output_severity":"medium"}}"#
        )
    }

    /// #549 / #480 shape: `load_jsonl` drops unparseable lines, and rebuilding
    /// the file from parsed rows deleted them permanently.
    #[test]
    fn trace_rewrite_preserves_unparseable_lines() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("calibrator_traces.jsonl");
        let junk = r#"{"finding_title":"torn mid-writ"#;
        std::fs::write(
            &path,
            format!("{}\n{junk}\n{}\n", trace_line("a"), trace_line("b")),
        )
        .unwrap();

        let repl: Vec<serde_json::Value> = vec![
            serde_json::from_str(&trace_line("a-new")).unwrap(),
            serde_json::from_str(&trace_line("b-new")).unwrap(),
        ];
        let report = rewrite_traces_preserving_lines(&path, &repl).unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains(junk),
            "unparseable line must survive:\n{after}"
        );
        assert!(
            after.contains("a-new") && after.contains("b-new"),
            "parsed rows replaced"
        );
        assert_eq!(report.unparseable, 1);
        assert_eq!(report.rows_in, report.rows_out);
        assert_eq!(report.rows_in, 3);
    }

    /// Blank lines count too -- the defect the quorum review found in the
    /// feedback fix was a skip that preceded the counter, so the guard could
    /// not see what it dropped.
    #[test]
    fn trace_rewrite_preserves_blank_lines_and_counts_them() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("calibrator_traces.jsonl");
        std::fs::write(
            &path,
            format!("{}\n  \t \n{}\n", trace_line("a"), trace_line("b")),
        )
        .unwrap();

        let repl: Vec<serde_json::Value> = vec![
            serde_json::from_str(&trace_line("a-new")).unwrap(),
            serde_json::from_str(&trace_line("b-new")).unwrap(),
        ];
        let report = rewrite_traces_preserving_lines(&path, &repl).unwrap();
        assert_eq!(report.rows_in, 3, "the blank line must be counted");
        assert_eq!(report.rows_out, 3);
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after.lines().count(), 3, "structure preserved:\n{after}");
        assert_eq!(
            after.lines().nth(1),
            Some("  \t "),
            "a whitespace-only line keeps its bytes, not just its slot"
        );
    }

    /// #549 proper: the rewrite must observe the sidecar lock. Asserted by
    /// holding it and requiring the rewrite to decline -- not by checking the
    /// sidecar's inode is unchanged, which is true whether or not the rewrite
    /// ever opens it. That mistake is why the first #494 guard passed with the
    /// bug reintroduced (#511).
    #[test]
    fn trace_rewrite_declines_when_the_sidecar_lock_is_held() {
        use fs2::FileExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("calibrator_traces.jsonl");
        std::fs::write(&path, format!("{}\n", trace_line("a"))).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let lock_path = quorum::file_util::sidecar_lock_path(&path);
        let sidecar = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        sidecar.lock_exclusive().unwrap();

        let repl: Vec<serde_json::Value> =
            vec![serde_json::from_str(&trace_line("a-new")).unwrap()];
        let report = rewrite_traces_preserving_lines(&path, &repl).unwrap();
        assert!(report.declined, "must yield to a held sidecar lock");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "and must not have written"
        );

        FileExt::unlock(&sidecar).unwrap();
        let report = rewrite_traces_preserving_lines(&path, &repl).unwrap();
        assert!(!report.declined, "and proceeds once released");
        assert!(std::fs::read_to_string(&path).unwrap().contains("a-new"));
    }

    // ── #480 / #526 / #494: feedback.jsonl is irreplaceable ─────────────

    /// #480: a line that fails to deserialize was dropped on the floor and the
    /// file rewritten without it. `feedback.jsonl` holds human judgements that
    /// cannot be regenerated, and a partial write, a downgrade, or disk
    /// corruption is enough to make a line unparseable.
    #[test]
    fn backfill_preserves_unparseable_lines_verbatim() {
        let (_dir, qhome) = setup_backfill_env();
        let fb_path = qhome.join("feedback.jsonl");

        let good = std::fs::read_to_string(&fb_path).unwrap();
        let junk = r#"{"file_path":"src/x.rs","finding_title":"truncated mid-writ"#;
        std::fs::write(
            &fb_path,
            format!(
                "{junk}
{good}"
            ),
        )
        .unwrap();

        let report = backfill_linkage_inner(&qhome).unwrap();
        assert_eq!(report.newly_linked, 1, "the good row must still link");

        let after = std::fs::read_to_string(&fb_path).unwrap();
        assert!(
            after.contains(junk),
            "unparseable line must survive the rewrite verbatim; got:\n{after}"
        );
        assert_eq!(report.unparseable, 1, "and be reported, not silently kept");
    }

    /// Found by the quorum review of this very branch: the blank-line skip
    /// sat *before* `rows_in` was incremented, so blank lines were dropped on
    /// rewrite and the `rows_in == rows_out` guard still passed -- it could
    /// not see what it never counted. A refuse-to-shrink check blind to a
    /// class of row is the same defect this branch exists to fix.
    #[test]
    fn backfill_preserves_blank_lines_and_counts_them() {
        let (_dir, qhome) = setup_backfill_env();
        let fb_path = qhome.join("feedback.jsonl");
        let good = std::fs::read_to_string(&fb_path).unwrap();
        // A blank line between two records, as a torn write can leave.
        std::fs::write(&fb_path, format!("{good}\n{good}")).unwrap();

        let before = std::fs::read_to_string(&fb_path).unwrap();
        let before_lines: Vec<&str> = before.split('\n').collect();

        let report = backfill_linkage_inner(&qhome).unwrap();
        assert_eq!(report.newly_linked, 2, "both records still link");
        assert_eq!(
            report.rows_in, 3,
            "the blank line must be counted, not skipped before counting"
        );
        assert_eq!(report.rows_out, report.rows_in);
        assert_eq!(
            report.unparseable, 0,
            "a blank line is not an unparseable verdict"
        );

        let after = std::fs::read_to_string(&fb_path).unwrap();
        assert_eq!(
            after.split('\n').count(),
            before_lines.len(),
            "line structure must survive the rewrite; got:\n{after}"
        );
    }

    /// #526: the rewrite must never reduce the row count. A migration that
    /// drops rows and reports nothing is indistinguishable from one that drops
    /// none -- which is how 15 irreplaceable human/post_fix verdicts went
    /// missing for four and a half months.
    #[test]
    fn backfill_never_reduces_the_row_count() {
        let (_dir, qhome) = setup_backfill_env();
        let fb_path = qhome.join("feedback.jsonl");
        let good = std::fs::read_to_string(&fb_path).unwrap();
        std::fs::write(&fb_path, format!("{good}not json at all\n{good}")).unwrap();

        let before = std::fs::read_to_string(&fb_path).unwrap().lines().count();
        let report = backfill_linkage_inner(&qhome).unwrap();
        let after = std::fs::read_to_string(&fb_path).unwrap().lines().count();
        assert_eq!(before, after, "row count must be preserved exactly");
        assert_eq!(report.rows_in, report.rows_out, "and reported as preserved");
    }

    /// #526: `backfill-linkage` rewrites ground truth and had no preview,
    /// while `calibrate` -- which writes regenerable model files -- has
    /// `--dry-run`. The tool that touches irreplaceable data needs it more.
    #[test]
    fn backfill_dry_run_reports_without_writing() {
        let (_dir, qhome) = setup_backfill_env();
        let fb_path = qhome.join("feedback.jsonl");
        let before = std::fs::read_to_string(&fb_path).unwrap();

        let report = backfill_linkage_with_options(&qhome, true).unwrap();
        assert_eq!(
            report.newly_linked, 1,
            "dry run still reports what it would do"
        );
        assert!(report.dry_run);
        assert_eq!(
            std::fs::read_to_string(&fb_path).unwrap(),
            before,
            "dry run must not modify the file"
        );

        // And the provenance breakdown is what makes the preview useful.
        assert_eq!(report.by_provenance.get("human").copied().unwrap_or(0), 1);
    }

    /// #494: POSIX advisory locks attach to the inode, not the path. Holding
    /// the lock on the data file and then renaming a replacement over it
    /// leaves a blocked writer appending to an unlinked inode -- its verdict
    /// is written successfully and lost. The lock must live on a sidecar.
    ///
    /// This asserts the backfill *observes* the sidecar, by holding that lock
    /// and requiring the backfill to decline. An earlier version of this test
    /// only checked the sidecar's inode was unchanged after a rewrite, which
    /// is true whether or not the backfill ever opens it -- it passed with the
    /// bug reintroduced. Found by mutation-testing rather than by review.
    #[test]
    fn backfill_declines_when_the_sidecar_lock_is_held() {
        use fs2::FileExt;
        let (_dir, qhome) = setup_backfill_env();
        let fb_path = qhome.join("feedback.jsonl");
        let lock_path = quorum::file_util::sidecar_lock_path(&fb_path);
        assert_ne!(lock_path, fb_path, "the lock must not be the data file");

        let sidecar = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        sidecar.lock_exclusive().unwrap();

        let report = backfill_linkage_inner(&qhome).unwrap();
        assert_eq!(
            report.newly_linked, 0,
            "backfill must yield to a held sidecar lock; if it linked anyway \
             it is locking some other file and the #494 race is open"
        );
        assert_eq!(report.rows_in, 0, "it should not even have read");

        FileExt::unlock(&sidecar).unwrap();

        // And with the lock released it proceeds, so the assertion above is
        // about the lock rather than about the backfill being broken.
        let report = backfill_linkage_inner(&qhome).unwrap();
        assert_eq!(report.newly_linked, 1);
    }

    #[test]
    fn backfill_linkage_links_matching_entries() {
        let (_dir, qhome) = setup_backfill_env();

        let r = backfill_linkage_inner(&qhome).unwrap();
        let (newly_linked, candidates) = (r.newly_linked, r.candidates);
        assert_eq!(candidates, 1, "one unlinked entry");
        assert_eq!(newly_linked, 1, "should link the matching entry");

        // Verify the rewritten feedback.jsonl has finding_id populated.
        let store = feedback::FeedbackStore::new(qhome.join("feedback.jsonl"));
        let entries = store.load_all().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].finding_id.as_deref(),
            Some("FIND1"),
            "finding_id must be populated after backfill"
        );
    }

    #[test]
    fn backfill_linkage_is_idempotent() {
        let (_dir, qhome) = setup_backfill_env();

        // First run: links the entry.
        let r1 = backfill_linkage_inner(&qhome).unwrap();
        let (linked1, cand1) = (r1.newly_linked, r1.candidates);
        assert_eq!(linked1, 1);
        assert_eq!(cand1, 1);

        // Second run: entry already linked, 0 newly linked.
        let r2 = backfill_linkage_inner(&qhome).unwrap();
        let (linked2, cand2) = (r2.newly_linked, r2.candidates);
        assert_eq!(linked2, 0, "second run must link 0 — already done");
        assert_eq!(cand2, 0, "no unlinked candidates remain");
    }

    /// Quorum review of #758: with nothing to link, a review log that cannot
    /// be opened is not the backfill's problem. Opening it first made every
    /// `review` warn, and `backfill-linkage` exit 3, on a fresh state dir.
    #[test]
    fn backfill_with_no_unlinked_verdicts_does_not_open_the_review_log() {
        let dir = tempfile::tempdir().unwrap();
        let qhome = dir.path().to_path_buf();
        drop(quorum::storage::initialize(&qhome).unwrap());
        rusqlite::Connection::open(qhome.join("quorum.db"))
            .unwrap()
            .pragma_update(None, "user_version", 9999)
            .unwrap();

        let report = backfill_linkage_inner(&qhome)
            .expect("no feedback.jsonl means nothing to link, whatever the review log says");
        assert_eq!(report.newly_linked, 0);
    }
}

#[cfg(test)]
mod prior_thresholds_tests {
    use super::*;
    use quorum::calibrator_model::{CalibratorModel, LogisticModel, ModelMeta, ScoreWeights};
    use std::collections::HashMap;

    fn model_with(logistic: Option<LogisticModel>) -> CalibratorModel {
        CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-07-03T00:00:00Z".to_string(),
                feedback_count: 10,
                global_fp_rate: 0.3,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.5,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: logistic,
            word_lor: HashMap::new(),
            family_fp_rate: HashMap::new(),
            language_fp_rate: HashMap::new(),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        }
    }

    fn logistic_with(suppress: f64, boost: f64) -> LogisticModel {
        LogisticModel {
            computed_at: "2026-07-03T00:00:00Z".to_string(),
            n_samples: 300,
            n_fp: 60,
            selected_features: vec!["a".to_string(), "b".to_string()],
            coefficients: vec![0.1, 0.2],
            intercept: 0.0,
            feature_means: vec![0.0, 0.0],
            feature_stddevs: vec![1.0, 1.0],
            suppress_threshold: suppress,
            boost_threshold: boost,
            ap_score: 0.5,
            fp_recall_at_99_tp_recall: 0.2,
            baseline_ap: 0.2,
        }
    }

    #[test]
    fn prior_thresholds_returns_both_when_logistic_present() {
        let model = model_with(Some(logistic_with(0.3170, 0.7400)));
        let (suppress, boost) = prior_thresholds(Some(&model));
        assert_eq!(suppress, Some(0.3170));
        assert_eq!(boost, Some(0.7400));
    }

    #[test]
    fn prior_thresholds_returns_none_when_logistic_absent() {
        let model = model_with(None);
        let (suppress, boost) = prior_thresholds(Some(&model));
        assert_eq!(suppress, None);
        assert_eq!(boost, None);
    }

    #[test]
    fn prior_thresholds_returns_none_when_model_absent() {
        let (suppress, boost) = prior_thresholds(None);
        assert_eq!(suppress, None);
        assert_eq!(boost, None);
    }
}

#[cfg(test)]
mod report_payload_tests {
    use super::*;
    // ── #496: `report` must consume what `review --json` produces ─────────

    /// The payload is a real `quorum review --json` run, trimmed to two
    /// findings. Finding text is as recorded at the time (the complexity
    /// description has since been reworded); only the shape is the claim. A hand-written fixture would have encoded my belief about the
    /// shape, and a wrong belief about the shape is the bug (#496).
    const REVIEW_JSON: &str = include_str!("../tests/fixtures/report/review_json_output.json");

    #[test]
    fn incomplete_meta_is_read_from_review_json_and_absent_otherwise() {
        let with = r#"[{"_meta":{"linters":{"configured":[],"available_unconfigured":[]},"incomplete":{"axes_failed":1,"axes_total":2,"cells":["a.rs: security/m (not_json)"]}}}]"#;
        let got = parse_incomplete_meta(with).expect("present");
        assert_eq!((got.axes_failed, got.axes_total), (1, 2));
        assert_eq!(got.cells, vec!["a.rs: security/m (not_json)".to_owned()]);
        assert!(parse_incomplete_meta(REVIEW_JSON).is_none());
        assert!(parse_incomplete_meta("not json").is_none());

        // #632: a review saved with only exclusions carries them to `report`.
        let excluded = r#"[{"_meta":{"incomplete":{"axes_failed":0,"axes_total":0,"cells":[],"scope_excluded":["fixtures/x.rs"]}}}]"#;
        let got = parse_incomplete_meta(excluded).expect("present");
        assert_eq!(got.scope_excluded, vec!["fixtures/x.rs".to_owned()]);
    }

    /// #592: the group's `file` is the only place the path exists, and
    /// dropping it here is what made inline comments impossible. `report` must
    /// carry it onto every finding in that group.
    #[test]
    fn each_finding_keeps_the_file_its_group_named() {
        let findings = parse_findings_payload(REVIEW_JSON)
            .expect("review --json output must be consumable by report");
        assert!(!findings.is_empty(), "fixture produced no findings");
        for f in &findings {
            assert!(
                !f.file_path.is_empty(),
                "finding {:?} lost the file its group named",
                f.finding.title
            );
        }
        // And it must be the path the fixture actually names, not any
        // non-empty string -- `evidence[0]` was also non-empty.
        let files: std::collections::BTreeSet<_> =
            findings.iter().map(|f| f.file_path.as_str()).collect();
        assert!(
            files.iter().all(|p| p.ends_with(".rs")),
            "grouped file paths look wrong: {files:?}"
        );
    }

    #[test]
    fn report_parses_what_review_actually_writes() {
        let findings = parse_findings_payload(REVIEW_JSON)
            .expect("review --json output must be consumable by report");
        assert_eq!(
            findings.len(),
            2,
            "both findings should survive the flatten"
        );
        assert!(
            findings.iter().all(|f| !f.finding.title.is_empty()),
            "findings came through empty, so the shape matched but the contents did not"
        );
    }

    /// The `_meta` entry carries linter coverage and has no `findings` key. It
    /// must be skipped, not rejected -- rejecting it is one way this could
    /// "work" on a stripped fixture and still fail on real output.
    #[test]
    fn the_meta_entry_is_skipped_not_rejected() {
        let v: serde_json::Value = serde_json::from_str(REVIEW_JSON).unwrap();
        assert!(
            v[0].get("_meta").is_some(),
            "fixture no longer starts with _meta; it is not real review output"
        );
        assert!(parse_findings_payload(REVIEW_JSON).is_ok());
    }

    #[test]
    fn report_still_parses_the_two_older_shapes() {
        // A bare array of findings.
        let bare =
            serde_json::to_string(&vec![finding::FindingBuilder::new().title("bare").build()])
                .unwrap();
        assert_eq!(parse_findings_payload(&bare).unwrap().len(), 1);

        // `{"files": [...]}`.
        let grouped = serde_json::json!({
            "files": [{"findings": [finding::FindingBuilder::new().title("grouped").build()]}]
        })
        .to_string();
        assert_eq!(parse_findings_payload(&grouped).unwrap().len(), 1);
    }

    #[test]
    fn an_empty_review_is_not_an_error() {
        // What the analyze workflow writes when nothing reviewable changed.
        assert!(parse_findings_payload("[]").unwrap().is_empty());
    }

    #[test]
    fn unparseable_input_is_an_error_with_a_reason() {
        let err = parse_findings_payload("not json").unwrap_err();
        assert!(err.contains("failed to parse"), "{err}");
        let err = parse_findings_payload("{\"unexpected\": 1}").unwrap_err();
        assert!(err.contains("unsupported"), "{err}");
    }
}

#[cfg(test)]
mod version_line_tests {
    use super::{PROVENANCE_UNAVAILABLE, version_line};

    #[test]
    fn a_clean_build_reports_its_commit_and_both_dates() {
        assert_eq!(
            version_line("0.31.0", "abc123def456", "0", "2026-09-01", "2026-09-12"),
            "quorum 0.31.0 (abc123def456, committed 2026-09-01, built 2026-09-12)"
        );
    }

    #[test]
    fn a_dirty_build_says_so() {
        let line = version_line("0.31.0", "abc123def456", "1", "2026-09-01", "2026-09-12");
        assert!(line.contains("dirty"), "{line}");
    }

    #[test]
    fn a_clean_build_does_not_claim_to_be_dirty() {
        let line = version_line("0.31.0", "abc123def456", "0", "2026-09-01", "2026-09-12");
        assert!(!line.contains("dirty"), "{line}");
    }

    /// Quorum's own review of this change caught the bug this pins: `git()`
    /// returned `None` both when `git status` failed and when it succeeded
    /// with no output, so a failed probe reported the tree as clean.
    #[test]
    fn an_undetermined_tree_state_is_not_reported_as_clean() {
        let line = version_line(
            "0.31.0",
            "abc123def456",
            "unknown",
            "2026-09-01",
            "2026-09-12",
        );
        assert!(line.contains("tree state unknown"), "{line}");
        // Specifically must not read as a clean build, which is what the
        // two-valued version claimed.
        assert_ne!(
            line,
            version_line("0.31.0", "abc123def456", "0", "2026-09-01", "2026-09-12"),
            "an unknown tree state renders identically to a clean one"
        );
    }

    #[test]
    fn a_build_without_git_says_the_commit_is_unknown_rather_than_going_quiet() {
        let line = version_line(
            "0.31.0",
            PROVENANCE_UNAVAILABLE,
            "unknown",
            PROVENANCE_UNAVAILABLE,
            "2026-09-12",
        );
        // The point of #517: a binary that cannot name its commit must say so.
        // Falling back to a bare `quorum 0.31.0` would be indistinguishable
        // from a build that predates this feature.
        assert!(line.contains("commit unknown"), "{line}");
        // And it must not print the sentinel as if it were a value: an id of
        // "unavailable" reads like data rather than an absence.
        assert!(!line.contains("(unavailable,"), "{line}");
        // A tarball build still knows when it was compiled, so the date stays.
        assert!(line.contains("built 2026-09-12"), "{line}");
    }
}
