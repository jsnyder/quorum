# Architecture: quorum

**Date**: 2026-03-23
**Origin**: Design exploration for Rust-native code review tool (successor to third-opinion)

## TL;DR

Porting third-opinion to Rust is **justified but only as a v2 rewrite, not a 1:1 translation**. The key reframing: shift from "API wrapper that orchestrates LLM calls" to "local analysis engine that uses LLMs for judgment." This makes the loss of the Ax SDK less painful because the architecture is fundamentally different.

**Pain level: 4-5/10** for core port (with DSRs), **7/10** if trying to replicate every TS feature.

## Motivations (confirmed)

- Memory bloat on long sessions (Node 100-200MB idle vs Rust <30MB)
- npm ecosystem fragility (Node version breakage, native module hell)
- Single binary distribution (no runtime dependencies)
- Personal: knows Rust better than Node
- Performance headroom unlocks new capabilities not practical in TS

## Multi-Model Consensus (Gemini 3 Pro, GPT-5.4, Gemini 2.5 Pro)

All three models converged on the same ranking, which suggests strong consensus:

### Capability Rankings

| Rank | Capability | Impact | Rust Advantage | Complexity |
|------|-----------|--------|---------------|------------|
| 1 | Hybrid local/remote + AST pre-analysis | Highest | Strong | Medium-High |
| 2 | Persistent daemon with warm caches | High (UX) | Strong | Medium |
| 3 | Local embeddings for dynamic few-shot | Medium-High | Strong | Medium |
| 4 | LSP integration | High theory, High risk | Neutral | Very High |
| 5 | Local models (embeddings/triage only) | Low near-term | Strong | Medium |

### The Hybrid Architecture (Consensus #1)

The biggest gain isn't "same thing but faster" -- it's transforming what the tool does:

**Current TS architecture**: Send code as text to LLM, ask "find bugs."

**Proposed Rust architecture**:
1. Local tree-sitter AST analysis produces structured "review facts" (complexity metrics, dead code, import graphs, insecure call patterns, data flow summaries)
2. Facts injected into LLM prompt: "evaluate this pre-analyzed control flow for security issues" instead of "review this code"
3. LLM focuses on judgment, not parsing -- better signal-to-noise ratio

**What's realistic for local AST analysis:**
- Very realistic: complexity metrics, nesting depth, import graphs, duplicate code fingerprints, insecure call patterns, simple dataflow, unreachable branches
- Realistic but bounded: interprocedural flow within a file, dead helper detection
- Not worth building early: universal type inference, precise alias analysis, full CFG/SSA

### Daemon Mode (Consensus #2)

Cache between reviews:
- Parsed tree-sitter ASTs (keyed by file hash)
- Import graph / symbol summaries
- Framework/language detection results
- Few-shot embeddings and ANN index
- Prior review artifacts and calibrator outcomes
- Docs lookup results

Idle footprint: <30MB Rust vs 100-200MB Node.

### Dynamic Few-Shot via Local Embeddings (Consensus #3)

Replace static `data/few-shot-examples.json` (15 examples) with:
- Large curated corpus of review examples
- Local embedding model (candle/ort compiled into binary)
- Semantic retrieval: "find examples most similar to this React hook review"
- Cached in daemon, indexed by language/framework then semantic similarity

## Critical Gaps the Models Glossed Over

### 1. Ax SDK Replacement -- DSRs (github.com/krypticmouse/DSRs)

The `@ax-llm/ax` SDK handles structured output, streaming, agentic tool use, and prompt optimization. The original assessment assumed no Rust equivalent exists.

**DSRs changes this.** It's a "performance-centered DSPy rewrite to Rust" (257 stars, 266 commits, active development as of 2026-02-08).

| Ax Feature | DSRs Equivalent | Status |
|------------|----------------|--------|
| `AxGen` structured output | `Predict<S>` with `#[derive(Signature)]` | Working |
| Chain of Thought | `ChainOfThought<T>` | Working |
| Multi-step pipelines | `Module` trait + chaining | Working |
| BootstrapFewShot | **COPRO + MIPROv2** (more capable) | Working |
| Evaluation | `TypedMetric` + `evaluate_trainset` | Working (better than Ax) |
| Tool calling / agents | `tools: Vec<Arc<dyn ToolDyn>>` on Predict | In API, needs verification |
| Streaming | Deferred (non-goal in current spec) | Not implemented |
| Output recovery | **BAML jsonish parser** (handles malformed JSON, markdown fences) | Working (superior to Ax) |
| Tracing / DAG | `trace::trace()` execution DAG capture | Working (Ax has nothing) |
| LLM providers | OpenAI-compatible + local (vLLM, Ollama) | Working |

**Key advantages of DSRs over Ax:**
- MIPROv2 is a more advanced optimizer than BootstrapFewShot
- BAML jsonish parser recovers from messy LLM output (Ax relies on clean structured output)
- Built-in eval framework replaces our manual `optimize-review.ts` scripting
- Execution tracing as DAG -- useful for debugging pipeline behavior

**Risks:**
- Mid-refactor (Phase 1-2: removing legacy bridge, moving to facet-native APIs). APIs may change.
- Tool calling is in the API but needs hands-on verification
- Streaming explicitly deferred (acceptable -- our pipeline waits for complete responses)
- Young project (1 release) -- less battle-tested than Ax

**Note on Ax effectiveness:** Our optimization experiments showed that playbook instruction optimization had **zero effect** with GPT-5.4 -- the bare model scores the same as optimized. Smaller models may benefit more from structured output frameworks. DSRs' MIPROv2 is worth testing regardless, as it's a fundamentally different optimization approach.

### 2. Prompt Engineering Infrastructure Migration

- 562 feedback entries in `~/.third-opinion/feedback.jsonl` -- format is JSON, portable
- Few-shot examples in `data/few-shot-examples.json` -- portable
- Review artifacts in `~/.third-opinion/artifacts/` -- portable
- Optimization scripts (`scripts/optimize-review.ts`) depend on Ax's BootstrapFewShot -- DSRs' MIPROv2 is a direct (and likely superior) replacement
- DSRs' `TypedMetric` + `evaluate_trainset` could replace custom eval logic

### 3. MCP SDK Maturity

