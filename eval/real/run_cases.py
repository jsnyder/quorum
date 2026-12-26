#!/usr/bin/env python3
"""Run quorum over mined real-bug cases and score recall.

A case is one (repo, pr, reviewed commit): the PR diff at that commit is the
input, every kept bot comment on it is a known defect. A finding hits a defect
when it is on the same file within SLACK lines of the commented range. That is
a position match, not a judgment: shift every defect by ~40 lines to get the
chance baseline, and judge hits by hand or with a model before quoting recall.

Clones and worktrees live under $QUORUM_EVAL_REAL_CACHE (default
~/.cache/quorum-eval-real), never in this repository.

This spends money: every case is a live review with --no-cache.

usage: run_cases.py cases.json --model M [--quorum BIN] [--jobs N] [--quorum-arg ARG ...]
                    [--calibrator-model FILE] > results.json

--quorum-arg passes one more argument to every `quorum review` (repeatable),
e.g. `--quorum-arg --no-whole-diff` for the before/after of #800.

--calibrator-model gives every review a copy of this calibrator_model.toml, so
P(real) decides as it does in a deployed quorum (#972). Without it no
calibrator model runs. Past verdicts are never given: they name some of the
defects scored here.
"""
import hashlib, json, os, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

CACHE = Path(os.environ.get("QUORUM_EVAL_REAL_CACHE", Path.home() / ".cache" / "quorum-eval-real"))
REPOS = CACHE / "repos"
WORK = CACHE / "work"
SLACK = 3
TIMEOUT = 1800  # seconds per case review
MAX_FILES = 12
CODE = (".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".go")


def git(repo, *args):
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, check=True).stdout


def prepare(case):
    """Worktree at the reviewed commit plus the PR diff up to it."""
    repo = REPOS / case["repo"].replace("/", "_")
    if not repo.exists():
        REPOS.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", "-q", "--filter=blob:none", "--no-checkout",
                        f"https://github.com/{case['repo']}.git", str(repo)], check=True)
    wt = WORK / f'{case["repo"].replace("/", "_")}-{case["pr"]}-{case["commit"][:10]}'
    patch = wt.parent / (wt.name + ".patch")  # with_suffix would cut at a dot in the repo name
    if not wt.exists():
        git(repo, "fetch", "-q", "origin", case["commit"], case["base"])
        git(repo, "worktree", "add", "-q", "--detach", str(wt), case["commit"])
    if not patch.exists():
        mb = git(repo, "merge-base", case["base"], case["commit"]).strip()
        patch.write_text(git(repo, "diff", mb, case["commit"]))
    files = [l[6:] for l in patch.read_text().splitlines() if l.startswith("+++ b/")]
    files = [f for f in files if f.endswith(CODE)]
    # Every defect's file first, then the rest of the diff up to the cap.
    must = list(dict.fromkeys(d["path"] for d in case["defects"]))
    files = must + [f for f in files if f not in must][: max(0, MAX_FILES - len(must))]
    return wt, patch, [f for f in files if (wt / f).exists()]


def review(case, model, quorum, extra=(), calibrator_model=None):
    wt, patch, files = prepare(case)
    home = Path(tempfile.mkdtemp(prefix="qcase-"))
    env = dict(os.environ, HOME=str(home), QUORUM_HOME=str(home / ".quorum"),
               QUORUM_DISABLE_EMBEDDINGS="1")
    cmd = [quorum, "review", *files, "--diff-file", str(patch), "--json", "--no-cache",
           "--skip-context7", "--show-out-of-diff", "--model", model, *extra]
    state = home / ".quorum"
    audit = str(state)
    if calibrator_model is not None:
        state.mkdir()
        (state / "calibrator_model.toml").write_bytes(calibrator_model)
    try:
        p = subprocess.run(cmd, cwd=wt, capture_output=True, text=True, env=env, timeout=TIMEOUT)
    except subprocess.TimeoutExpired as e:
        # Raised inside the thread pool this aborted the whole run (#761).
        # The captured output is bytes here even with text=True.
        err = e.stderr.decode("utf-8", "replace") if isinstance(e.stderr, bytes) else (e.stderr or "")
        return {"case": case["id"], "returncode": None, "audit": audit, "files": len(files),
                "defects": len(case["defects"]),
                "error": f"timed out after {TIMEOUT} s", "stderr": err, "hits": [], "findings": 0}
    result = {**result_from_run(case, wt, p, audit), "files": len(files)}
    if calibrator_model is not None:
        try:
            result["calibrator_removed"] = calibrator_removed(state)
        except Exception as e:
            # Whatever is wrong with it: one case's trace must not lose the results of a paid run.
            result["error"] = f"unreadable calibrator traces: {e!r}"
    return result


