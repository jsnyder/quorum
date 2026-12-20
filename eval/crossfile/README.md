# Cross-file defect corpus

Part of #922 (context: #921). A sibling of `eval/real`, built to measure what `eval/real` cannot: whether reading code outside the diff helps a reviewer.

`eval/real` is mined from review-bot comments made while reading a diff, so its defects are mostly visible in the changed file. On 2026-12-20 `--deep` found 32-34 of its 39 defects with ten tool calls and 32-33 with one.

## Criterion: "needs code outside the diff"

A defect is kept only when all of these hold, checked by reading the code at the reviewed commit:

1. **Real.** A later commit fixed it and says so, or a maintainer confirmed it.
2. **Anchored in the diff.** The defect has a location on a changed file of the reviewed diff (the runner scores by position on reviewed files). When the code that actually breaks is in an unchanged file, the defect is anchored at the changed line that causes it and the broken code goes under `needs`.
3. **Not visible from the input.** A reviewer who has the full changed file and the PR diff cannot reasonably tell that it is wrong. "Reasonably" means: the changed file does not contain the contract, caller, sibling or definition that makes it wrong, and the defect is not a generic smell (missing null check on an obviously nullable value, unhandled rejection, off-by-one in a local loop).
4. **Visible with one named piece of other code.** There is a specific file and symbol, present at the reviewed commit and with no hunk in the reviewed diff, that reveals the defect when read. It is recorded in `needs` as `{path, symbol, why}`.

Shapes: `callee-contract` (the change breaks a contract of code defined elsewhere), `caller-not-updated` (a signature, return shape, enum or key changed and a user elsewhere was not updated), `sibling-invariant` (the new path skips what sibling implementations elsewhere do), `shadowed-definition` (another definition wins over the edited one), `other`.

## Set

25 cases, 25 defects, one per case. Reviewed commits are from 2026 (fix-commit cases: default-branch commits since 2026-01-01; review-comment cases: PRs merged in November 2026).

| repo | defects |
|---|---:|
| mastra-ai/mastra | 10 |
| twentyhq/twenty | 7 |
| zed-industries/zed | 3 |
| denoland/deno | 1 |
| go-gitea/gitea | 1 |
| grafana/grafana | 1 |
| openai/codex | 1 |
| biomejs/biome | 1 |

| shape | defects |
|---|---:|
| callee-contract | 16 |
| caller-not-updated | 6 |
| sibling-invariant | 2 |
| other | 1 |

| language | defects |
|---|---:|
| typescript | 17 |
| rust | 6 |
| go | 2 |

| source | defects |
|---|---:|
| fix-commit | 22 |
| review-comment | 3 |

18 are labelled `high` confidence and 7 `medium` (the defect is real in all 25; `medium` means the changed file carries a hint, or the effect is small). Nine have `anchored_at_cause: true`: the code that breaks is in an unchanged file, and the defect is anchored at the changed line that causes it.