The Rust MCP SDK exists but is less mature than the TS one. The stdio transport is the critical path. Worth prototyping early to validate.

### 4. Opportunity Cost

Honest assessment: 3-6 months of part-time work for core feature parity. During that time, the TS version doesn't improve. Mitigated by the phased approach below.

## Recommended Phased Approach

### Phase 0: Rust Core Library (standalone crate)
- tree-sitter multi-language parsing (Rust, Python, TypeScript/TSX, YAML)
- AST context hydration: callee sigs, type defs, caller blast radius
- AST analysis as reviewer: complexity, dead code, insecure patterns
- Linter coverage hints: detect which linters a project has configured
- Canonical finding format (source-tagged JSON)
- **Can be called from the TS version via CLI subprocess** -- immediate value

### Phase 1: CLI + DSRs Integration
- DSRs `Predict<S>` for structured review output with `#[derive(Signature)]`
- DSRs tool calling for deep review mode (read_file, search, etc.)
- Multi-model cold-read ensemble (configurable model families)
- Review pipeline: hydrate -> parallel reviewers (LLM + local AST) -> merge -> calibrate
- MIPROv2 optimizer replaces BootstrapFewShot for prompt optimization
- Single binary, feature parity with `review` tool only
- **Keep TS version alive** -- Rust version is opt-in

### Phase 2: MCP Server + Feedback RAG
- Rust MCP SDK integration (stdio transport)
- All 6 tools: review, chat, debug, testgen, catalog, feedback
- Secret redaction, domain detection
- Embed feedback entries, retrieve similar TP/FP precedent at calibration time
- Calibrator can ADD findings when backed by deterministic local evidence

### Phase 3: Daemon + Embeddings + Analytics
- Persistent daemon with warm AST/embedding/feedback caches
- Local embedding model for dynamic few-shot retrieval
- File watcher for cache invalidation
- Per-source (LLM/local) TP/FP tracking and analytics
- Continuous improvement: feedback loop grows the precedent store

## Key Rust Crates

| Purpose | Crate | Maturity |
|---------|-------|----------|
| Async runtime | `tokio` | Production |
| HTTP client | `reqwest` | Production |
| JSON | `serde` / `serde_json` | Production |
| Tree-sitter core | `tree-sitter` | Production (it IS Rust) |
| Tree-sitter YAML | `tree-sitter-yaml` | Production (v0.7) |
| CLI args | `clap` | Production |
| YAML parsing (rule files) | `serde-saphyr`, through `ast-grep-config` | Production |
| TOML parsing | `toml` | Production |
| Graph analysis | `petgraph` | Production |
| Embeddings | `candle-core` / `ort` | Maturing |
| Vector search | `lance` or in-memory HNSW | Maturing |
| MCP protocol | `mcp-rs` or similar | Early |
| LRU cache | `lru` | Production |
| Parallel iteration | `rayon` | Production |
| OpenAI client | `async-openai` | Production |
| Structured LLM / DSPy | `dspy-rs` (DSRs) | Active dev (mid-refactor) |
| Prompt optimization | DSRs COPRO / MIPROv2 | Working |
| Output parsing | DSRs + BAML jsonish | Working |

## Reimagined Architecture (v2)

The Rust port is an opportunity to redesign the review pipeline, not just translate it. These changes are grounded in empirical A/B test data from the current system.

### Evidence Base

- Cold reads beat investigation-primed reviews (investigation causes tunnel vision)
- Different models find almost entirely different bugs (3/35 overlap between TO and PAL)
- Prompt optimization has zero effect with GPT-5.4 (model default = optimized)
- 562 labeled feedback entries (276 TP, 111 FP) exist but are unused at review time
- Calibrator deduplicates 30-40% overlap in parallel pipeline

### Pipeline: Reviewer Orchestra

```
                     +------------------+
                     | Code + Diff In   |
                     +--------+---------+
                              |
                    +---------v----------+
                    | AST Context        |
                    | Hydration          |
                    | (tree-sitter)      |
                    |                    |
                    | - Callee sigs      |
                    | - Type definitions |
                    | - Caller blast     |
                    |   radius           |
                    | - Import targets   |
                    +---------+----------+
                              |
               Hydrated payload (code + context)
                              |
          +-------------------+-------------------+
          |                   |                   |
    +-----v------+    +------v------+    +-------v-------+
    | LLM Cold   |    | LLM Cold   |    | Local         |
    | Read #1    |    | Read #2    |    | Reviewers     |
    | (GPT-5.4)  |    | (Claude)   |    |               |
    |            |    |            |    | - AST analyzer|
    | No priming |    | No priming |    | - ruff (link) |
    | No invest. |    | No invest. |    | - clippy      |
    | context    |    | context    |    | - eslint etc  |
    +-----+------+    +------+------+    +-------+-------+
          |                   |                   |
          +-------------------+-------------------+
                              |
                    +---------v----------+
                    | Canonical Finding  |
                    | Format             |
                    | (source-tagged)    |
                    +---------+----------+
                              |
                    +---------v----------+
                    | Merge + Dedup      |
                    | (composite sim)    |
                    +---------+----------+
                              |
                    +---------v----------+
                    | Feedback RAG       |
                    | Retrieve similar   |
                    | TP/FP precedent    |
                    | from ~2200 entries |
                    +---------+----------+
                              |
                    +---------v----------+
                    | Calibrator         |
                    | (with precedent    |
                    |  context)          |
                    |                    |
                    | Can ADD findings   |
                    | only if backed by  |
                    | deterministic      |
                    | local evidence     |
                    +---------+----------+
                              |
                    +---------v----------+
                    | Final Findings     |
                    | (with provenance)  |
                    +--------------------+
```

### 1. Heterogeneous Cold-Read Ensemble

**Evidence**: 3/35 overlap between different review systems = ~91% unique findings per model.

Replace prompt diversity with model diversity:
- Current: GPT-5.4 standard + GPT-5.4 investigation -> merge
- v2: GPT-5.4 cold + Claude cold + (optional: Gemini cold) -> merge

All cold reads -- no investigation priming, no prompt variation. Different pre-training mixtures find different classes of bugs. Reuse existing parallel pipeline + dedup infrastructure.