def calibrator_removed(state):
    """The findings the calibrator removed from one run's output, from its
    traces. A run that calibrated nothing writes none."""
    traces = state / "calibrator_traces.jsonl"
    if not traces.exists():
        return []
    rows = [json.loads(l) for l in traces.read_text().splitlines() if l.strip()]
    return [{"file": t.get("file_path"), "title": t["finding_title"], "real_p": t.get("real_p")}
            for t in rows if t.get("action") == "disputed"]


# A failed skill axis prints this on stderr. Older binaries exited 1 on it,
# the same code as "warnings found" (#761), so the line counts on its own.
AXES_FAILED = "skill axes failed"


def result_from_run(case, wt, p, audit):
    """Score one finished `quorum review` run.

    Exit 3, or any failed skill axis, makes the case errored: its JSON is a
    partial review (often AST-only) and must not be scored as a completed one.
    The full stderr is kept, since the provider's message comes before the
    summary that a tail would keep. Three fable runs on 2026-12-09 were
    scored as complete with most of their model calls failed (#761).
    """
    # `defects` lets the summary count an errored case's defects as misses.
    base = {"case": case["id"], "returncode": p.returncode, "audit": audit,
            "defects": len(case["defects"])}
    failed_axes = [l for l in p.stderr.splitlines() if AXES_FAILED in l]
    if p.returncode == 3 or failed_axes:
        reason = failed_axes[0] if failed_axes else f"exit {p.returncode}"
        return {**base, "error": reason, "stderr": p.stderr, "hits": [], "findings": 0}
    try:
        out = json.loads(p.stdout)
    except json.JSONDecodeError:
        return {**base, "error": "stdout is not JSON", "stderr": p.stderr, "hits": [], "findings": 0}
    findings = []
    verified = "Deep candidates:" in p.stderr
    for f in out:
        for x in f.get("findings", []) if isinstance(f, dict) else []:
            # Rule findings are kept too; `source` and the `rule-name:` title prefix tell them apart.
            findings.append({"file": os.path.relpath(f["file"], wt) if os.path.isabs(f["file"]) else f["file"],
                             "line": x.get("line_start") or x.get("line"),
                             "end": x.get("line_end"), "in_diff": x.get("in_diff"),
                             "title": x.get("title", "")[:160], "source": x.get("source"),
                             # The model's stated confidence; --deep's verify turn caps an
                             # unconfirmed finding at 0.5 (#882). None for rule findings.
                             "llm_confidence": x.get("llm_confidence"),
                             "description": (x.get("description") or "")[:1000],
                             # Only a run whose candidates turn ran has verdicts.
                             "verdict": deep_verdict(x) if verified else None})
    hits = []
    for d in case["defects"]:
        lo, hi = d["start_line"] - SLACK, d["line"] + SLACK
        m = [x for x in findings if (x["file"] == d["path"] or x["file"].endswith("/" + d["path"])) and x["line"]
             and x["line"] <= hi and (x["end"] or x["line"]) >= lo]
        hits.append({"url": d["url"], "hit": bool(m), "shown": any(x["in_diff"] is not False for x in m),
                     "by": [x["title"] for x in m][:3]})
    return {**base, "findings": len(findings), "all": findings,
            "hits": hits, "stderr_tail": p.stderr[-300:]}


UNCONFIRMED_PREFIX = "unconfirmed: "


def deep_verdict(x):
    """A --deep finding's verify verdict (#882): "unconfirmed" when its title
    carries the label quorum adds, else what its reasoning starts with
    ("confirmed:" / "unconfirmed:", as the verify prompt asks); None for
    findings that went through no verify turn. Since #896 the finding says it
    itself (`verify_verdict`), which is read first: an "unanswered" finding
    (#902, a candidate the verify turn skipped) carries the same title label
    as an unconfirmed one."""
    if isinstance(x.get("verify_verdict"), str):
        return x["verify_verdict"]
    if x.get("title", "").lower().startswith(UNCONFIRMED_PREFIX):
        return "unconfirmed"
    reasoning = (x.get("reasoning") or "").lstrip().lower()
    for verdict in ("unconfirmed", "confirmed"):
        if reasoning.startswith(verdict + ":"):
            return verdict
    return None