| case | shape | conf. | anchor | needs (first) | why the changed file and diff do not show it |
|---|---|---|---|---|---|
| `deno-32582-c123358` | other | medium | `functions.rs:818` | `symbol_exports.json` (symbols) | functions.rs is a flat list of some 150 extern declarations; which of them the host runtime exports is recorded only in ext/napi. |
| `gitea-37869-dd59c68` | callee-contract | high | `runners.go:401` | `runner.go` (FindRunnerOptions.ToConds) | Whether an empty `IDs` slice means 'match nothing' or 'no filter' is decided in models/actions/runner.go, which the diff does not touch. |
| `grafana-125752-0015a81` | caller-not-updated | high | `ds_proxy.go:90` | `util.go` (AlertingProxy.withReq) | The diff shows the new GetRequester requirement and updates the callers it touches; that another caller in ngalert/api/util.go hands in a request with a blank context is only visible in that unchanged file. |
| `mastra-26559-85cfc88` | callee-contract | high | `llm-execution.ts:1784` | `process-chunk-core.ts` (processAndEmitChunk) | llm-execution.ts only shows a call that returns "the processed chunk"; that the callee emits additional parts it does not return is stated only in process-chunk-core.ts and runner.ts. |
| `mastra-28998-642c62f` | sibling-invariant | high | `agent.ts:10227` | `create-inngest-agent.ts` (createInngestAgent) | The diff adds the hook and the DurableAgent override; that a third agent wrapper in another package keeps a separate stream registry and binds forwarded calls to the inner agent is only in create-inngest-agent.ts. |
| `mastra-22959-2a386a8` | caller-not-updated | high | `rules.ts:343` | `routes.ts` (polledPullRequestEvent) | rules.ts treats the payload as a GitHub webhook, where pull_request.user always exists; that a second producer in routes.ts fabricates the payload without user is only visible there. |
| `mastra-24371-6ef8186` | callee-contract | high | `message-list.ts:673` | `tool-call-filter.ts` (ToolCallFilter) | In message-list.ts the marker looks like an internal duplicate that is safe to drop before the provider call; that an input processor downstream depends on it is only in tool-call-filter.ts. |
| `mastra-18227-d5fc423` | caller-not-updated | high | `thread.tsx:182` | `agent-playground-test-chat.tsx` (AgentPlaygroundTestChat) | The diff shows the no-op context default but not who mounts the composer; that one mount site lacks the provider is only visible in agent-playground-test-chat.tsx. |
| `mastra-18183-7f51548` | callee-contract | high | `thread-stream-runtime.ts:573` | `output.ts` (MastraModelOutput.fullStream) | thread-stream-runtime.ts only has the type name MastraModelOutput; whether fullStream is an own data property or a class getter is in output.ts. |
| `mastra-18008-c853d53` | callee-contract | high | `harness.ts:1924` | `agent.ts` (Agent stream option handling) | The harness comment says the option is used "so the agent's own instructions are never mutated"; that the option overrides instead of appending is only visible in agent.ts. |
| `mastra-13147-0a25952` | caller-not-updated | high | `builder.ts:512` | `llm-mapping-step.ts` (allErrorsAreToolNotFound / bail) | builder.ts shows a one-word change from return to throw; how the loop treats thrown tool errors is decided in llm-mapping-step.ts. |
| `codex-22914-ae10708` | callee-contract | medium | `app_server_events.rs:110` | `merge.rs` (merge_connectors) | The new notification arm just forwards data with is_final=false; that the non-final path overwrites is_accessible is only visible in merge_connectors in another crate. |
| `twenty-23256-4f9fd6f` | caller-not-updated | high | `define-settings-front-component.ts:5` | `unwrap-define-front-component-to-direct-export.ts` (DEFINE_FRONT_COMPONENT_EXPORT_OPENING_PATTERN / unwrapDefine) | The diff adds the define function and manifest handling; the name-keyed build transform that must also know the new name is not in the diff. |
| `twenty-23207-cbcfba0` | caller-not-updated | high | `workflow-version-validation.workspace-service.ts:93` | `SidePanelWorkflowStepInfo.tsx` (SidePanelWorkflowStepInfo) | The diff migrates the one hook it knows about; the second front-end caller that still sends `trigger` is in a file the diff does not touch. |
| `twenty-23206-2c79093` | callee-contract | medium | `2-24-instance-command-fast-1784820332810-add-agent-foreign-key-to-role-target.ts:6` | `twenty-current-version.constant.ts` (TWENTY_CURRENT_VERSION) | Nothing in the diff says which version is current; an existing 2-24 command sits next to the new one in instance-commands.constant.ts, which makes 2.24.0 look right. |
| `twenty-21075-1b3d933` | callee-contract | high | `FormSelectFieldInput.tsx:105` | `Select.tsx` (Select) | FormSelectFieldInput only shows the option list getting shorter; that Select renders nothing at all without a resolvable option is in Select.tsx, and the zero-option caller is elsewhere. |
| `twenty-22015-c6aca3f` | callee-contract | medium | `calendar-fetch-events.service.ts:90` | `calendar-channel-sync-status.service.ts` (CalendarChannelSyncStatusService.markAsCalendarEventListFetc) | The two method names differ only by "Completed"; what each writes to the channel row is defined in an unchanged service, and the changed file gives no sign that the plain variant leaves syncStatus ONGOING. |
| `twenty-18912-5f0d655` | callee-contract | high | `useDefaultHomePagePath.ts:22` | `filterReadableActiveObjectMetadataItems.ts` (filterReadableActiveObjectMetadataItems) | The diff swaps one helper call for another that reads as equivalent; the differing treatment of a missing map entry is in two unchanged util files. |
| `twenty-18005-e4aad77` | callee-contract | high | `group-by-with-records.service.ts:193` | `graphql-query.parser.ts` (GraphqlQueryParser.applyOrderToBuilder / getOrderByRawSQL) | The removed call looks like a duplicate ORDER BY; that it also joined relation tables, and that getOrderByRawSQL does not, is only in the unchanged parser. |
| `zed-59836-ec7c11c` | callee-contract | high | `zed.rs:380` | `events.rs` (WM_NCHITTEST handling) | The diff and its doc comment talk only about macOS; that another platform backend uses the same flag to gate native dragging is in the unchanged gpui_windows crate. |
| `zed-53236-df92d59` | callee-contract | high | `markdown_preview_view.rs:932` | `item.rs` (Item::reload) | The changed file implements can_save, save and save_as consistently; the requirement to also implement reload exists only as the trait default in the unchanged workspace crate. |
| `zed-44317-9a50bd4` | callee-contract | high | `surround.rs:137` | `object.rs` (surrounding_markers) | The name and call shape suggest the result surrounds the cursor; the forward-search fallback is in the unchanged object.rs. |
| `biome-12860-c5b5f57` | callee-contract | medium | `scss_list_layout.rs:360` | `property_ext.rs` (AnyCssDeclarationName::identifier_text) | The changed file only calls `identifier_text().is_none_or(..)`; which name variants yield None is decided in biome_css_syntax, which the diff does not touch. |
| `mastra-30271-67668ba` | callee-contract | medium | `issue-reconciler.ts:107` | `intake-discovery.ts` (withIntakeDiscovery / INTAKE_DISCOVERY_MAX_PAGES) | The changed file passes a pager to a helper; the five-page cap and the restart from page one are in intake-discovery.ts (the file's own comment only mentions a 'page budget'). |
| `mastra-30245-99504b9` | sibling-invariant | medium | `memory.ts:1506` | `index.ts` (fgaProvider.check) | This is the only `fgaProvider.check` call in the changed file, so nothing in it or in the diff shows that other checks pass a context. |

## Method

Three sources were planned (this list was written before mining); two were used.

1. **Fix commits that name the change that broke something** (`mine_fixes.py`). On the default branch of a squash-merging repository, find commits whose message ties a defect to an earlier PR ("regression from #N", "introduced in #N", "broken by #N", ...). The earlier PR's squash commit is the reviewed input (`base` = its parent, `commit` = itself); the fix locates the defect. No review comment was needed to find these, so they are not biased toward what a diff reader notices. It runs on local blobless clones and makes no GitHub API call. `--head SHA` and `--since` pin the window. 22 repositories were mined; 13 gave 241 candidates (`candidates.jsonl`), 9 gave none. "follow-up to #N", "since #N" and "after #N" were tried as blame words and dropped: 1,256 more pairs, nearly all planned continuations.
2. **The 95 candidates in `eval/real/all.jsonl`**, re-read against the criterion. For each of the 39 that `eval/real` kept, the files its comment names were checked against the PR diff; where a named file was outside the diff, or the comment described a contract elsewhere, the code was read at the reviewed commit. 3 qualify. Most of the 23 that `eval/real` labels "needs other files" name code that is in the same diff, or in the changed file. The 56 candidates `eval/real` dropped were not re-opened.
3. **Human review comments** naming code outside the diff: not used, since the first two sources reached the target.

Judging was two passes. First pass: every fix-commit candidate was read (fix message, fix diff, and for promising ones the code at the reviewed commit); 33 of 241 were kept. Second pass: for each of the 33, the anchored lines and the `needs` code were read again at the reviewed commit, and 11 were dropped as borderline or not traced far enough (`screened.tsv` gives one reason per candidate; second-pass drops start with "second pass:"). No paid model call was made to judge candidates.

Main drop reasons, first pass: not a defect (planned follow-up, refactor, docs, tests, perf); the contract or definition is in the changed file; the fix does not localise a defect in the earlier commit; the breakage is in a library, the OS, or out-of-tree code; merge skew (the broken caller did not exist at the reviewed commit).

## Files

| file | what |
|---|---|
| `mine_fixes.py` | fix-commit candidates for one repository; local git only |
| `mine_all.sh` | rebuilds `candidates.jsonl` as mined on 2026-12-20 (pinned heads), then `cases.json` |
| `candidates.jsonl` | the 241 mined pairs; the line index is what `screened.tsv` keys on |
| `screened.tsv` | keep/drop and a reason for each of the 241 |
| `kept.jsonl` | the 25 judged defects, one per line (`cand` is `fix:<index>` or `real:<index in eval/real/all.jsonl>`) |
| `make_cases.py` | groups `kept.jsonl` into `cases.json` |
| `cases.json` | what the runner reads |
| `verify.py` | checks every record against the repositories: defect file in the diff, lines exist, `needs` paths exist at the reviewed commit and are not in the diff. Local git only |

`eval/tests/test_crossfile_cases.py` keeps `cases.json`, `kept.jsonl` and `screened.tsv` consistent (offline).

## Running it

The runner is `eval/real/run_cases.py`, unchanged: it takes the cases path as its first argument and ignores the extra fields. **It spends money** (one live review per case); first results are below.

```bash
python3 eval/crossfile/verify.py                       # free: local git only
python3 eval/real/run_cases.py eval/crossfile/cases.json --model M > out.json
python3 eval/real/run_cases.py eval/crossfile/cases.json --model M --quorum-arg --deep > out-deep.json
```

The comparison this set is for: the same model with and without access to code outside the diff. Position hits (`run_cases.py`) are not recall; judge each hit against `bug`, and for a miss check whether the review read the `needs` file.

## Results

`results/2026-12-20-judged.tsv`: main at 925bdb3, `--deep`, gpt-6.1-terra, reasoning effort none, one run per arm. "One call" is the tool-call limit set to 1 (that call was the forced `list_files`, so in effect no tools); "ten calls" is the default. A case counts when a finding describes the same bug as `bug`, judged by one reader (Claude) from the finding titles; partly-right findings are not counted. Discussion: #923.

| | one call | ten calls |
|---|---:|---:|
| same bug | 7 / 25 | 11 / 25 |
| position-matched (`run_cases.py`) | 20 / 25 | 21 / 25 |
| findings | 98 | 102 |
| input tokens per file | 53,793 | 90,771 |

Position matching does not work on this set (the anchor is a changed line, and most findings about the change land within three lines of it): report judged counts.

**The seven found with one call stay in the set.** One run is not enough to relabel them, and some may have been inferred from naming rather than seen. Report both all 25 and the 18 not found with one call, so a change that only finds the easy seven is visible as such.

## Caveats

- **One reviewer's judgment.** "Cannot reasonably be found from the changed file and the diff" is a judgment made by reading, not a measurement. The first measurement is the no-context run: a defect that a no-tools review describes correctly was mislabelled, and should be dropped or marked.
- **Skewed.** mastra is 10 of 25 and twenty 7; TypeScript is 17 of 25; there is no Python case and no `shadowed-definition` case (the one candidate was anchored in a Go template). `callee-contract` is 16 of 25.
- **Position scoring undercounts here.** For the nine `anchored_at_cause` cases a correct review may report the defect on the unchanged file, which the runner does not review and cannot match. `twenty-18005-e4aad77` is a deletion-only hunk, so its anchor is not near an added line.
- **The input is the merged PR.** Fix-commit cases review the squash commit, so these are defects that survived the project's own review; intro diffs have 1 to 40 files and the runner reviews at most 12 code files (defect files first).
- **Miner bias.** Only fixes whose message names the PR at fault are found, and only in repositories whose squash messages carry the PR description.
- **Severity varies.** `deno-32582-c123358` is debug-build noise on Windows that broke a test; `gitea-37869-dd59c68` deletes every runner.
- **`needs` is the code that reveals the defect, not always all of it.** Some cases take a second hop (for example who calls the changed function).
- **Public code.** The fixes are public, so a model may have seen them.
