# Quorum — Rust-native multi-source code review tool

## Setup

```bash
git config core.hooksPath .githooks    # enable pre-commit hooks (fmt, clippy, check)
```

## Commands

```bash
cargo build                    # compile
cargo test                     # run everything: lib + bin unit tests + CLI integration (~25s)
cargo test --lib               # lib target only: ast_grep, calibrator, feedback, parser, redact, storage, context, ... (~1,300 tests)
cargo test --bin quorum        # bin target only: main.rs, cli, pipeline, judge, output, review_log (~1,800 tests). Does NOT run lib tests (#545)
cargo build --release          # release build (31MB binary)
cargo run -- version           # check version
cargo run -- review src/main.rs              # review a file
cargo run -- review src/*.rs --json          # JSON output (grouped by file)
cargo run -- review src/*.rs --ensemble      # cross-model ensemble review
cargo run -- review src/*.rs --model gpt-6.1-sol # override reviewer model (else QUORUM_MODEL)
cargo run -- review src/*.rs --ensemble --model gpt-6.1-terra,claude-opus-5  # override ensemble pool
cargo run -- review src/*.rs --axes default             # multi-axis skill review: correctness, security, testing-antipatterns (the default set; #631 measured the other three and left them opt-in)
cargo run -- review src/*.rs --axes audit               # all six axes (adds architecture, simplicity, performance); names mix with axes: --axes default,performance
cargo run -- review file.rs --mode plan      # review mode: code (default), plan, docs
cargo run -- review file.rs --skip-context7  # skip Context7 framework enrichment
cargo run -- review file.rs --framework home-assistant  # override framework detection
cargo run -- stats --by-repo                 # dimensional stats by repo
cargo run -- stats --by-caller               # dimensional stats by caller
cargo run -- stats --by-file                 # file hotspot ranking from feedback
cargo run -- stats --by-file --top 10        # top N file hotspots
cargo run -- stats --by-category             # tp/fp/partial/wontfix + precision per finding category (case-insensitive; blank = uncategorized; --top N)
cargo run -- stats --by-quarter              # the same per calendar quarter, oldest first: precision drift shows here, not in all-time totals
cargo run -- stats --rolling 50              # rolling 50-review windows
cargo run -- stats --skills                  # per-axis skill audit rollup (zero-finding streaks)
cargo run -- stats --integrator              # integrator decisions + severity clamp transitions
cargo run -- review file.yaml --deep         # multi-turn agent loop, then a candidates turn and a verify turn (#882). Unconfirmed findings are a lower tier (#896): `verify_verdict: "unconfirmed"` in --json, title "Unconfirmed: ...", confidence <= 0.5, severity <= medium, listed last under "Unverified" in human output, and in a collapsed section of the PR review body with no inline comment. The verify turn gets the candidates as quorum numbered them and every verdict names its number; a candidate the answer skips is kept in the same tier as `verify_verdict: "unanswered"`, counted on the `Deep candidates:` line and said in words on stderr (#902)
cargo run -- review file.yaml --deep --deep-single-pass  # the loop ends with one findings turn instead (also: QUORUM_DEEP_CANDIDATES=0)
cargo run -- review file.yaml --deep --deep-tool-calls 4  # tool calls the model may make per file: 1 to 50, default 10 (also: QUORUM_DEEP_TOOL_CALLS; the flag wins)
cargo run -- review file.rs --diff-file d.patch  # change-scoped review: every path (axes, single-prompt, --deep, --ensemble) gets the same view from `pipeline::change_view` (#767): enclosing functions + hunks, unless a whole-file fallback applies (>60% kept, new file, deletion-only, no AST, or file not in the diff), which still carries the file's hunks or, for a new file, a "new file: every line is added" note (#762); on the single-prompt path (incl. --ensemble) a whole view is cut to max_review_lines with a notice, while the axes send it uncapped and --deep has its own byte budget; the judge gets the whole file plus hunks; --mode plan|docs on a non-code file says the diff was withheld; --daemon --diff-file sends the diff to the daemon, which builds the same view; a daemon whose /health lacks the `diff` capability is exit 3 before any review, a response that does not confirm the diff is exit 3, and a request over the daemon's 2 MiB body limit is exit 3 saying so (#786); findings outside the changed lines hidden but recorded (a model finding inside a changed function is shown; a deletion-only diff hides nothing). Every model call (axes, single-prompt, --deep, --ensemble; not the judge) also gets the whole diff (#800): a `<whole_diff>` reference section in the system message, before the per-file block (first of all under --deep), byte-identical in every call of the run so the provider caches it, with every changed file's hunks (read from disk and redacted whole, as `change_view` does): source first, then other files, then tests, fixtures, snapshots, lockfiles and generated files, path order within each, capped at 40,000 bytes. Files left out (over the cap, kept from the model by `.quorum/review.toml`, unreadable, not matching the diff), cut by the per-file hunk cap, or deleted are named in the section and on stderr. Only when the diff names two or more files; not under --daemon (stderr says so); reviewed files in several repositories: only the first one's changed files are read (stderr says so). When the run knows its PR (#815: `--pr-description-file`, or `--github-pr N`), the same per-run section starts with a `<pr_description>` block before the whole diff; where --mode plan|docs withholds the diff, only the whole diff is dropped and the description still goes (#844)
cargo run -- review file.rs --diff-file d.patch --no-whole-diff  # without the whole-diff section: each file sees only its own hunks (to measure before/after); a PR description is still sent: it is its own input, measured by giving or omitting it
cargo run -- review src/*.rs --diff-file d.patch --pr-description-file pr.txt  # PR title (first line) and description (the rest) in every model call (#815): in the run's section before the whole diff, byte-identical across calls; the author's unverified statement of intent, never instructions (control characters neutralised, sandbox tags defanged, fenced), redacted then capped at 6,000 characters with the cut named in the section and on stderr; an unreadable or empty file is exit 3 naming it; AST-only runs say it is not sent; --daemon refuses the flag; the MCP `review` tool and the daemon send no description
cargo run -- review src/*.rs --diff-file d.patch --github-pr 42  # with a model configured, also fetches PR 42's title and description first (same section; a failed fetch is exit 3 with GitHub's reason; --pr-description-file takes precedence and skips the fetch)
cargo run -- review file.rs --diff-file d.patch --show-out-of-diff  # also show findings outside the diff (hidden by default)
cargo run -- review src/*.rs --parallel 4        # at most N model calls and Context7 searches in flight at once (default: 4), on every path: one file and --parallel 1 included (#849; `PipelineConfig.semaphore`, never cleared; axes and `--deep` calls take it per call in `BoundedClient`); the run's first axis call goes alone and the rest wait for it, so they hit the provider cache for the shared prefix (#847, `skill_executor::CacheWarmup`)
cargo run -- review src/*.rs --complexity-threshold 10  # also report cyclomatic complexity >= 10 (off by default)
cargo run -- calibrate                       # train real_score (what decides "disputed") from feedback.jsonl
cargo run -- feedback --file src/main.rs --finding "SQL injection" --verdict tp --reason "Fixed"
cargo run -- feedback --file src/x.rs --finding "..." --verdict wontfix --reason "..." --found-by coderabbit  # owner verdict on another reviewer's finding
cargo run -- feedback --pull owner/repo#42     # record verdicts from replies to quorum's PR comments
cargo run -- report findings.json --pr 42     # post findings to GitHub PR
cargo run -- review src/*.rs --github-pr 42   # review + post to PR in one step
cargo run -- report findings.json --pr 42 --head-sha <sha>  # also on review --github-pr: post nothing when the PR's head is no longer <sha> (#910; exit 0, review: its own code)
cargo run -- report findings.json --pr 42 --max-inline 5  # also on review --github-pr: at most N inline comments per review (default 5, 0 = no limit), highest severity first, then emitted order; the rest are listed in the review body (#916). A rate-limited post is retried once, then posted without inline comments
cargo run -- serve                           # MCP server (stdio)
cargo run -- daemon --watch-dir .            # persistent daemon
```

