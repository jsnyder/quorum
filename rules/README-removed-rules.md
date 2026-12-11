# Removed rules

Rules deleted from the bundled set, with the evidence, so they are not
reintroduced by intuition.

## missing-await (removed 2026-08-23)

```yaml
rule:
  kind: call
  inside:
    kind: expression_statement
    inside: { kind: function_definition, regex: "^\\s*async\\s+def\\b", stopBy: end }
  not:
    inside: { kind: await, stopBy: neighbor }
```

**Why it was wrong.** It matched *every* bare call inside an `async def` that
was not awaited -- `print(x)`, `logger.info(...)`, `buf.append(...)`, all of it.
Deciding whether a callee is a coroutine function requires resolving the
callee's definition, which is semantic analysis. ast-grep has no type
information, so this is not fixable as a syntactic pattern.

**Measured impact.** ~40 findings on a single 208-line Python diff of an
async-heavy service, nearly all `[pre]`. Together with `assert-in-prod-code`
firing on test files, the two accounted for roughly 70% of raw findings on that
review (107 raw -> ~30 substantive).

**Why not keep it as speculative.** It was already marked
`precision: speculative, judge: required`, and enforcing that contract (see the
same-dated change to `judge.rs`) does stop it reaching users unjudged. But its
pre-judge precision is roughly 2%, so every async file would ship dozens of
candidates to the judge purely to be rejected. That is not a speculative rule,
it is a judge-work generator.

**The narrow version, if this ever comes back.** A fixed allowlist of stdlib
coroutines that must always be awaited -- `asyncio.sleep`, `asyncio.gather`,
`asyncio.wait`, `asyncio.wait_for` -- is genuinely high precision: a bare
`asyncio.sleep(1)` is always a bug. It was not built because the yield is close
to zero on real code (it is a beginner error), and a rule must clear two bars,
not one: high precision AND actionable often enough to be worth maintaining.

Revisit only with a concrete pattern observed in real code, not from intuition.

---

## The six `judge: required` rules (removed 2026-09-06, #520 part 2)

`logging-debug-leak` (python), `discarded-result` and `string-byte-slice-broad`
(rust), `nullish-coalescing-broad` and `string-format-sql` (typescript),
`jinja-loop-variable-scoping` (yaml).

These were the entire population of `precision: speculative, judge: required`.
Part 1 of #520 made that contract real -- speculative findings are now withheld
when no judge ran. Part 2 asked whether a good judge could make them useful.
It cannot, and the measurement is in `docs/judge-eval-520.md`.

**Every one of them is a strictly worse duplicate of a rule that already
ships.** The narrow sibling encodes the discriminator in the pattern itself,
deterministically and for free; the broad version omits it and delegates the
same decision to an LLM on every review.

| removed | ships instead | the discriminator the broad rule dropped |
|---|---|---|
| `string-byte-slice-broad` | `string-byte-slice` | requires literal numeric bounds, so `&vec[i]` stops matching |
| `discarded-result` | `ignored-io-result`, `discarded-fallible-result` | match named fallible operations, so `let _ = map.insert()` / `file.unlock()` stop matching |
| `nullish-coalescing-broad` | `nullish-coalescing-preferred` | requires a literal default on the right, so plain boolean `a \|\| b` stops matching |
| `string-format-sql` | `sql-template-injection` | requires a `.query/.execute/.raw` call **and** a `${...}` substitution |
| `jinja-loop-variable-scoping` | `ha-jinja-loop-scoped-reassignment` | adds `not: namespace(`, which is the whole bug |
| `logging-debug-leak` | -- | nothing, and nothing is needed |

**Measured.** Over 187 labelled findings (162 from real code across four
repositories, 25 synthetic), with the improved judge prompt from the same
change: **1 of 162 real-code findings survived the judge, and it was a false
positive.** All 11 constructed true positives survived, so this is the judge
working, not the judge blanket-rejecting. Feedback corpus agrees: 131 recorded
human verdicts across these rules, 3 correct, and all 3 sites have since been
edited away.

`logging-debug-leak` is a separate case: its pattern is `logging.debug($$$ARGS)`,
the bare module-level call. It produced **0 findings across 1,602 real Python
files**; the only `logging.debug(` calls found anywhere were in quorum's own
`eval/corpus/` fixture. Real code uses a named logger. It has never emitted a
finding, so there was never anything to judge.

**Cost of keeping them.** On a full `src/*.rs` review, 32 of 64 files would
trigger a judge call, sending 567k tokens of source to an external model and
adding ~38s, to adjudicate 216 findings of which none are true positives.

**What the deletion costs, stated so it is not rediscovered as a surprise.**
The narrow siblings are not supersets. Of 11 constructed true-positive shapes,
6 are still caught and **5 lose their only detector**: `&s[..mid]` and
`&s[mid..]` where the index is a computed expression rather than a literal;
`let _ = fs::write(..)` and other `fs::`-path calls bound with `let _ =`; and
`cfg.enabled || true`, where an explicit `false` is overridden. Those shapes
were already silent in normal use (`--judge` is opt-in and off by default, so
`judge: required` findings were withheld), and none of the five appeared once
across 162 real-code findings in four repositories. The two Rust gaps are
closable with a pattern edit to `string-byte-slice` and
`discarded-fallible-result`; see #537.

