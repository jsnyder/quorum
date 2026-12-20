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

## Method (written before mining)

Three sources, in order of expected value:

1. **Fix commits that name the change that broke something** (`mine_fixes.py`). On the default branch of a squash-merging repository, find commits whose message ties a regression to an earlier PR ("regression from #N", "introduced in #N", "broken by #N", ...). The earlier PR's squash commit is the reviewed input (`base` = its parent, `commit` = itself); the fix locates the defect. No review comment was needed to find these, so they are not biased toward what a diff reader notices. This runs on local blobless clones and makes no GitHub API calls. The window is pinned by `--head SHA` and `--since`.
2. **The 95 candidates already in `eval/real/all.jsonl`**, re-read against the criterion above. `eval/real` kept 39 and labelled 23 as needing other files; that label was a guess from the comment text, not checked against the code.
3. **Human review comments** that name code outside the diff and that a later commit acted on (`eval/real/mine.py` with a human login), if the first two sources fall short.

Every candidate is then judged by hand: read the fix, read the reviewed diff, locate the out-of-diff code at the reviewed commit, confirm it has no hunk in the diff. Anything doubtful is dropped.

No paid model call is made while building the set.