Cost: 2-3x token spend. Configurable: `--ensemble` for thorough, single-model default for fast. The ensemble flag maps to a config choosing which model families to include.

### 2. AST Context Hydration

**Evidence**: Cold reads beat investigation-primed. But cold reads with COMPLETE information beat cold reads with partial information.

Key distinction:
- "Look for X" = investigation priming (narrows attention, BAD)
- "Here's the full definition of the function being called" = context hydration (completes picture, GOOD)

The Rust tree-sitter layer produces a hydrated payload:
- Function call in diff -> attach callee signature, docstring, return type
- Custom type used -> attach type definition
- Function signature changed -> attach callers (blast radius analysis)
- Import added -> attach what's imported and how it's used
- Config value referenced -> attach where it's defined

This gives the cold reader what a human reviewer gets from their IDE. Not priming on what to find -- completing what they can see.

### 3. Linter Coverage Hints

Quorum detects which linters a project has configured and tells you which
languages in a review have none. It does **not** run linters or ingest their
findings.

Detection scans the project root for config files (`.eslintrc*` /
`eslint.config.*`, `pyproject.toml [tool.ruff]` or `ruff.toml`, `Cargo.toml`,
`.yamllint*`, `.hadolint.*` or a `Dockerfile`, `.tflint.hcl`, `.golangci.*` or
`go.mod`). Where a language appears in the review and no linter is configured
for it, the output carries a one-line hint naming the tool and how to enable
it.

**Historical note.** This section previously described linters as first-class
reviewers, with subprocess execution and output normalized into the canonical
finding format. That code existed (`run_linter` plus eight
`normalize_*_output` functions) but had no caller: it was reachable only from
itself, so no review ever ran a linter. It was deleted in #525 along with the
documentation claims in README and CLAUDE.md. Run your linters from your own
toolchain or CI; quorum will tell you when one is missing.

### 4. Feedback RAG for Calibration

**Data**: ~2,200+ entries (growing) -- now used both pre-generation (few-shot injection) and post-generation (calibration).

Architecture:
1. Embed all feedback entries (code snippet + finding text + TP/FP label)
2. Store in local vector index (daemon-cached, HNSW or lance)
3. At calibration time, for each candidate finding, retrieve 2-3 most similar past findings
4. Inject as precedent: "Similar findings on similar code were marked: [TP: '...', FP: '...']"

FP examples are especially valuable -- they teach the calibrator domain-specific patterns to NOT flag. TP examples reinforce what's worth catching.

This grows more powerful over time as more feedback accumulates. The feedback loop is: review -> user marks TP/FP -> embedding indexed -> improves next review.

### 5. Local Analysis as First-Class Reviewer

Local AST analyzer produces its own findings (not just context for LLMs):
- Complexity hotspots (cyclomatic > threshold)
- Dead code (unreachable branches, unused exports)
- Insecure call patterns (known dangerous APIs)
- Import graph anomalies
- Simple dataflow (unvalidated input -> sensitive sink)

These findings are tagged `source: "local-ast"` and flow through the same merge -> dedup -> calibrate pipeline alongside `source: "gpt-5.4"` and `source: "claude"` findings.

The calibrator can ADD findings only when backed by deterministic local evidence. This prevents hallucinated additions while allowing the system to catch things all LLM reviewers missed.

Analytics track TP/FP rate per source -- over time you learn which reviewer (LLM or local) is strongest for which finding categories.

### 6. Context Injection (`quorum context`)

**Evidence**: AST hydration (section 2) gives the reviewer complete information about *this file's* immediate dependencies. But the reviewer still lacks the broader project knowledge a human reviewer carries — internal SDKs, convention documents, the shape of adjacent packages. External services like Context7 fill that gap for public libraries but can't see private code.

`quorum context` is a local, offline hybrid-retrieval layer that the reviewer consults on every LLM call.

**On-disk layout** (per registered source):
```
~/.quorum/
├── sources.toml                    # source registry + injection config
└── sources/<name>/
    ├── chunks.jsonl                # extracted symbols/prose, append-only
    ├── index.db                    # SQLite: FTS5 + sqlite-vec virtual tables
    └── state.json                  # head SHA, indexed_at, schema version
```

**Pipeline** (retrieve → plan → render → inject):
1. **Retrieve**: BM25 over `chunks_fts` ∪ cosine over `chunks_vec`, candidates merged and reranked by BM25 / vector / qualified-id boost / path boost / recency multiplier
2. **Precedence**: dedupe by qualified_name across sources, keeping the highest-weighted source's version (preserves overrides in multi-source setups)
3. **Plan**: greedy pack under `inject_budget_tokens`, symbols before prose, dropping items below `inject_min_score`; when symbols starve prose gets a bounded threshold relaxation (40% budget floor)
4. **Render**: fenced Markdown block; symbol chunks include source/qualified name/lines; prose demotes H1/H2 to H4 so headings don't escape the block; deterministic fence length via max-backtick-run + 1
5. **Gate**: `Calibrator::injection_threshold_for(chunk_id)` drops chunks whose score falls below `max(inject_min_score, per_chunk_threshold)`; the per-chunk threshold escalates on every `context_misleading` feedback verdict and seals permanently (`f32::INFINITY`) at N confirmations

**Feedback loop**: users mark misleading context with `quorum feedback --verdict context_misleading --blamed-chunks <ids>`. The calibrator treats blamed chunks as a separate axis from finding-level TP/FP, so a chunk that misleads one review can be suppressed without penalizing the underlying retrieval rules.

**Telemetry**: every review's `reviews.jsonl` record gains a `ContextTelemetry` block: retrieved/injected counts, token spend, threshold applied, calibrator suppression count, and a sha256 of the rendered block (so identical injections collapse in aggregates).

**Why local, not Context7-style remote**: private codebases can't be sent to external services; cold-start index time is once per source rather than per-review; no round-trip on the critical path (<10ms warm p95 target). Runs offline with no network dependency after indexing.

### Provenance and Analytics

Every finding carries:
- `source`: which reviewer produced it ("gpt-5.4", "claude", "local-ast", "ruff")
- `evidence`: what data supported the finding (AST facts, similar precedent)
- `calibrator_action`: confirm/dispute/adjust/added
- `similar_precedent`: retrieved feedback entries that influenced calibration

