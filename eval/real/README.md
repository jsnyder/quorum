# Real-bug recall eval

Real defects from merged open-source PRs: a review bot commented on some lines, and a later commit in the same PR changed those lines. The diff the bot saw (merge-base..commented commit) is the input; the commented lines are the ground truth. None of it overlaps `~/.quorum/feedback.jsonl`, unlike `eval/axes`, which planted its own defects and is saturated (every model scores 42-49 of 49).

## Set

29 cases, 39 defects, PRs merged July-November 2026:

| repo | bot | defects |
|---|---|---:|
| mastra-ai/mastra (TS) | coderabbitai | 25 |
| biomejs/biome (Rust) | coderabbitai | 12 |
| BerriAI/litellm (Python) | greptile-apps | 1 |
| twentyhq/twenty (TS) | sentry | 1 |

Difficulty 17 hard / 17 medium / 5 easy; 23 need context from other files.

## Files

| file | what |
|---|---|
| `mine.py` | candidates for one repo/bot; `--until` pins the comment window so a re-run is identical |
| `mine_all.sh` | rebuilds `all.jsonl` (95 candidates) as mined on 2026-11-14, then `triaged.jsonl` and `cases.json` |
| `triage.py` | keep/drop judgment per candidate, by line index in `all.jsonl` |
| `make_cases.py` | groups kept defects into cases |
| `run_cases.py` | reviews each case with one model, position-matches findings (spends money) |
| `run_models.sh` | five-model run into `out/` (spends money) |

`all.jsonl`, `triaged.jsonl` and `cases.json` are committed so a run needs no GitHub mining. Clones and worktrees go to `~/.cache/quorum-eval-real`.

## Scoring

`run_cases.py` counts a finding as a hit when it is on the defect's file within 3 lines. That is a position match: shifting every defect 40 lines still matched 2-6 per model, and rule findings (a stray `console.log`) land on defect lines by accident. Quote only judged hits, where the finding describes the same bug.

A case whose review exits 3, or prints `skill axes failed`, is **errored**, not scored: its JSON is a partial, often AST-only review. Its full stderr is kept in the results JSON (`stderr`), errored cases are listed at the end of the summary, and `run_cases.py` exits 3. Three fable runs on 2026-12-09 had most of their model calls fail on a spent budget and were scored as completed reviews before this (#761). Compare models only on runs with no errored cases.

## Results, 2026-11-14 (one run per model, judged by hand)

| model | judged hits / 39 | position hits | model findings |
|---|---:|---:|---:|
| gpt-6.1-terra | 13 | 22 | 244 |
| gpt-6.1-sol | 8 | 18 | 83 |
| gpt-5.6 | 7 | 16 | 181 |
| claude-fable-5-2 | 7 | 16 | 183 |
| claude-opus-5-5 | 3 | 11 | 60 |

Caveats: mastra is 25 of 39 defects. The Claude runs lost 8-12% of axis calls (opus to concurrency, fable to the 300 s total timeout; `run_models.sh` now runs them at `--jobs 1` with `QUORUM_HTTP_TIMEOUT=900`). Claude models get the `anthropic` prompt family, so prompt and model are confounded. The ±3-line window misses correct findings anchored elsewhere.

## Lanes corpus: `cases_lanes.json` (non-correctness defects)

`cases.json` is almost all correctness bugs, so it cannot show whether the security, performance or testing axes find anything. `cases_lanes.json` is a second, smaller set in the same format, restricted to those three lanes.

19 cases, 20 defects, PRs merged November-December 2026 (comments after the `cases.json` window, so the two sets share no defect):

| lane | defects | Rust | TS/JS | Python |
|---|---:|---:|---:|---:|
| security | 7 | 1 | 4 | 2 |
| performance | 7 | 1 | 4 | 2 |
| testing | 6 | 0 | 4 | 2 |

By repo: mastra 9, litellm 6, twenty 3, biome 2. Reviewers: coderabbitai 11, greptile-apps 4, cursor 2, twenty-ci-bot-public 2, one human. Difficulty 4 hard / 15 medium / 1 easy; 14 need context from other files.

Selection, by hand (there is no `mine.py`/`triage.py` pass behind this file): a top-level review comment on a merged PR, on lines the PR added, at the commit the comment was made on; a later commit in the same PR changed those lines; and the comment, the code at that commit and the fixing diff were each read to confirm the fix addresses the comment. Dropped: comments whose fix was unrelated or absent, defects that are plain correctness bugs (a security lint with a false negative is a correctness bug of the lint), and a PR whose fix arrived by force-push.

Extra keys, which `run_cases.py` ignores (it reads only `id`, `repo`, `pr`, `commit`, `base` and each defect's `path`, `start_line`, `line`, `url`):

| key | on | what |
|---|---|---|
| `lane` | case and defect | `security`, `performance` or `testing`; `category` repeats it |
| `fix_commit` | defect | the commit in the same PR that fixed it |
| `fix` | defect | what that commit did, as the reason the defect is counted real |
| `reviewer` | defect | who left the comment |
| `comment_start_line` | defect | only where `start_line` was widened: GitHub anchors a comment on the last line of a block, and two defects start more than 3 lines above it |

Run it like the main set (spends money, one live review per case):

```bash
python3 eval/real/run_cases.py eval/real/cases_lanes.json --model gpt-6.1-terra --quorum target/release/quorum > lanes.json
```

The default axes are correctness, security and testing-antipatterns; add `--quorum-arg --axes --quorum-arg default,performance` to give the performance lane its axis. Score per lane by joining `hits[].url` to the defect's `lane`; the summary line is over all 20. The position-match caveat above applies unchanged, and 6-7 defects per lane is enough to see "finds some" against "finds none", not to rank models.