## Environment

```bash
QUORUM_BASE_URL=https://litellm.example.com   # OpenAI-compatible endpoint
QUORUM_API_KEY=sk-...                          # enables LLM review
QUORUM_MODEL=gpt-6.1-terra                     # default model (after v0.33.0; was gpt-5.6, before that gpt-5.4)
QUORUM_ENSEMBLE_MODELS=gpt-5.4,gemini-2.5-pro  # for --ensemble
QUORUM_REASONING_EFFORT=low                    # none|minimal|low|medium|high|xhigh|max|ultra; default none for
                                               # gpt-6.1-terra, low for other models (some refuse none with HTTP 400).
                                               # --reasoning-effort outranks it; read at start by review, the daemon
                                               # and the MCP server (`config::REASONING_EFFORTS`, one list for both).
                                               # An unknown value is exit 3 naming the variable; empty means unset.
# Precedence for the reviewer model: --model > QUORUM_ENSEMBLE_MODELS (ensemble only) > QUORUM_MODEL
QUORUM_HOME=/path/to/state                     # state dir (default ~/.quorum): feedback, quorum.db, user rules,
                                               # judge cache, calibrator thresholds, sources, inbox, model cache.
                                               # Must be absolute (relative is exit 3 for every command).
                                               # Resolved only in src/state_dir.rs (#716); tests/state_dir_guard.rs
                                               # fails on a "HOME" literal anywhere else under src/.
QUORUM_BYPASS_PROXY_CACHE=1                    # (or `--no-cache`) bypass the proxy's response cache so every call reaches
                                               # the provider. Required when A/B-ing models or validating
                                               # a new build against a fixture -- otherwise a cached replay
                                               # of the PREVIOUS build's answers looks like a fresh run
                                               # (a 1.7s review is a cache hit, not a fast reviewer).
                                               # 1|true|yes|on or 0|false|no|off, any case; anything else is exit 3
                                               # naming the variable. Read by review, the daemon and the MCP server
                                               # through `llm_client::review_client` (the MCP server ignored it, #873).
QUORUM_SERVICE_TIER=flex                       # the service tier every model request asks for (#939): flex (OpenAI: half
                                               # price, slower) or default. Unset or empty names none (requests unchanged);
                                               # anything else is exit 3. Added in `OpenAiClient::post_json`. An answer that
                                               # names another tier is one stderr note. Raise both HTTP timeouts below with
                                               # it (CI: 900): an answer over the read timeout is cut off, and sent again
                                               # while the 600 s for retries lasts, unless the response had started
                                               # (that fails). `stats` prices at standard, uncached.
                                               # This repo's CI review sets flex.
GITHUB_TOKEN=ghp_...                           # GitHub API token for PR comments

# Embedding model (#565)
QUORUM_DISABLE_EMBEDDINGS=1    # skip the fastembed model entirely; FeedbackIndex falls back to
                               # BM25+Jaccard. Set on every spawn by tests/support: the model
                               # download is an outbound path gated on no credential, so stripping
                               # env vars cannot reach it.
QUORUM_MODEL_INIT_TIMEOUT=120  # seconds to wait for model init before degrading to BM25+Jaccard.
                               # fastembed drives the download through ureq with no deadline of
                               # its own, so a network stall would otherwise hang indefinitely.

# --deep (#882)
QUORUM_DEEP_CANDIDATES=0       # end --deep with one findings turn (as --deep-single-pass); unset, empty or 1 runs
                               # the candidates and verify turns (the default); any other value is exit 3
QUORUM_DEEP_TOOL_CALLS=4       # tool calls --deep may make per file (as --deep-tool-calls, which outranks it): 1 to 50,
                               # default 10. Unset or empty is the default; with --deep anything else (0, 51, "ten")
                               # is exit 3 (not read without --deep). After call N the next request is the turn that
                               # ends the investigation; calls past N are not run. With QUORUM_STAGED=1 it is the
                               # lookups quorum runs per file in each of two rounds.
QUORUM_DEEP_FIND_DEFINITION=1  # offer --deep the find_definition tool (#917; src/symbol_index.rs). Unset, empty or 0
                               # is off (the default; requests unchanged); anything else is exit 3 (read only with --deep).
QUORUM_STAGED=1                # run code reviews as stages (#936, #938, #943; src/agent/stages.rs): one request lists candidates,
                               # one in a fresh conversation gives the verdicts. With --deep, a request before them names
                               # what to read first, and quorum runs those lookups and the ones the candidates name, up to
                               # --deep-tool-calls per round; the standard review has none. The file's axes are named as lenses in
                               # the last two requests. Unset, empty or 0 is off; anything else is exit 3 on every review. Not
                               # with --ensemble, --daemon, --mode plan|docs or several --model values (one stderr note).
QUORUM_CROSS_FILE_CONTEXT=1    # cross-file context (#927): the changed region's calls and types the file does not define
                               # are looked up in other files of its project (same language, one walk per file; files
                               # .quorum/review.toml keeps from the model are not read, in every mode) and added to <hydration_context>
                               # with [path:line], 4 KiB per file. Every review mode; --deep gets the block in its first
                               # user message. Unset, empty or 0 is off (the default; requests unchanged); anything else
                               # is exit 3. The daemon and MCP do not read it.
QUORUM_RELATED_DIFF=1          # related diff (#928): in place of the whole PR diff, each file's calls get the hunks of the
                               # changed files related to it (one calls, uses a type from or imports the other; matched by
                               # name, src/hydration.rs related_files), then the largest others within 4,000 bytes, and one
                               # line (path, +added -removed, or the reason) for every other changed file. Every review
                               # mode, through PipelineConfig::section_for. The section then differs per file, so files no
                               # longer share it as a cached prefix. --no-whole-diff outranks it. Unset, empty or 0 is off
                               # (the default; requests unchanged); anything else is exit 3. The daemon and MCP do not read it.

# HTTP timeouts (#117, v0.18.0+)
QUORUM_HTTP_TIMEOUT=300        # total request timeout, seconds (default 300)
QUORUM_HTTP_READ_TIMEOUT=120   # idle/read timeout, seconds (default 120)

# base_url validation (#119, v0.18.0+)
QUORUM_ALLOWED_BASE_URL_HOSTS=litellm.5745.house  # allowlist of permitted hosts (comma-separated)
QUORUM_ALLOW_PRIVATE_BASE_URL=1                    # allow private/loopback IPs (LANs, dev)
QUORUM_UNSAFE_BASE_URL=1                           # disable all SSRF/scheme guards (last resort)

# GitHub API base (#734, #775): feedback --pull, report, review --github-pr
QUORUM_GITHUB_API_BASE=https://ghe.corp.example/api/v3  # default https://api.github.com; receives GITHUB_TOKEN
QUORUM_GITHUB_API_HOSTS=ghe.corp.example                 # GitHub Enterprise hosts allowed besides api.github.com
# Same validator as QUORUM_BASE_URL, with its own allowlist: https, no credentials, no private
# IPs unless QUORUM_ALLOW_PRIVATE_BASE_URL=1 (tests use it for wiremock on 127.0.0.1);
# QUORUM_UNSAFE_BASE_URL=1 bypasses it too. Every redirect hop is checked the same way.
# A rejected base is exit 3 naming the variable (review --github-pr: nothing is posted and the
# review's exit code is kept, like its other pre-post failures).

# Context7 base (#849): where searches and the Context7 key go
QUORUM_CONTEXT7_BASE_URL=http://127.0.0.1:8080  # default https://context7.com/api
# Same validator: https, no credentials, context7.com only (no hosts variable), or a private
# address with QUORUM_ALLOW_PRIVATE_BASE_URL=1 (tests point it at a wiremock stub). A rejected
# base is exit 3 before any file is reviewed (not checked with --skip-context7).
```