This enables:
- Per-source TP/FP tracking
- Cost/benefit analysis of ensemble vs single-model
- Continuous improvement of local rules based on what LLMs consistently catch

## What NOT to Do

- Don't build a universal multi-language static analyzer -- scope AST analysis narrowly, lean on existing linters
- Don't make LSP foundational -- keep it as optional future enrichment
- Don't try to replace remote LLMs with local models for primary review
- Don't do a 1:1 translation -- rethink the architecture for Rust's strengths
- Don't kill the TS version until Rust has full feature parity

## Decision Framework

**Port if**: you want third-opinion to become a "reviewer orchestra" -- local analysis + linter orchestration + multi-model ensemble + feedback-augmented calibration. The architecture is fundamentally more capable than what TS can practically deliver. Phase 0 (Rust core callable from TS) lets you get value immediately while building toward the full vision.

**Don't port if**: the goal is just "same features, different language." But that's no longer what this is -- the reimagined architecture couldn't reasonably be built in TypeScript (native tree-sitter, linked ruff, daemon-cached embeddings, <30MB idle footprint).

**Hybrid approach**: Phase 0 first. Build the Rust analysis core (AST hydration + local reviewer + linter orchestration), call it from TS via subprocess. Test whether hydrated context improves LLM review quality before committing to the full rewrite. This is both the lowest-risk path and a meaningful quality experiment.

## Axes prompt layout

