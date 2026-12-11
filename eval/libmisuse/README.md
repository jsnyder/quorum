# Library-misuse eval

Eleven real defects where the bug is misuse of a third-party library or framework API: a wrong default, a misread API contract, a lifecycle rule, a deprecated parameter, or framework semantics. It exists to test whether Context7 documentation helps the reviewer (#843). The `eval/real` set measures general recall. In this set the answer to each defect is the kind of thing a library's docs state.

## Set

| id | library | misuse |
|---|---|---|
| quorum-fe3960d-max-tokens | OpenAI Chat Completions API | deprecated `max_tokens` (reasoning models need `max_completion_tokens`) |
| quorum-f298921-redirect-policy | reqwest | default `redirect::Policy::limited(10)` follows redirects past a one-time URL check |
| quorum-3a7884f-redirect-previous | reqwest | `Attempt::previous()` includes the original URL; `>= 3` allows only 2 hops |
| quorum-f06fbeb-is-request-retry | reqwest | `Error::is_request()` is a catch-all, not a transient-network signal |
| quorum-0a391f6-handle-block-on | tokio | `Handle::block_on` panics inside an async context |
| ha-69396c8-flapping-last-changed | Home Assistant | `last_changed` is ~now right after a `to: 'on'` trigger |
| ha-b13f753-trigger-from-state-duration | Home Assistant | `trigger.from_state.last_changed` measures the old state |
| ha-a0d2e9e-jinja-set-scope | Jinja2 | `{% set %}` inside a block does not reach the outer scope (needs `namespace()`) |
| ha-b438e83-jinja-null | Jinja2 / HA `as_timestamp` | `== null` is not a null check; `as_timestamp` returns None without a default |
| ha-7d3e87c-float-zero-fallback | Home Assistant templates | `states() \| float(0)` turns `unavailable` into a real 0 |
| ha-4a23338-state-trigger-from-only | Home Assistant | a state trigger with only `from:` also matches `-> unavailable` |

Each case has a `library` field (a hint for Context7) and a `misuse` field (why the defect counts as library misuse), plus `fixed_by`, the commit that fixed it.

## How the cases were chosen

1. `~/.quorum/feedback.jsonl`: `tp` verdicts whose title or reason names a library API and says it was fixed. Only defects that could be tied to a fixing commit in a GitHub repository were kept.
2. `jsnyder/home_assistant` commit history (template `none`/`unavailable` fallbacks, trigger variables, Jinja scoping), searched through the GitHub API.
3. This repository's history: #570 (redirect policy), #739 (`max_tokens`), #146 (`is_request`), #71 (`block_on`), and the redirect off-by-one from #744.

For each defect, `git blame` on the fixing commit's parent found the commit that introduced the buggy lines. That commit is the case's `commit`, and its parent is `base`. The defect lines are therefore inside the reviewed diff, and the case does not depend on a merged PR. `pr` is the introducing PR where one exists, or 0 for a direct commit (the runner only uses it in a directory name).

Excluded: anything already in `eval/real` (no repository overlaps); findings that are general logic or validation and not about an API's contract (clap range checks, URL encoding by hand); and findings whose fixing commit could not be found (the CO2 `trigger.from_state` fan-state bug, deprecated singular `trigger:`).

## Running

`run_cases.py` from `eval/real` reads this file unchanged:

```bash
cd eval/libmisuse
# off arm
../real/run_cases.py cases.json --model M --quorum-arg --axes --quorum-arg correctness,security --quorum-arg --skip-context7 > off.json
# on arm
../real/run_cases.py cases.json --model M --quorum-arg --axes --quorum-arg correctness,security > on.json
```

Both arms spend money: every case is a live `--no-cache` review.

Caveats:

- On `main`, `run_cases.py` always passes `--skip-context7`. The on arm needs the #843 spike's runner, which makes that flag conditional. Without that change, both arms run without Context7.
- `jsnyder/home_assistant` is private. The runner clones it over HTTPS, so git needs GitHub credentials (`gh auth setup-git`).
- Six of the eleven defect files are Home Assistant YAML. The runner reviews defect files whatever their extension. Context7 enrichment for them comes from Home Assistant layout detection, not from a dependency manifest.
- Scoring is the same ±3-line position match as `eval/real`. Judge the hits by hand before quoting them.