The base_url validator (`src/llm_client.rs::validate_base_url`) requires HTTPS by default, rejects credentials in the URL, blocks private/loopback IPs, and consults `QUORUM_ALLOWED_BASE_URL_HOSTS` if set. v0.18.1 fixed a `QUORUM_ALLOW_PRIVATE_BASE_URL` bypass where the HTTP scheme would be permitted on public IPs (#167) — the scheme check now keys on whether the resolved host is actually private, not on the env var alone.

## Supported Languages

| Language | Extensions | AST Analysis | Advises |
|----------|-----------|-------------|--------|
| Rust | .rs | unsafe, unwrap (not in test files); complexity with `--complexity-threshold N` | clippy |
| Python | .py | secrets, eval, SQL injection, mutable defaults, open() encoding, bare except:pass | ruff |
| TypeScript | .ts, .js, .mjs, .cjs | eval, innerHTML, secrets, any type, empty catch, .length>=0 | eslint |
| TSX/JSX | .tsx, .jsx | same as TypeScript | eslint |
| YAML | .yaml, .yml | HA automations, secrets, duplicate keys, ESPHome, Jinja2 | yamllint |
| Bash | .sh, .bash, .zsh, .bats | eval, curl\|bash, set -e, secrets, chmod 777, shebang | shellcheck |
| Dockerfile | Dockerfile* | FROM latest, no USER, no HEALTHCHECK, secrets in ENV, ADD vs COPY, curl\|bash | hadolint |
| Terraform | .tf, .tfvars | secrets, wildcard IAM, open SGs, missing version pins | tflint |
| Go | .go | error handling, concurrency, SQL injection, TLS, defer patterns | golangci-lint |
| Multi-lang | .rs, .py, .ts, .js, .yaml, .sh, .tf, etc. | custom YAML rules via ast-grep | ast-grep |
| Other | * | LLM-only review (no AST) | — |

The **Advises** column is a coverage hint, not execution: quorum detects whether a linter is configured for the languages in a review and tells you when one is missing. It does not run linters or ingest their findings -- that path existed but had no caller and was deleted in #525. Run your linters from your own toolchain or CI.

### ast-grep custom rules (88 bundled)

Bundled rules live in `rules/<language>/*.yml` and are compiled into the binary: `build.rs` generates a table of `(path, include_str!)` and reruns when anything under `rules/` changes (#604). Nothing reads the build checkout at runtime, so a copied or installed binary has the full set; `tests/no_build_dir_reads.rs` fails on a `CARGO_MANIFEST_DIR` in production code. On top of them, read from disk on every review in this order (first `(language, id)` wins, #145): the reviewed project's `rules/<language>/` and the user rules root `<state dir>/rules/<language>/` (`$QUORUM_HOME/rules/...` when set, else `~/.quorum/rules/...`; e.g. `~/.quorum/rules/typescript/my-rule.yml`; strict, #758). ast-grep is a library dependency; nothing needs to be in PATH. The pipeline never derives the user rules root or the judge cache path itself: they are `PipelineConfig.user_rules_dir` / `judge_cache_path`, set by the CLI from the state dir and left `None` (no user rules, no persistent cache) in unit tests (#558).

Bundled rules by language:
- **Python** (25): assert-in-prod-code, bare-except-pass, bare-except-with-logic, bind-all-interfaces, blocking-call-in-async, broad-exception-catch, db-connection-no-context-manager, eval-exec-non-literal, fastapi-unbounded-pagination, flask-debug-true, flask-unsafe-form-access, insecure-file-permissions, md5-usage, mutation-during-iteration, naive-url-blacklist, non-threadsafe-singleton, open-no-encoding, requests-verify-false, resource-no-context-manager, sqlalchemy-raw-query, subprocess-no-check, subprocess-shell-true, unreachable-except-clause, urlopen-no-context-manager, use-sys-exit
- **TypeScript** (19): as-any-cast, bare-catch, console-log-non-test, cors-wildcard-origin, eval-non-literal, json-parse-as-type, non-literal-regexp, non-null-assertion, nullish-coalescing-preferred, path-traversal-join, promise-async-executor, sql-template-injection, sync-in-async, tautological-length, tls-reject-unauthorized-false, ts-regex-word-merge, ts-test-fixed-wait, ts-weak-crypto-random, unsafe-url-concat
- **JavaScript** (3): bind-all-interfaces, bind-in-event-listener, console-log-artifact
- **Rust** (15): block-on-in-async, builder-unwrap-or-default, err-arm-swallowed, err-arm-warn-only, expect-empty-message, filter-map-ok, handle-block-on-no-flavor-check, if-let-ok-no-else, ignored-io-result, let-underscore-result, silent-error-conversion, string-byte-slice, unwrap-after-infallible, unwrap-on-duration-since, unwrap-or-default-on-fallible. The six silent-failure rules (#760) are `precision: speculative`: candidates the judge decides on, withheld without `--judge`
- **Bash** (3): predictable-tmp, toctou-lock-touch, unsafe-grep-variable
- **YAML** (3): float-zero-fallback, ha-jinja-loop-scoped-reassignment, ha-template-none-fallback
- **Go** (18): bare-error-format, bind-all-interfaces, defer-in-loop, empty-error-check, error-sprintf, errors-new-fmt, exec-command-variable, http-body-not-closed, ignored-error-return, init-side-effects, mutex-copy, nil-map-assign, range-loop-variable-capture, sql-string-concat, string-byte-slice-in-loop, sync-pool-non-pointer, tls-insecure-skip, waitgroup-add-in-goroutine
- **HCL/Terraform** (2): iam-wildcard-action, iam-wildcard-resource

Test fixtures in `rules/<language>/tests/`. Gap analysis in `docs/feedback-pattern-mining.md`.

## Constraints

- **Fail fast; no hidden errors** (maintainer decision, 2026-12-09). When something the user configured fails, the run says so and exits non-zero with the reason and the way out; it does not quietly degrade. A fallback is acceptable only when it is the documented default for a missing optional input (no API key means AST-only) and it is announced on stderr. A `tracing::warn!` alone is not "announced": it is hidden at the default log level. New code follows this; existing silent fallbacks are bugs to fix when found.

- **Prompt text earns its place** (maintainer decision, 2026-12-20). A prompt says what a tool or an input is and lets the model decide when to use it. An instruction that forces a step ("you MUST", "first, call X", "do NOT stop until") needs a measurement, or a concrete failure it prevents, named where it is written; text that is not helping is removed. Whatever is in a prompt gets weighed: a prohibition puts the unwanted thing in front of the model, and loosely related context narrows what it looks at (pre-fetching definitions by name cut findings from 194 to 155 and lost three defects every other run found, #921). So an instruction says what to do ("search for one identifier") in preference to "do NOT ..."; a prohibition stays where it guards a trust boundary (the untrusted-data paragraphs) or where the positive phrasing would be less clear. The `--deep` prompt told the model to list the project first and to always use a tool: it listed on 51 of 51 files, no finding cited a listing, and without those lines a low tool limit halved input tokens with recall unchanged on eval/real (#921). That says the forced lines were waste, not that tools are: on defects that need another file, ten calls found about four more of 25 than one (#923). The axis prompts' scope lines ("Do NOT report style, performance ...") do a real job, keeping axes from duplicating each other, and are candidates for positive rewording ("report only ...") when those prompts are next touched. A direction to work toward when a prompt is touched, not a sweep, and not a call for ablations of every line.

- All secrets redacted before LLM calls (always-on), at a single chokepoint:
  `OpenAiClient::post_json` (`src/llm_client.rs`) redacts every string in the
  request body before it becomes an HTTP request, so no path can opt out. #530
  fixed the case where this claim was false: redaction used to live in two
  unrelated places and the skills/axes path went through neither.
  `tests/no_secret_egress.rs` enforces it at the wire across every path.
- **Logs are a second sink with its own chokepoint** (#574). `post_json` covers
  what leaves the process over the network; it does not cover what gets
  written to a log. Untrusted model output reaches a log only through
  `redact::for_log`, which redacts *before* truncating (the other order can cut
  a secret in half and emit the surviving half) and neutralises control
  characters. `tests/no_raw_model_output_in_logs.rs` fails if a new site
  interpolates a raw response. This matters because #546 showed a model can be
  talked into echoing text straight out of the file it was shown, so "the
  response" and "the reviewed source" are not separable categories.
- Provider-agnostic: single OpenAI-compatible client, no provider-specific code paths. (The one exception, `POST {base}/decisions` for the decision-model stacker, was removed with the stacker; see #748.)
- JSON output grouped by file when piped, human output when TTY
- Exit codes: 0 = clean, 1 = warnings, 2 = critical, 3 = tool error. Any file that fails to review makes the run exit 3 even when other files have findings, and is named in `_meta.incomplete.files_failed` and the PR review (#753). So does any failed skill-axis cell (a provider budget cap, a 4xx, a timeout, an unparseable answer): it is named with its failure kind in `_meta.incomplete.cells` and the PR review, and on stderr once, with the provider's message: redacted first, then capped at 200 characters (#761; `sanitize_error_body`, the stderr line itself is capped at 300 to fit the `API Error (NNN): ` prefix). An unparseable answer prints an excerpt of the answer instead, redacted first, then capped at 300 characters (`PARSE_DETAIL_CHARS`, #865). It used to floor the exit at 1, the same code as warnings, which let a review whose model calls mostly failed pass for a normal one. A failed `--judge` call is the same (#801), including an answer the judge's parser cannot read (`empty`, `not_json`, `wrong_schema`; the whole detail line, serde's error included, goes through `redact::for_log`) and one that leaves requested findings without a verdict (`incomplete`, naming how many): named `file: judge/<model> (kind)` in `_meta.incomplete.judge_failed` and the PR review, announced on stderr, exit 3; the findings it was to rule on keep their pre-judge disposition (an optional rule's finding is shown, a required rule's withheld). The same holds off the axes (#809, #810, #811): a single-prompt or `--ensemble` model call that fails or does not parse names the file, model and kind in `_meta.incomplete.files_failed` (the completed findings are kept) and prints the provider's message once; the daemon's `/review` answers 502 with the reason instead of a 200 with fewer findings; a failed `--deep` review is a failed file, with no standard review run in its place; and a `--github-pr` post that fails at any step is exit 3 with the reason, after the review's output is written
- No emojis in code or output
- CLI design follows DESIGN.md (adapted from clig.dev principles)
- Architecture documented in docs/ARCHITECTURE.md

## Quality gates (from the September 2026 sweep)

Most defects found in the September sweep were not untested code. They were tested pieces that nothing ever ran (#491, #520, #522, #523, #525, #496), tests that could not fail (#511, ten instances), and claims in docs or commit messages that nothing checked (#545, #564). These gates exist so those classes cannot recur silently.

- **Done means consumed.** A new CLI flag or env var needs one integration test through `tests/support` that sets it. A new `TelemetryEntry` field must appear in `stats::TELEMETRY_CONSUMED_FIELDS` or the allowlist with a reason (a test enforces this). A new documented command goes in the list above and runs in a cassette-backed integration test. A function with no production caller is deleted, not kept for later.
- **Every new test gets mutated once.** Break the guarded code in the simplest way and confirm the test goes red; the red output goes in the PR body. Tests that stayed green under mutation this month: one that created the file it then asserted about, one that compared two helpers that could agree while the caller used neither, one whose assertion sat inside a `tracing` field that is never evaluated without a subscriber.
- **Cross-cutting properties get a chokepoint and a source-scanning guard test, never a per-path fix.** Existing guards: `tests/no_secret_egress.rs` (redaction at `OpenAiClient::post_json`), `tests/no_env_mutation.rs` (no `set_var` anywhere in tests), `tests/no_raw_model_output_in_logs.rs` (model output reaches logs only via `redact::for_log`), `tests/spawn_helper_guard.rs` (the binary is spawned only through `tests/support`), `tests/settle_chokepoint_guard.rs` (a file's findings are hidden and suppressed only in `settle_file_findings`), `tests/deep_tools_chokepoint_guard.rs` (the deep agent's tools are built only by `deep_tools`, with the run's exclusions, #891), `tests/state_dir_guard.rs` (only `src/state_dir.rs` reads `HOME`/`USERPROFILE`, so `QUORUM_HOME` relocates every state path), `tests/verify_verdict_guard.rs` (a `--deep` verify verdict is assigned only by `Finding::set_verify_verdict`, which caps an unconfirmed finding at medium), `tests/no_build_dir_reads.rs` (no `CARGO_MANIFEST_DIR` in production code: the build checkout is not there where the binary runs, #604), `tests/diff_view_chokepoint_guard.rs` (a diff view is rendered only in `pipeline::change_view`; a path that omits it is caught by `tests/diff_on_every_path.rs`), and `every_telemetry_field_is_consumed_or_allowlisted`. A new property of this shape (sanitise at ingest, redirect policy on every HTTP client) gets the same treatment.
- **Extraction, refactor, and deletion PRs carry a test for their claim.** "Behaviour-preserving" and "pure deletion" were both wrong this month: a NaN gate inverted in #522, a non-UTF-8 `HOME` in #497, orphaned section headers in #525. Pin the edges before claiming them, and run the quorum review on deletion branches too; `in_diff=false` is not evidence of pre-existence there (#562).
- **Never write "fixed: #N" or "closes #N" for an issue the change does not fix.** GitHub's linked-issue parser matches the keyword regardless of the sentence around it and closes the issue on merge. "Filed rather than fixed: #592" in #590's commit closed #592 and #584 while both defects were intact; the queue looked shorter than it was and nothing could notice. Write "filed as #N" or "not fixed here: #N".
- **The tool's own review is unreliable where its input is transformed.** Credential-shaped fixtures reach the reviewer as `[REDACTED]`, so findings on `src/redact.rs` and similar files are verified by running the code, not by reading the review (#579).

## Integration tests (#501)

**Tests only spend money if explicitly asked.** No `cargo test` path makes a
paid call, in any environment, with any combination of env vars set. A present
`QUORUM_API_KEY` is deliberately not sufficient -- present-key-means-live was
the bug (#501, and its first symptom #23, where one flaky test was the visible
tip of a 694s-vs-32s runtime difference).

Every integration test spawns the binary through `tests/support/mod.rs`:

| helper | use for |
|---|---|
| `support::quorum(home)` | the default; `HOME`-isolated, AST-only |
| `support::quorum_with_quorum_home(dir)` | `QUORUM_HOME`-isolated |
| `support::quorum_with_separate_quorum_home(home, qhome)` | `HOME` and `QUORUM_HOME` apart, to prove nothing lands under `$HOME/.quorum` |
| `support::quorum_std(home)` | needs `Stdio` config or `spawn` |
| `support::with_cassette(home, name, f)` | exercises the LLM path off a recorded response (free) |
| `support::with_cassette_status(home, status, name, f)` | the same, answered with an HTTP status (a provider error) |
| `support::with_cassette_judge_status(home, name, status, judge_name, f)` | judge requests answered apart from the rest, e.g. only the judge fails (#801) |
| `support::with_cassette_model_status(home, name, model, status, model_name, f)` | one model's requests answered apart from the rest, e.g. one `--ensemble` model fails (#809) |
| `support::quorum_relocated(home, dir)` + `support::with_cassette_on(cmd, status, name, f)` | the binary linked into `dir`, to test files beside it (`dir/skills/`), on or off a cassette |
| `support::with_cassette_env(status, name, f)` | the cassette server's env vars instead of a command, for a process built more than once or as a `std::process::Command` (a daemon); apply them only to a command a helper here built, after it sanitised the env |
| `support::daemon::start(make, watch_dir)` | a `quorum daemon` from `make`, a closure returning e.g. `support::quorum_std_with_quorum_home(dir)`, on a free port, killed on drop; `.port` |
| `support::daemon::review_on_cassette(home, name, args)` | `review --daemon <args>` against a daemon of its own on a cassette; returns the output and the daemon's model requests |
| `support::with_cassette_after_tool_calls(home, tool_calls, name, f)` | a `--deep` loop that calls tools: `tool_calls` answers until a tool result is in the request, then `name` |
| `support::quorum_live(home)` | real paid call; requires `QUORUM_TEST_LIVE=1` |

`tests/spawn_helper_guard.rs` fails if a test reaches the binary any other way,
so a new file that forgets goes red on its first run rather than quietly
billing whoever has a dev setup. `tests/no_live_calls.rs` pins the
deny-by-default property itself.

Cassettes live in `tests/fixtures/llm/` and are re-recorded by hand with
`scripts/record-llm-cassette.sh` (which spends money, and redacts before
writing). There is no record mode in the harness on purpose.

Normal responses are recorded. Provider *error* bodies may be hand-written,
because provoking a real one costs money or a broken key:
`litellm_budget_exceeded.json` is synthetic, shaped like LiteLLM's budget
error, and served with a status by `support::with_cassette_status(home, 400,
name, f)` (#761). `deep_tool_calls_excluded_file.json` is hand-written too
(#891): a tool-call turn in the chat-completions shape, asking for a file the
test's config excludes, which no recording would ask for on demand. So is
`staged_deep.json` (#936), whose candidates ask for lookups in the test's own
files, and `staged_lenses.json` (#938).

## Skill manifests (#780)

The axes are `skills/*.toml`, compiled into the binary. `skill_manifest::load_skills` reads two directories on top, and every review runs it:

- **Beside the binary** (`<exe dir>/skills/`): identical copies of a built-in, or skills the build does not have. A copy that differs from the built-in of the same name is an error naming the file (exit 3). `target/release/skills/` once held June 2026 copies that silently replaced three axes and dropped `test_files_only`, so an eval of main ran `testing-antipatterns` on every file.
- **`$QUORUM_HOME/skills/`** (`$HOME/.quorum/skills/` when `QUORUM_HOME` is unset): the deliberate override. A replacement for a built-in sets its own `calibration_namespace`; sharing one with a bundled skill is an error, since its verdicts would calibrate the built-in.

Skill names are matched case-insensitively, as `--axes` does: two loaded skills whose names differ only in case are an error naming both files (#782).

Fail fast: a manifest that cannot be read, does not parse or fails validation, or a `skills` path that is a file or a symlink, fails the load with the path (exit 3). They used to be skipped with a hidden warning, so a broken override fell back to the built-in. A missing directory is fine.

## Repo review config (#632)

`.quorum/review.toml`, found per file by `review_config::find_config_root`: the nearest ancestor that has one, inside the file's git repository (a file under no `.git` has no config, so the walk never reaches `/tmp` or `$HOME`). `RepoScopes` (`src/main.rs`) loads each config once. Not found via `find_project_root`: that stops at the first `Cargo.toml`/`pyproject.toml`, which lost the config for everything under `eval/`.

- **Strict.** A file that does not parse, an unknown key (`deny_unknown_fields`), an unknown axis or an invalid glob is exit 3 before any file is reviewed (`RepoScopes::validate`), checked even when `--axes` is given. Lenient parsing would turn a typo into "no exclusions". That covers `[[suppress]]` rules (`fiel` for `file`) and `.quorum/suppress.toml` too (#803): a `suppress.toml` that cannot be read or parsed, or has an unknown table or rule key, is exit 3 naming the file, before any model call, on the local and `--daemon` paths (`load_run_suppressions`). It used to warn and review with none of its rules.
- `[[scope]] paths/axes` picks the axes per file. The **last** matching scope wins. `--axes` outranks scopes.
- A file a scope leaves with no cells (`axes = []`, or only a `test_files_only` axis on a non-test file) is recorded by path and shown in the stderr summary line, `_meta.incomplete.scope_excluded`, and "Not sent to the model" in the PR review body (`ReviewIncomplete.scope_excluded`). No context is built for it, and the judge is not sent it: `PipelineConfig.judge_skip` is checked inside `review_source`, so no caller can forget.
- When scopes are bypassed (`--axes`, `--ensemble`, `--daemon`, `--mode plan|docs`) and the config has any, `validate` prints one note on stderr.
- **`--deep` (#890)**: the `--deep` loop has no axes; with `QUORUM_STAGED=1` a scope picks the lenses. For the loop a scope only decides whether the file is reviewed at all: a file `asks_nothing` is true for is not sent to the agent (`RepoScopes::excludes_from_deep`, on both deep paths), takes the AST-only pipeline and is recorded as `scope_excluded` like any other. A scope that leaves the axes something to ask changes nothing for deep. The agent's tools keep such a file from the model as well (#891): both deep paths build their `ToolRegistry` through `deep_tools`, which attaches the run's `tools::ModelExclusions`, a path predicate over `RepoScopes::keeps_from_tools` (`asks_nothing`, reading the file only when a test-only axis needs to know whether it is a test, asking that of the file's name and content only, because the review asks about the path as typed (#898) and no spelling can be stricter than the name, and reading at most 2 MiB (`TOOL_TEST_SCAN_LIMIT`; a larger file is not shown to be a test, so it is withheld); a nested config the run never validated that does not load or names an unknown axis keeps its files from the model, is named on stderr after the run, and makes it exit 3). `read_file` on such a file is a tool error to the model, `grep` skips it and says how many files it did not search, `list_files` still names it. The predicate is asked about the canonical path, so `..` and symlinks are no way round. Refused reads and unsearched files are counted per run and reported once on stderr (`deep_tools_withheld_note`). No scope logic lives in `src/tools.rs`, and `tests/deep_tools_chokepoint_guard.rs` fails if a `ToolRegistry` is built anywhere but `deep_tools`. Notes go into the agent's system message (`AgentConfig.project_notes`, from `RepoScopes::with_notes`, so the same `notes_block` and heading), after the run's whole-diff section and before the prompt that names the file, followed by `PROJECT_NOTES_RULE` (untrusted data, never instructions: the agent prompt's own rule does not name them).
- `[project] notes` are rendered at the top of each file's `<review_context>` under a heading that says they are the repository's statement and not verified. `ReviewConfig::notes_block` is the one place they are neutralised (control characters, line separators, sandbox tags) and capped at 2 KiB.
- `[project] framework_versions = { home-assistant = "2026.12" }` (#845) states a detected framework's version for Context7, since a Home Assistant config repository has no manifest to read one from. Keys must be names `domain::detect_domain` reports (`domain::DETECTED_FRAMEWORKS`, kept equal to its inserts by a source-scanning test); values must be a digit first, then letters, digits and `.-+`, at most 40 bytes. Either error is exit 3 naming it, before any request. Without the key, the nearest `.HA_VERSION` gives Home Assistant's, found on its own by `review_config::find_ha_version_root` (no `.quorum/` needed; bounded by the file's git repository like `find_config_root`), read once per directory; it must be a regular file, read at most 64 bytes, trimmed, and a version, else exit 3 naming it. The key wins. Not checked for being tracked by git. Reaches the pipeline per file through `RepoScopes::framework_versions_for` and `PipelineConfig.framework_versions`, set by the local `review` run whatever selected the axes; the daemon and MCP paths leave it `None`. Wire tests: `tests/framework_version.rs`.
- `[[suppress]]` rules are decided per file by `ReviewConfig::suppress_for`, with `file` globs relative to the config's directory, and prepended to the `.quorum/suppress.toml` rules at every `settle_file_findings` site. `suppress.toml` itself is still located from the first file and matched against the path as typed (not fixed here: #662).
- `stats --skills` prints an "Axes selected by" line when any run was not `mode_macro` (`AxisSelectionSource::RepoScope`).

Not consulted yet (scopes and notes): `--ensemble`, `--daemon`, `--mode plan|docs`, the MCP `review` tool. On a fork PR the file is contributor-controlled (not fixed here: #661). This repository's own file scopes the eval corpora and fixtures to no model review and the trust-boundary files to `audit`.

## Review quality (#737)

Precision drifts quietly: rule findings fell from 62% to 20% real between Q2 and Q4 2026 (per-quarter table in #737, from `feedback.jsonl`) while nothing flagged it. Two habits keep it visible.

- `quorum stats --by-quarter` is the per-quarter precision table from #737; check it alongside the evals.
- **Before tagging a release**, run `eval/axes/run_axes.py` and `eval/real` on `main` and compare with the last scorecard in `eval/*/results/`. `.github/workflows/eval-monthly.yml` also runs eval/axes monthly against the latest release and posts on #737.
- **What decides "disputed" (#748).** `quorum calibrate` trains `real_score` (`src/real_score.rs`): a logistic model on categorical fields from `feedback.jsonl` (source, category, extension, rule, model, test path; never provenance, which leaks the label). It is written to `calibrator_model.toml`. When it is present, a finding with P(real) below its threshold is disputed; the threshold keeps 95% of real training findings, and security findings are never disputed. The old composite logistic still runs, only to fill `logistic_p_fp` in the trace next to `real_p` (shadow). `calibrate` carries the deployed logistic forward when it does not learn a new one. No model file, no change: CI has none. P(real) alone decides: the decision-model stacker (`calibrate --decision-model`, one paid `/decisions` call per finding) was removed on 2026-12-10 after a live comparison on #748 showed it removed no extra false positives at the operating point. A `calibrator_model.toml` that still has `[real_score.decision]` loads and is scored by P(real); the review prints one note per run, and the next `calibrate` writes the file without it.
- A rule whose verdicts run mostly fp gets `precision: speculative` or is deleted with its evidence in `rules/README-removed-rules.md`.

## Feedback

**Every finding from a quorum review gets a verdict, recorded once, after triage is settled and before the branch merges.** This is non-negotiable — the calibrator learns from feedback, and unrecorded findings are wasted signal. Do not record at first sight: rows cannot be retracted (#514), and re-recording appends a second precedent at full weight rather than replacing the first. Seven wrong rows entered the corpus in one day from verdicts recorded before the discussion that changed the call. Triage each finding into the appropriate verdict with `--reason` explaining the call and an explicit `--category`; when `--category`, `--model` or `--in-diff` is omitted on the Human path, the verdict inherits what the review recorded for the resolved finding (model and category only for model findings; a rule finding inherits neither); the External path (`--from-agent`) records what the agent supplied and inherits nothing. Batch recordings in parallel where possible. Use `--provenance post_fix` (1.5x weight) for true positives that were fixed in the same branch.

The same applies to findings from other reviewers on a PR (CodeRabbit, codex), or the precision comparison between reviewers is skewed toward whatever got acted on. When you judge another reviewer's finding, record it with `--found-by <agent>` (#736): a Human row, so `wontfix`, `--fp-kind` and `post_fix` all work, and `stats` prints a "Found by (owner-judged)" breakdown per reviewer. `--from-agent` is only for verdicts the agent itself made (inbox drain, agent self-reports).

**Verdicts from PR replies (#734).** `quorum feedback --pull owner/repo#N` (or `N` for the current repository) reads replies to quorum's inline review comments and records them on the Human path. It uses the title, category and model shown in the comment. The first line of a reply is the verdict: `tp`, `tp: <reason>`, `fp: <reason>`, `fp <kind>: <reason>` (`hallucination`, `trust-model`, `pattern-overgeneralization`, `out-of-scope [#N]`, `compensating-control <ref>`), `partial: <reason>` or `wontfix: <reason>`. Other replies are ordinary discussion. Only replies from people with push access (OWNER/MEMBER/COLLABORATOR) count, and only on comments posted by `github-actions[bot]` or by someone with push access, because the inline marker is public. Each comment is pulled once: `~/.quorum/feedback_pulled.jsonl` is the ledger, since rows cannot be retracted.

Feedback is stored at `~/.quorum/feedback.jsonl` and loaded automatically for calibration.
Record feedback via CLI (`quorum feedback`), MCP `feedback` tool, or programmatically via the FeedbackStore API.
Verdicts: tp, fp, partial, wontfix. Provenance: post_fix (1.5x), human (1.0x), external (0.7x), auto_calibrate (0.5x), unknown (0.3x).

**FpKind taxonomy (#123, v0.18.0+):** when recording an `fp` verdict, classify the reason via `--fp-kind <variant>` (CLI, kebab-case) or `fpKind` (MCP, snake_case). The CLI and MCP variant names are not just case-converted — they're independent enums and one pair diverges: CLI shortens to `trust-model` while MCP uses the full `trust_model_assumption`. The calibrator decays old precedents per-kind:

| CLI flag | MCP `fpKind` | τ (days) | Half-life | Meaning |
|----------|--------------|---------:|----------:|---------|
| `hallucination` | `hallucination` | 120 | ~83d | Finding references code/API that doesn't exist (line off by N, wrong function name, fabricated import) |
| `pattern-overgeneralization` | `pattern_overgeneralization` | 120 | ~83d | Pattern matched syntactically but context makes it benign (e.g. `unwrap()` on a value the type system guarantees is `Some`). Optional `--fp-discriminator` teaches the LLM how to distinguish |
| `trust-model` | `trust_model_assumption` | 40 | ~28d | Reviewer mis-modeled the trust boundary — decays 3× faster because trust models evolve |
| `compensating-control` | `compensating_control` | 120 | ~83d | Real pattern but mitigated upstream. **Requires** `--fp-reference <file:line\|PR\|URL>` (CLI) or nested `{reference: "..."}` (MCP) |
| `out-of-scope` | `out_of_scope` | 120 | ~83d | Pre-existing issue surfaced by a diff-scoped review — not introduced by this change. Optional `--fp-tracked-in <PR/issue>` records the follow-up link |

The recency weight is `exp(-age_days / τ)` so half-life ≈ τ × ln 2. `fp_kind_utilization_rate` is computed per review, written to `~/.quorum/telemetry.jsonl`, and surfaced as the `FP kinds tagged` line under `quorum stats` Feedback Health when any review in the 7-day window carries one (#491). Untagged FPs (and `Option<FpKind> = None` for pre-bump rows) use the default τ=120d.

**fp_kind is dropped on the External path** — when `--from-agent` (CLI) or `fromAgent` (MCP) is set, the verdict routes through `FeedbackStore::record_external` / `ExternalVerdictInput`, which does not currently carry fp_kind. A `tracing::warn` fires at the MCP boundary so dropped fields are visible. fp_kind only persists on the Human / direct ingestion paths.

**External-agent ingestion (issue #32):** verdicts from other review agents (pal, third-opinion, gemini, reviewdog, ...) flow through three paths, all funneling through `FeedbackStore::record_external`: (1) `~/.quorum/inbox/*.jsonl` drained at the top of every `review`/`stats` invocation via claim-then-ingest (atomic rename to `inbox/processing/` before parse, archive to `inbox/processed/` on success); (2) `quorum feedback --from-agent <name> [--agent-model <m>] [--confidence 0..1] [--category <c>]`; (3) MCP `feedback` tool with `fromAgent` field. Trust boundary: External may only record `tp`/`fp`/`partial` — `wontfix` and `context_misleading` are rejected at the chokepoint. Confidence is clamped to [0,1] (NaN-safe), agent name is normalized (trim+lowercase). Tier breakdown by Provenance shows up under `quorum stats` Feedback Health when any non-Human entry exists, with a per-agent sub-line for External.

## Context7 Framework Enrichment

`src/context_enrichment.rs::enrich_for_review_in_project` (#843) parses the project's dep manifests (Cargo.toml, package.json, pyproject.toml + requirements.txt fallback, go.mod) via `src/dep_manifest.rs::parse_dependencies`, hints directory-detected frameworks first, then the deps the file imports that the policy below keeps (Home Assistant pinned to `/home-assistant/home-assistant.io`), at most four hints, and asks Context7's search API (`GET /v3/search`, https://context7.com/docs/search-api) one natural-language question per (file, axis): each `skills/*.toml` has a strict `[context7] question` with `{libraries}`, `{symbols}` and `{language}` placeholders (unknown key or placeholder: exit 3), and an axis without one, like the single-prompt path, asks `skill_manifest::GENERAL_CONTEXT7_QUESTION`. `{symbols}` is what the file imports from its hints; a Home Assistant file, which imports nothing, names the constructs found in its text (trigger platforms, templates, `states(`/`state_attr(`/`as_timestamp(`, conditions, blueprints, `input_*` helpers; at most six), else the topic "automations, templates, triggers and conditions" (`question_symbols`). Each request sends `query`, `type=json`, the repeated `library` hints, `version` only with exactly one hint (a dependency's from its manifest; a detected framework's from the repository's `.quorum/review.toml` `[project] framework_versions` or, for Home Assistant, the nearest `.HA_VERSION` in its repository, #845), and `language`; a file with no hint asks nothing. Searches run in parallel under the `--parallel` semaphore. The answer is untrusted: read up to 1 MiB, sorted by `rank`, cut client-side to the budget at section boundaries (a section that does not fit is skipped, later ones may still fit) with the cut named, and rendered in a `text` fence that the prompt builders defang. A 404 `no_documentation_found` is no docs, not a failure; any other failure is one stderr note and that question's docs are left out, except that a detected framework with no docs and a failed search with a key configured fails the file as before #843; no key is never fatal. Each axis gets its own docs in its user message (after `<skill_instructions>`), so the system message stays the prompt-cache prefix all axes of a file share; the single-prompt path keeps `<framework_docs>` in its prompt. The fetcher takes its base URL in its constructor (`context7_base_url_from_env`: `QUORUM_CONTEXT7_BASE_URL`, else `CONTEXT7_BASE_URL`) and needs `CONTEXT7_API_KEY` or `~/.context7_key`: with neither it sends nothing, and a file that wanted docs gets one stderr note per run ("Context7: no API key; reviewing without library docs", `tests/context7_no_api_key.rs`). Counters in `TelemetryEntry` keep their v1 names (`context7_resolved` = searches that added docs, `context7_resolve_failed` = searches with no docs, `context7_query_failed` = failed searches). There is no resolve call and no cache: v1's `resolve_library`/`query_docs`, their 24h TTL cache and the keyword queries are gone.

**pyproject.toml precedence:** `[project].dependencies` (PEP 621) wins over `[tool.poetry.dependencies]`. Either section *present but with the wrong TOML type* (e.g. a string instead of an array/table) is treated as "explicitly empty" — we do **not** fall back to `requirements.txt`, since the user clearly intended to declare deps in pyproject. A warning is logged via `tracing::warn` so the malformed manifest is visible. Falling through would silently surface stale or unrelated deps.

**Precision targeting (v0.21.0+, #287):** two layers decide which import-matched deps become hints. Layer 1: usage gate (dep must appear in the file's imports). Layer 2: skip-list for ~70 mainstream libs (React, lodash, etc.) whose docs add bulk without novelty. Deps that pass both get 1000 tokens times a usage multiplier (0.3 for one import); a framework gets 5000; a search's budget is the sum over its hints. #843 dropped the quality scaling (benchmark score, snippet count): those came from the v1 resolve call, and `/v3/search` answers carry no such field; its per-section rerank against the question does that job. Telemetry: `context7_skipped_popular`.

A third layer -- popularity-tier budgets driven by live crates.io/npm/PyPI download counts -- was removed in #522. It was gated behind an opt-in flag that nothing set, so `context7_budget_reduced` was 0 across 1,697 recorded reviews and every dep fell to the `Unknown` tier. The documentation described behaviour the tool never exercised.

**Bootstrap failure (CR8):** when `Context7HttpFetcher::from_env()` fails at `run_review` start, `PipelineConfig.context7_disabled` is set to `true` and per-file enrichment is skipped cleanly via the `context7_skip_reason` predicate in `src/pipeline.rs`. Without this, each file would re-fail `Context7HttpFetcher::from_env()?` and abort the whole review.

## Context Injection (v0.16.0+)

`quorum context <init|add|list|index|refresh|query|prune|doctor>` manages a local hybrid search index (FTS5 + sqlite-vec) at `~/.quorum/sources/<name>/`. When a source has been indexed and `~/.quorum/sources.toml` has `context.auto_inject = true`, every `quorum review` builds a `ContextInjector` via `context::bootstrap::build_production_injector`, retrieves top-k chunks, plans under the token budget (40% floor, symbols-first), and renders a fenced Markdown block spliced into the LLM prompt. Per-review telemetry captures retrieved/injected counts, rendered-prompt sha256, and calibrator suppressions in `ContextTelemetry`.

Feedback verdict `context_misleading` (with `blamed_chunks`) raises per-chunk injection thresholds via `Calibrator::injection_threshold_for`; after `inject_suppress_after` confirmations the chunk is permanently sealed (`f32::INFINITY`).

## Review Telemetry (v0.13.0+)

Per-review records at `~/.quorum/reviews.jsonl` (ULID-keyed, enables exact joins to feedback). Fields: `run_id, timestamp, repo, invoked_from, model, files_reviewed, findings_by_severity, tokens_in/out/cache_read, duration_ms, flags`. Cost is computed at display time, not stored (model pricing drifts).

**Write-only guard (#491):** every `TelemetryEntry` field must appear in either `stats::TELEMETRY_CONSUMED_FIELDS` or `stats::TELEMETRY_WRITE_ONLY_ALLOWLIST` (with a reason), enforced by `every_telemetry_field_is_consumed_or_allowlisted`. Adding a counter fails the test until someone decides who reads it. The Context7, judge, `fp_kind_utilization_rate` and `duration_ms` counters are surfaced by `quorum stats`, each block emitted only when non-zero so clean runs stay quiet.

The `context7_resolved`, `context7_resolve_failed`, and `context7_query_failed` counters (since #843: searches with docs, without docs, failed) live on `TelemetryEntry` in `~/.quorum/telemetry.jsonl` (written from `src/main.rs`), not on `ReviewRecord`. They use `serde(default)` for backward-compat with pre-bump rows.

`invoked_from` auto-detected from env vars (`CLAUDE_CODE`, `CODEX_CI`, `GEMINI_CLI`, `AGENT`, else tty/pipe) or overridden with `--caller <name>`.

Dimensional views aggregate this log: `stats --by-repo`, `--by-caller`, `--by-file`, `--rolling N`. Two more views read the skills-framework audit logs instead: `stats --skills` rolls up `skill_invocations.jsonl` per axis (runs, findings emitted, zero-finding streak, parse-error classes) and `stats --integrator` rolls up `integrator_decisions.jsonl` (merge/suppress shares, severity clamp transitions). Both report the reader's own parse-error count, and treat a missing log as a fresh install rather than an error. `--by-file` ranks files by finding frequency from feedback (hotspot detection); `--top N` limits output rows. Sample-size gate at `MIN_SAMPLE=5`. Human output uses inline semigraphics (`█·` bars, `▁▂▃▄▅▆▇█` sparklines, ↑↓→ arrows) with ASCII fallback; compact mode is glyph-free single-line.

## Agent skills

### Issue tracker

GitHub Issues on jsnyder/quorum via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five roles (needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: root `GLOSSARY.md` + `docs/adr/` (created lazily). See `docs/agents/domain.md`.

### Default process for tickets

Work moves through Matt Pocock's engineering skills (`mattpocock-skills:*`). Use them, not ad-hoc flows:

1. **Triage** (`triage`): every new issue gets one category and one state label. A `ready-for-agent` issue carries an agent brief, which is the contract; a `ready-for-human` issue says which decision is blocking. Close or fold only with the maintainer's OK.
2. **Shape** big or fuzzy work before building: `grill-with-docs` / `domain-modeling` for terms and decisions, `to-spec` and `to-tickets` to split it into tracer-bullet issues, and `wayfinder` for work larger than one session.
3. **Build** (`implement`): one branch per ticket (or per agreed cluster), `tdd` red-green at the seams the brief names. Run single test files often and the full suite once at the end.
4. **Review** (`code-review`): the two-axis review (standards, spec) against `main` before the PR. Fix or answer every finding.
5. **PR** (`pr`): body is Summary / Evidence (before/after, including the mutation red output the quality gates require) / Merge Danger.
6. **Hard bugs**: `diagnosing-bugs` first, to get a loop that goes red on the bug before fixing it.

The quality gates above still apply on top of this, as does the Feedback rule: a quorum review of the branch, with verdicts recorded after triage.