Revisit only with a concrete pattern observed in real code, not from intuition.

## Three rules with no true positives since September (removed 2026-12-08, #737)

| rule | verdicts since 2026-09 | why the pattern cannot tell |
|---|---|---|
| `python/re-compile-in-loop` | 0 tp / 4 fp | `re` caches compiled patterns, so `re.search(lit, x)` in a loop is a dictionary lookup, not a compile |
| `bash/unquoted-variable` | 0 tp / 3 fp | shellcheck SC2086 does this with data-flow knowledge (numeric vars, `$#`, intentional splitting) the pattern lacks |
| `rust/discarded-fallible-result` | 0 tp / 9 fp (1/49 before) | `let _ = tx.send(..)` on a channel whose receiver may legitimately be gone is the common case; already speculative, so it only generated judge work |

**Successor to `discarded-fallible-result`:** `rust/let-underscore-result`
(#760, `precision: speculative`). It matches any `let _ = <call>;`, awaited
calls included, and excludes the shape that sank its predecessor (channel
`send`/`try_send`) along with stdio flush, `remove_*` cleanup, `unlock`,
`std::mem` helpers and `Option`-returning collection methods. On quorum's
`src/` that is 1 production hit, down from 23 for the bare `let _ =` pattern.
If its verdicts run the same way, delete it here with the evidence.

Same audit moved `string-byte-slice` (0 tp / 14 fp since September), `ha-template-none-fallback` (1 tp / 8 fp) and `non-null-assertion` (720 findings in eval/real, style rather than defect) to `precision: speculative, judge: required`.

Revisit only with a concrete pattern observed in real code that the narrower discriminator above would have caught.

## Two local-AST TypeScript checks that duplicated a YAML rule (removed 2026-12-10, #846)

| check | duplicated | verdicts |
|---|---|---|
| `local-ast:typescript/sync-in-async` | `typescript/sync-in-async` | 6 tp / 12 partial (2026-05; 6 of the partials in test files) |
| `local-ast:typescript/console-log-artifact` | `typescript/console-log-non-test` | 8 tp / 23 fp / 8 partial (2026-04 to 05; the 23 fp in test code are why #381 wrote the YAML rule) |

**Why they went.** #846 measured both YAML rules at 0 real on eval/real
(sync-in-async 0/5, console-log-non-test 0/4) and made them `precision:
speculative, judge: required`. A local-AST check is never judged and cannot
be tagged, so each kept emitting the same finding unjudged on the same line,
and the tag withheld nothing. The YAML `sync-in-async` took over what only
the local check did: bare calls (`import { readFileSync }`), and the nearest
enclosing function deciding (a sync callback inside an async function is not
flagged).

**Coverage lost:** `.tsx` files (the bundled TypeScript rules do not run on
them) no longer get either finding. `local-ast:typescript/non-null-assertion`
and `any-type` have the same shape against speculative YAML rules and were
not changed here.

Same change: `as-any-cast` (0/29 on eval/real, 25 in test files) became
`precision: speculative, judge: required, skip_test_files: true`;
`console-log-non-test` gained the missing `judge: required` and
`skip_test_files: true`; and `local-ast:rust/unwrap-in-non-test` (0 tp / 35 fp,
every fp in `tests/*.rs`) no longer reports in test-path files.

## A local-AST TypeScript check that duplicated a speculative YAML rule (removed 2026-12-11, #854)

| check | duplicated | verdicts (`feedback.jsonl`, by title) |
|---|---|---|
| `local-ast:typescript/non-null-assertion` | `typescript/non-null-assertion` | 1 tp / 5 fp / 11 partial / 3 wontfix (2026-04 to 05; 8 of the 20 in test files, 13 recorded by an agent) |

**Why it went.** The #846 entry above names it: same shape as the two it
deleted. A local-AST check is never judged, so whatever it reports is shown
even when the speculative YAML rule for the same thing is withheld. It
matched exactly the node the YAML rule matches (`non_null_expression`), so
the speculative tag (720 findings on eval/real, style rather than defect)
withheld nothing.

**Not removed: `local-ast:typescript/any-type`** (1 tp / 2 partial / 0 fp).
The #846 entry above and #854 listed it as a duplicate of `as-any-cast`, but
it reports `: any` annotations and `as-any-cast` matches `as any` casts, so it
is a different pattern with no precision case against it.

**Coverage lost:** `.tsx` files (the bundled TypeScript rules do not run on
them) no longer get a non-null assertion finding.

**Guard.** `ast_grep::tests::no_local_ast_check_duplicates_a_speculative_rule`
enumerates every bundled `precision: speculative` rule, requires its fixture
`rules/<lang>/tests/<id>.*`, runs the local-AST checks over that fixture, and
fails when one fires on every line the rule matches. It decides by running
the code rather than by name, so a new speculative rule or a new local check
is covered without editing the test. It caught `non-null-assertion` and
passes with `any-type` in place. It also flagged
`local-ast:yaml/states-no-availability-check` against `ha-template-none-fallback`
only because every case in that fixture read `states()`; the fixture now has a
`state_attr()` case the broader local check does not report, and the two
claims (no availability check; a unit suffix that renders `None K`) differ.