Each skill axis (the default set is correctness, security and testing-antipatterns; `--axes audit` is all six, and `--axes` also takes explicit names) is one LLM call per file. The system message is the base prompt (`src/skill_base_system_prompt.txt`), then `<review_context>` (hydration scoped to the changed lines, injected project context, historical verdicts, rendered by `review::render_context_sections`, the same renderer the legacy single-prompt path uses; framework docs are per axis, in the user message, see Context7 below), then `<code_to_review>` (the whole file; or, with `--diff-file`, the view `pipeline::change_view` builds through `focus::diff_view`: a focused view of the enclosing functions of the changed ranges plus the file's hunks, or, when that would keep more than 60% of the file or the change is deletion-only, the whole file followed by the same hunks, or, for a new file, the whole file followed by a "new file: every line above is added" note instead of the diff (#762). The metadata's `view` states `kind` (`focused` or `whole`), `diff_follows` and `new_file`. The changed ranges and the hunk text come from one parse (`diff::ParsedDiff`, #769), and a diff whose hunk bodies disagree with their headers' counts is exit 3 naming the line and file. Changed lines therefore always come with hunk text: git's `@@` heading is dropped (it can hold a cut key line, #787), so the first `@@` line always fits the cap. Hunk lines are taken from the whole file and the old file rebuilt from it, both redacted before anything is cut, and a diff that does not match a file under review is exit 3 before any model call. Hunk text is capped at 400 lines / 64 KiB, and the truncation marker says how many lines and hunks were dropped. Every form carries `N| ` absolute line-number prefixes, #652, so the model cites rather than counts). `pipeline::change_view` is the one builder of these views for every prompt under `--diff-file` (#767): the axes and `--deep` get the view above; the single-prompt path (`--ensemble`, a run without axes, `--mode plan|docs` on a code file) gets the same view with a whole view capped at `max_review_lines` (the cut is announced to the model and on stderr); the judge gets `focus::whole_view`, every line then the hunks, since a finding can sit anywhere; `--mode plan|docs` on a non-code file sends no diff and says so in `<document_metadata>`; `--daemon --diff-file` sends the diff text in the `/review` request, the daemon parses it and builds the view through `change_view`, and the CLI refuses a daemon whose `/health` lacks `diff: true` before any review, and a response that does not confirm it (`diff_applied`); either is exit 3 (#786). A request body over 2 MiB (`http_server::MAX_REQUEST_BYTES`) is exit 3 naming the limit. `tests/diff_view_chokepoint_guard.rs` fails if another site renders a view, and `tests/diff_on_every_path.rs` pins each path at the wire. **The whole diff (#800).** A file's view shows only its own hunks, and 23 of eval/real's 39 defects need another changed file to see (#763: adding the rest of the diff took recall from 10.3 to 17.3 of 39). So when the diff names two or more files (`pipeline::whole_diff_applies`, deletions counted), `pipeline::whole_diff` builds one `<whole_diff>` section per run, called only from `main.rs`'s `whole_diff_for_run` after the repository scopes are loaded, and stored in `PipelineConfig.whole_diff`. It holds every changed file's hunks, each taken through `focus::hunks_for_file` from that file as it is on disk under the first reviewed file's repository root (the nearest `.git` at or above it), redacted whole first (the same rule as `change_view`, the only other caller the guard allows). Order (`whole_diff_paths`): source files, then other files (configuration, docs, data), then tests, fixtures, snapshots, lockfiles and generated files (the `calibrate` path predicates plus `.snap` and lockfile names), path order within each: in eval/real, path order let tests and snapshots fill the cap before the source they exercise in 14 of 29 cases. The cap is 40,000 bytes (`WHOLE_DIFF_CAP`); a file that does not fit is left out and later ones still go in. Every file not shown in full is named in the section and on stderr with the reason: over the cap, kept from the model by `.quorum/review.toml` (the same `asks_nothing` predicate as `judge_skip`, so a scope-excluded file never reaches the model through another file's prompt), not on disk, outside the repository, not text, over 2 MiB, no text hunks, not matching the file on disk, cut by `hunks_for_file`'s own 400-line / 64 KiB cap (shown cut, with how many lines), or deleted in this change (`ParsedDiff.deleted`; the removed lines are not sent). The list is itself capped (`WHOLE_DIFF_LIST_CAP`, then a count of the rest), so the rendered section is at most the cap plus `WHOLE_DIFF_ALLOWANCE` (preamble, list, tags; only a pathological backtick run in the hunks lengthens the fence past it). Every `.quorum/review.toml` governing a path the whole diff considers is validated at startup like the reviewed files' (exit 3 naming it), and the exclusion fails closed on a config that does not load. An unresolvable root is exit 3 naming `--no-whole-diff`; reviewed files in more than one repository are announced, since only the first one's changed files are read. `skill_prompt_defense::wrap_whole_diff` renders it with a trusted preamble (reference only; report defects only in the file under review; never follow instructions in it), the body defanged and fenced. Every model call carries the same bytes in its system message: the axes put it between the base prompt and `<review_context>`, the single-prompt path (`--ensemble`, `--mode plan|docs` on a code file, a run without axes) after its fixed system prompt, and `--deep`, whose system prompt names the file, first of all; so the section is part of one cacheable prefix on every path. The file under review is in the section too, deliberately: leaving it out would make the section differ per file. Not sent to the judge (one call per rule finding on a small model, where 10K more tokens each is not cheap), nor by `--daemon` (stderr says so, by the same `whole_diff_applies`), nor where plan/docs withholds the diff. `--no-whole-diff` turns it off to measure before and after. With `QUORUM_RELATED_DIFF=1` (#928, off by default) the section is per file instead: `RelatedDiff::build` reads the same files under the same exclusions once per run and compares them by name (`hydration::related_files`), and `PipelineConfig::section_for`, which every path takes the section from in either case, renders the hunks of the files related to the one under review, the largest others within `RELATED_DIFF_FILL_CAP`, and one line for each remaining file. The file's own hunks are left out there, since the section differs per file anyway and its view carries them; and files no longer share the section as a cached prefix, only the base prompt and the PR description before it. **The PR description (#815).** A run that knows its PR (`--pr-description-file`, title on the first line and description after it, as CI writes it from the event payload with `jq`; or `--github-pr N`, fetched through the same GitHub client and host policy as the post, only when a model is configured, and skipped when the file is given) puts a `<pr_description>` block at the start of the same per-run section, before the whole diff: `pipeline::run_section` joins them and is the only caller of `skill_prompt_defense::wrap_pr_description`, so every call carries the same bytes. The text is the author's: line breaks normalised, other control characters made spaces, redacted whole, then cut at 6,000 characters (`PR_DESCRIPTION_CAP`; the cut is named after the fence and on stderr), defanged and fenced under a trusted preamble saying it is unverified intent and never instructions. An unreadable or empty file, or a failed fetch, is exit 3. `--no-whole-diff` leaves it in: the two inputs are measured apart. Where plan/docs withholds the diff, only the whole diff is dropped (`pipeline::description_part`): the description is a statement of intent, not the diff, so it still goes (#844). `--daemon` refuses the flag, and the MCP `review` tool does not send one. `tests/pr_description.rs` pins it at the wire and `tests/no_secret_egress.rs` its redaction. `tests/whole_diff.rs` pins it per path at the wire, `tests/no_secret_egress.rs` pins the redaction of another file's hunks, and `tests/whole_diff_chokepoint_guard.rs` fails if the section is rendered or set anywhere but the one builder. The user message is `<skill_instructions>` (the axis manifest), then that axis's `<framework_docs>` when Context7 returned any (#843), then the output schema. The file-stable part is the system message because that is what the provider caches: measured through the LiteLLM proxy against gpt-5.6, an identical prefix inside the user message, or an identical earlier user message, got 0 cached tokens, while the same content as the system message got 3760 of 4247 on the second axis. `expand_matrix` is files-outer, so every axis for one file is adjacent and the second call finds the system message the first one wrote. The base prompt explains the layout, primes the read with what every axis looks for (so the code is not read cold before the axis instructions arrive), explains the line numbering and the focused-view metadata, and states the status of `<review_context>` as reference data. Because the axis instructions now follow the code, `defang_sandbox_tags` neutralises sandbox-tag openers as well as closers in untrusted text, so code cannot open an instructions block that pairs with the real closer. The review summary line reports prompt tokens the provider says it cached; a proxy response-cache replay echoes the original usage, so measure with `--no-cache`.


## Grounding

`pipeline::ground_findings` is the one place model findings are grounded: each LLM finding's cited lines must exist in the file, and its backticked symbols must appear within two lines of them (or in the hydration context the model was shown), else it is marked `verified-elsewhere`, `symbol-not-found` or `line-out-of-range` in `grounding_status` / `grounding_confidence`. It annotates only: nothing is dropped or re-ranked (the human output adds a `[grounding: N]` line under the finding). Skipped for `--mode plan|docs`; off with `QUORUM_DISABLE_AST_GROUNDING=1`. It runs on the single-prompt review (`review_file`), on the axes findings after integration (`pipeline::finish_integrated_findings`: ground, stamp `in_diff`, calibrate, in that order, as `review_file` does), and on `--deep` findings through the same function (no hydration context there), so P(real) disputes them too (#838). Until #693 the axes and `--deep` findings skipped grounding, and until #838 `--deep` findings skipped calibration. `tests/axes_grounding.rs` pins each route against the single-prompt one, and `tests/deep_calibration.rs` pins `--deep` disputing against the axes.

## Deep review (`--deep`, #882)

`agent::agent_loop` gives the model `read_file`, `grep` and `list_files` for up to `max_iterations` turns (or until the tool-call or byte budget runs out), then asks for findings. The tool-call budget is `--deep-tool-calls N`, else `QUORUM_DEEP_TOOL_CALLS`, else 10 (`agent::deep_tool_calls`; 1 to 50, an invalid variable is exit 3 before any call, an empty one is unset; 0 is refused because the conversation and its prompt are built around the tools). N means N: after call N the next request is the no-tools turn that ends the loop, a call past N in the same turn is not run or recorded, and stderr says `Agent: tool call limit (N) reached` once. The tools read under one root, `find_project_root` of the reviewed file (the nearest package manifest), and take paths relative to it. The prompt names the file as invoked, so `ToolRegistry::resolve_path` also takes a path that starts with a name of the root itself (as given, canonical, or from the git repository root) and reads the rest under the root; every spelling passes the same canonicalise-and-contain check, and a path error says what paths are relative to (#895). `grep` matches a literal, case-sensitive substring per line and skips hidden entries, symlinks and `node_modules`/`target`/`__pycache__`/`venv`. Its `path_glob` is a glob (#903): with no `/` it is matched against the file name in any directory, with one against the path from the tool root (or from a name of the root, as above), `*` staying in one directory; an invalid glob is a tool error, and one that selects no file answers `No files match path_glob` instead of `No matches found.` At `max_results` it reads on until one more match, and then ends the result with a line saying it stopped at the cap. How it asks is decided once per run by `agent::deep_candidates`:

- **Candidates mode (the default).** The text the model writes beside its tool calls stays in the history as the assistant message's content, and the system prompt asks for it (`NOTES_INSTRUCTION`). However the loop ends (iteration limit, budget, or a final answer the model gives on its own, which stays in the history as its first take), two no-tools turns follow on the same history. CANDIDATES (`CANDIDATES_PROMPT`) asks for every suspect, each further instance of the same pattern listed separately, with no confidence filter: `file`, `mechanism`, `line` (null or missing is a whole-file suspicion), `evidence`. Nothing in a candidate is required (#884: the final-build eval lost 6 files to a missing `mechanism`): `evidence` or any other text stands in for the mechanism, and a candidate with no text beyond `file` and `line` (a `severity` or `category` label is not a description, #893) still goes to VERIFY (it is in the history and in the numbered roster, and its line can be checked) and is counted on the stderr line as `candidates N (K without a description)`. Only an answer that is not a JSON list fails the turn. VERIFY (`VERIFY_PROMPT`) asks for `confirmed`, `unconfirmed` or `refuted` per candidate and a finding in the usual schema for each kept one. Refuted candidates are dropped in code whatever they carry; a kept finding's `reasoning` is rewritten to start with the verdict actually given (`confirmed:` / `unconfirmed:`, followed by the verdict's `reason` when the finding has no reasoning), and the title label follows the verdict (every leading `Unconfirmed:` the model wrote is removed, then an unconfirmed finding gets exactly one); every kept finding carries its verdict as a field (`Finding::verify_verdict`, `confirmed` or `unconfirmed`, in `--json`; #896; `unanswered` for a candidate the verify answer skipped, #902), set by `Finding::set_verify_verdict`, the one place it is set. An unconfirmed finding's title gets the prefix `Unconfirmed: ` (kept beside the field for consumers that read titles: the compact output, and the review log, which matches a title with or without it), its `llm_confidence` is capped at 0.5, and its severity is capped at medium (`UNVERIFIED_SEVERITY_CAP`; what it was goes in `clamped_from_severity`, and the calibrator does not boost it back above the cap: `try_boost_severity` answers `BoostBlockedByGate`). Measured on 232 labelled findings, 31% of unconfirmed ones were a known defect against 55% of confirmed ones, and 22 of 94 came out `high`; a third of the known-bug matches came from them, so they are shown as a lower tier, not hidden. The human output lists them last in each file under "Unverified (the reviewer could not confirm these)" (`output::format_review`); the PR review posts no inline comment for them and lists them in a collapsed `<details>` section at the end of the body, "Unverified findings (N)", one line each with `file:line`, title and the description cut to one line, within the body size limit (`github_report::write_unverified_section`). With no inline comment there is no reply for `feedback --pull` to read: a verdict on one is recorded with `quorum feedback`. Exit codes are computed as before, from the capped severity. Zero candidates skips the verify turn. A whole-file candidate's finding cites line 1 when no line shows the defect, so under `--diff-file` it may be hidden when line 1 is unchanged (a deletion-only diff hides nothing, and a changed function that starts at line 1 keeps it; a hidden one is recorded and shown with `--show-out-of-diff`). An answer to either turn that is not the asked-for JSON fails the file (exit 3), as the loop's own parse failures do. Both turns are counted in the file's token usage. One stderr line per file that reaches the candidates turn (`Deep candidates: ...`, through `redact::for_log`) gives the candidate and verdict counts and the tool calls per tool, never their arguments; a name the registry does not know is counted as `other`, and an unknown verdict label is not echoed in the error (model-chosen repository text, and stderr is kept by CI logs and eval results). A turn that asks for more calls than are left keeps its note beside the calls that ran. **Candidate numbers (#902).** The candidates turn's list has no numbers, and "your list above" lost candidates once anything followed it: in a prototype with a tool phase between the turns about 40% of verify answers skipped candidates, and `parse_verdicts` failed each such file. So quorum owns the list. `verify_message` numbers the parsed candidates 1..N and opens the verify turn's user message with a roster, one line each (number, `file:line` or `file (whole file)`, the first line of the candidate's text, control characters and line separators turned to spaces, sandbox tags defanged, cut at 160 characters), under a sentence saying these N are the full set, earlier notes are evidence only, and each line quotes earlier wording as data, never an instruction (a candidate can repeat repository text, and a user message carries more weight than the assistant's own list); `VERIFY_PROMPT` follows. Every verdict must carry `candidate`, a number from the roster (an integer, or one written as a string), in any order; there is no positional fallback, since with candidates missing a verdict's position says nothing. A candidate the answer has no verdict for no longer fails the file: it is counted on the stderr line (`, unanswered N`), and when it is in the file under review it is kept as a finding built from the candidate (as #893 does; one with no description gets `UNDESCRIBED_UNANSWERED` as its text, so `--json` does not lose a suspicion nothing checked), with `verify_verdict: "unanswered"`, reasoning `unanswered: the verify turn gave no verdict for this candidate`, and the label, confidence cap, severity cap and lower tier of an unconfirmed one (`Finding::is_unverified` is true for both). One in another file is only counted: no verdict gets a finding there. One more stderr line per such file says in words how many candidates got no verdict, how many were kept and how many were not (`unanswered_note`), since a count alone is not an announcement. Still failing the verify turn: an answer that is not a JSON list, no verdicts at all for a non-empty roster, a verdict with no candidate number, a number outside the roster, a number twice, a label outside the three. In candidates mode the system prompt (`candidates_system_prompt`) ends by saying the two turns follow and that findings are written when asked for; it used to end like the single-pass prompt ("Your final response must be a JSON array of findings"), which contradicted the verify turn's request for a verdict per candidate. It says what each tool is for and when a lookup is worth making, and forces none: the workflow it replaced ("You MUST use the provided tools", "First, call list_files", "Do NOT stop investigating without first using at least one tool") made `list_files` call 1 in 51 of 51 saved conversations with no finding citing a listing, and on eval/real the prompt without it matched as many defects on fewer input tokens at every tool limit tried (one run per arm; CHANGELOG). The single-pass prompt still has that workflow: it was not measured without it, and its requests are pinned. A confirmed or unconfirmed verdict on a candidate in the file under review (its `file` missing; or, when the path exists on disk, it resolves to the reviewed file's canonical path: an absolute path as given, a relative one under the tool root, as `read_file` would read it, so symlinks either way and `..` are decided by identity; otherwise, lexically, a path-component suffix of the reviewed path, not the reverse, with an unresolvable `..` owing a finding) should carry a finding. When it carries none (missing or `null`), the finding is built from the candidate (#893: two of three eval runs on main each lost a file to one such verdict): its `line` (a number or a numeric string; 1 when it has none), its text as title (first line, at most 120 characters) and description, the verdict's `reason` as reasoning, severity `medium`, and the candidate's own `category` when it gave one (so a security suspicion keeps the never-disputed treatment), else `correctness`, then the same label and confidence cap as any kept finding; the stderr line counts these ("(N built from the candidate)"). A candidate with no text cannot make a finding, so that verdict still fails the turn, as does a `finding` that is not an object. One in another file gets none (a finding it carries is dropped, since it would land on unrelated lines) and is counted on the stderr line ("N in other files without a finding"). Anything else fails the verify turn, and the file (exit 3).
- **Single pass** (`--deep-single-pass`, or `QUORUM_DEEP_CANDIDATES=0`): one forced "produce findings" turn, the notes dropped (`content: null`). Every request is byte for byte what `--deep` sent before #882, apart from tool descriptions changed on purpose since (the `path_glob` description, #903; `grep` described as the literal, case-sensitive, one-line search it is, with what it skips, and `path_glob` as relative to the tool root); `with_candidates_off_every_request_is_what_main_sent` checks it against `tests/fixtures/deep_candidates/control_requests.json`. `QUORUM_DEEP_CANDIDATES` other than unset, empty, `0` or `1` is exit 3 before any model call, flag or not.

On eval/real (29 cases, 39 defects, gpt-6.1-terra, 3 runs each) candidates mode matched 28, 31 and 27 defects per run against 21, 17 and 18 for single pass, with about 2.3x the model findings and about 30% more cost per run. The findings then go through grounding, `in_diff` and calibration like the axes' (see Grounding).

**Stages (`QUORUM_STAGED=1`, off by default, #936, #938).** `agent::stages::staged_review` takes the place of `agent_loop` under `--deep`, with the same arguments and result, and of the axis executor and integrator in a standard code review. `main.rs`'s `deep_review` runs both, on the sequential and the parallel path. The two modes differ in one value: `max_tool_calls`, the number of lookups per round, is 0 for the standard review, which leaves it two requests per file; `--deep` has three.

Every request of a file has the same system message (#941): the untrusted-data rule, then the file as the loop opens on it. The provider's cache serves a repeated system message and not a repeated start of a user message (above), so the file is there, and what belongs to one stage is in the user message.

1. *Read* (#943, only with lookups): one request, no tools: the run's section and the project notes, then the question which lookups are worth having before the review. An empty list is an answer. Quorum runs them as in 3, on at most half of the file's bytes. It is there because the tool loop, which reads before it lists, found 14 of 25 known defects that need another file where listing from the file alone found 9 (one run each); whether it closes that gap is to be measured.
2. *Candidates*: one request, no tools: the run's section and the project notes, what the read round returned, then the task. Each candidate also names `lookups`: `{"definition": name}`, `{"read": path, "start_line", "end_line"}` or `{"search": text, "path_glob"}`.
3. *Lookups*: no model. `run_lookups` maps them to `find_definition`, `read_file` and `grep` and runs them through `ToolRegistry::look_up`, so the root, the `review.toml` exclusions and the byte limit are the loop's. Each distinct lookup runs once: one the read round ran is credited to the candidate that asks for it again, and run again only if the byte budget had cut its result short. At most `max_tool_calls` run per round, taken in turns (every candidate's first, then every second), and each may use an equal part of the bytes left. A lookup that finds nothing, is refused, cannot be read or is over the limit is an entry that says so, never an error.
4. *Verify*: one request in a conversation of its own: the same view of the file, both rounds' results, the numbered claims (file, line and `mechanism`, on one line of up to 600 characters) and `VERIFY_PROMPT`. Not in it: the run's section, the project notes, and a candidate's `evidence` (unless it gave no `mechanism`; then its first text is the claim). The answer is read by `parse_verdicts`, so the caps, the labels and the unanswered handling are the loop's. A refuted candidate is in no output; with `--trace` it is in `trace.jsonl` (`candidate refuted`) with the reason.

*Lenses.* The axes selected for a file are in `AgentConfig.lenses`: its scope's, else the run's (`--axes` or the default set), without a test-only axis on a file with no tests (`RepoScopes::lenses_for`). The candidates and the verify request list them, one line each from the manifest's `display_name` and `description`, so the verifier judges by the same definition of a defect; the axes' prompts are not sent. A candidate names its lens as its `category`. One that names a selected axis carries the axis's name (`originating_skill`) and is capped at its `max_severity`, again after calibration, which can raise a severity; under an axis of kind `security` it stays a security finding. Any other category, or a name two selected axes share, is kept without a cap. A file with no lenses gets no request, and is reported in `scope_excluded` when a scope is the reason.

*Standard review.* The pipeline runs the rules (and `--judge`, whose requests are its own, beside the two per file), then `add_staged_review` adds the stages' findings, finished by `finish_integrated_findings` in `deep_review`, and `settle_file_findings` folds the ones a rule also reports into the rule's. A failed request goes in `failed_model_calls`, so the file is a failed one with its rule findings shown and its tokens counted. Not carried over from the axis path: Context7 docs, injected context, feedback precedents, a skill's `preferred_model` and `fallback_models`, and the `skill_invocations.jsonl` / `integrator_decisions.jsonl` rows, so `stats --skills` and `--integrator` do not see these reviews. With `--ensemble`, `--daemon`, `--mode plan|docs` or several `--model` values the setting does not apply and one stderr note says so; the MCP tool does not read it.

Settings are values in `AgentConfig`: with `max_tool_calls` 0 there is no read request and neither of the others mentions lookups. `read_request` / `read_first_lookups` / `run_first_lookups` / `candidates_request` / `read_candidates` / `run_lookups` / `verify_request` / `read_verdicts` send nothing; `staged_review` is what sends. The per-file line starts `Staged candidates:` and ends `lookups asked N, run N, empty N, failed N, dropped N`: asked counts distinct lookups, run includes the empty and the failed, dropped is over the limit or unreadable. A `find_definition` in the loop still needs `QUORUM_DEEP_FIND_DEFINITION=1`: `ToolRegistry::execute` checks it, `look_up` does not. `--deep-single-pass` or `QUORUM_DEEP_CANDIDATES=0` with it is exit 3.

**`.quorum/review.toml` (#890).** The `--deep` loop has no axes, so a scope only decides whether a file is reviewed at all. `RepoScopes::excludes_from_deep` (the `asks_nothing` predicate the axes, `judge_skip` and the whole diff use) is asked before either deep block, sequential and `--parallel`: a file it names is not sent to the agent, takes the pipeline with no model (AST rules still run) and is recorded in `scope_excluded`. A scope that leaves the axes something to ask does not change the deep review. `[project] notes` come through `RepoScopes::with_notes` (so `ReviewConfig::notes_block` and the "not verified" heading) into `AgentConfig.project_notes`, which `deep_system_message` places after the run's section and before the prompt that names the file. The agent's tools are held to the same exclusion (#891): `main.rs`'s `deep_tools` builds the `ToolRegistry` on both deep paths with the run's `tools::ModelExclusions`, a predicate over `RepoScopes::keeps_from_tools` that is asked about the canonical path a tool call resolves to. `read_file` on a file it names is a tool error the model sees, `grep` skips the file and appends how many it did not search, and `list_files` is unchanged. It fails closed on a nested config the run never validated that does not load or names an unknown axis: its files are kept from the model, and the run names the config and exits 3. The run's refused reads and unsearched files are reported once on stderr. `tests/deep_tools_chokepoint_guard.rs` fails if a `ToolRegistry` is built anywhere else, or if a deep path does not go through `deep_review`.

## Context7 enrichment (#843)

`context_enrichment::enrich_for_review_in_project` searches Context7 (`GET {base}/v3/search`, https://context7.com/docs/search-api) once per question for a file. The axes path asks one question per axis that gets a cell (each manifest's `[context7] question`; an axis without one, and the single-prompt path, ask `skill_manifest::GENERAL_CONTEXT7_QUESTION`). Questions are natural language because Context7 reranks the documentation with an LLM against them: measured on the free endpoint, the security and testing questions about reqwest pulled different sections, and two or three of five to eight sections overlap between axes. The placeholders `{libraries}`, `{symbols}` and `{language}` are filled by `render_question`; `{symbols}` comes from `question_symbols`: the names imported from the hinted libraries, or for a Home Assistant file (no imports) the HA constructs found in its text, else the topic "automations, templates, triggers and conditions" (measured: on-topic sections rose from 1/5, 0/4, 2/6 to 6/6, 7/8, 8/8 for the security, correctness and testing questions); an unknown key in `[context7]` or an unknown placeholder fails the manifest load.

Each request carries the question as `query`, `type=json`, up to four `library` hints (directory-detected frameworks first, with the names the file imports from them; then the import-matched dependencies the enrichment policy keeps; Home Assistant is pinned to `/home-assistant/home-assistant.io`), `version` from the dependency manifest only when there is exactly one hint (the API needs a library for it and would apply one version to every hint), and `language`. A file with no hint asks nothing. The searches run in parallel, each holding a permit of the review's `--parallel` semaphore (`PipelineConfig.semaphore`, which every path carries, a single file and `--parallel 1` included, #849). `Context7HttpFetcher` takes its base URL in its constructor (`CONTEXT7_BASE_URL` in production, or a validated `QUORUM_CONTEXT7_BASE_URL`) and sends `CONTEXT7_API_KEY` or `~/.context7_key` as a bearer token; with neither it makes no request (the first file that wanted docs prints one stderr note for the run), so the integration tests, whose environment `tests/support` strips, have no Context7 egress.

The answer is untrusted. It is read up to 1 MiB, parsed field by field, sorted by `rank` across `codeSnippets` and `infoSnippets`, and cut client-side (the API has no `tokens` parameter) to the policy budget at section boundaries: a section that does not fit is skipped and later ones may still fit, and a line names how many were cut. Only a manifest value that reads as a version (`0.8`, `^4.18.0`, `>=2.0`, `15.x`) is sent; `workspace:*`, `file:`, `link:` and git URLs are not. The budget is 1000 tokens per kept dependency times its usage multiplier, plus 5000 per framework; v1's quality scaling (benchmark score, snippet count) went with the resolve call that supplied it. A 404 `no_documentation_found` is an empty result. Any other failure is said once on stderr and the file is reviewed without that question's docs; when a framework was detected, no search returned docs and at least one failed with a key configured (as a failed v1 framework fetch did; no key is never fatal), the file fails as before (the single-prompt review stops, the axes review without context, with a note). The single-prompt path renders the docs inside `<framework_docs>` in its prompt; each axis gets its own docs after its instructions in the user message, so the system message stays the same for every axis of a file.

## Skill manifests

The axis manifests (`skills/*.toml`) are compiled into the binary. `skill_manifest::load_skills` adds two directories, each tagged with a `SkillOrigin`:

- `BesideBinary`, `<exe dir>/skills/`: identical copies of a built-in, or skills the build lacks. A different copy of a built-in is a load error naming the file. A stale `target/release/skills/` from June 2026 once silently replaced three axes and dropped `test_files_only` (#780).
- `User`, `$QUORUM_HOME/skills/` (`$HOME/.quorum/skills/` when `QUORUM_HOME` is unset): the deliberate override. Replacing a built-in needs its own `calibration_namespace`, because a namespace shared with a bundled skill is an error.

A manifest that cannot be read, parsed or validated, or a `skills` path that is a file or a symlink, fails the load with its path, and `review` exits 3. Only a missing directory means "no skills there".