def summary(model, results):
    """The stderr summary. Errored cases are excluded from the score and
    listed one per line, so a mostly-failed run cannot read as a result."""
    done = [r for r in results if "error" not in r]
    errored = [r for r in results if "error" in r]
    total = sum(len(r["hits"]) for r in done)
    hit = sum(h["hit"] for r in done for h in r["hits"])
    shown = sum(h["shown"] for r in done for h in r["hits"])
    lines = [f"{model}: {hit}/{total} defects position-matched ({shown} shown by default) "
             f"over {len(done)} completed case(s), {sum(r['findings'] for r in done)} findings, "
             f"{len(errored)} errored case(s)"]
    # Recall over completed cases flatters a run whose failures fell on hard
    # cases; the conservative figure counts an errored case's defects as misses.
    every = total + sum(r.get("defects", len(r["hits"])) for r in errored)
    rate = 100 * len(done) // len(results) if results else 0
    lines.append(f"  {len(done)} of {len(results)} case(s) completed ({rate}%); "
                 f"conservative recall {hit}/{every} (errored cases' defects counted as misses)")
    removed = [r["calibrator_removed"] for r in results if "calibrator_removed" in r]
    if removed:
        lines.append(f"  calibrator removed {sum(map(len, removed))} finding(s), listed per case in the results JSON")
    if errored:
        lines += [f"  errored {r['case']}: exit {r['returncode']}: {r['error']}" for r in errored]
        # Last, so any tail of the .err file shows it.
        lines.append(f"ERROR: {model}: {len(errored)} of {len(results)} case(s) did not complete "
                     "and are NOT scored (listed above; full stderr in the results JSON)")
    return "\n".join(lines)


def parse_args(argv):
    """Left to right, so a `--quorum-arg` value is never read as an option."""
    opts = {"cases": None, "model": None, "quorum": "quorum", "jobs": 4, "extra": [],
            "calibrator_model": None}
    it = iter(argv)
    for a in it:
        if a in ("--model", "--quorum", "--jobs", "--quorum-arg", "--calibrator-model"):
            v = next(it, None)
            if v is None:
                sys.exit(f"{a} needs a value\n{__doc__}")
            if a == "--quorum-arg":
                opts["extra"].append(v)
            elif a == "--calibrator-model":
                opts["calibrator_model"] = Path(v)
            else:
                opts[a[2:]] = int(v) if a == "--jobs" else v
        elif opts["cases"] is None and not a.startswith("--"):
            opts["cases"] = a
        else:
            sys.exit(f"unexpected argument {a!r}\n{__doc__}")
    if opts["cases"] is None or opts["model"] is None:
        sys.exit(f"cases.json and --model are required\n{__doc__}")
    return opts


def main():
    opts = parse_args(sys.argv[1:])
    cases = json.loads(Path(opts["cases"]).read_text())
    model, quorum, jobs, extra = opts["model"], opts["quorum"], opts["jobs"], opts["extra"]
    calibrator_model, run = opts["calibrator_model"], {}
    if calibrator_model is not None:
        if not calibrator_model.is_file():
            sys.exit(f"--calibrator-model {calibrator_model}: no such file")
        if "QUORUM_DISABLE_CALIBRATOR" in os.environ:
            sys.exit("--calibrator-model has no effect with QUORUM_DISABLE_CALIBRATOR set; unset one")
        # Read once, so every case gets the bytes the hash names.
        calibrator_model = calibrator_model.read_bytes()
        run["calibrator_model_sha256"] = hashlib.sha256(calibrator_model).hexdigest()
    WORK.mkdir(parents=True, exist_ok=True)
    for c in cases:  # worktrees serially: git locks the repo
        prepare(c)
    with ThreadPoolExecutor(jobs) as ex:
        results = list(ex.map(lambda c: review(c, model, quorum, extra, calibrator_model), cases))
    print(summary(model, results), file=sys.stderr)
    json.dump({"model": model, "quorum_args": extra, **run, "results": results}, sys.stdout, indent=1)
    # A run with errored cases is not a result to compare; say so in the
    # exit status too, for run_models.sh and anything else that scripts it.
    if any("error" in r for r in results):
        sys.exit(3)


if __name__ == "__main__":
    main()
