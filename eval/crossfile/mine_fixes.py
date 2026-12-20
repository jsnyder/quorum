#!/usr/bin/env python3
"""Mine fix commits that name the earlier PR which introduced the defect.

A candidate is a pair on one repository's default branch: a fix commit whose
message ties a regression to PR #N ("regression from #N", "introduced in #N",
"broken by #N", ...), and the squash commit of #N itself. The earlier commit is
the review input (base = its first parent, commit = itself); the fix shows
where the defect is. Nobody had to notice the defect while reading the diff,
which is the bias eval/real has.

Works on the blobless clone eval/real/run_cases.py keeps under
~/.cache/quorum-eval-real/repos (cloned here if missing) and makes no GitHub
API call. `--head` pins the newest commit considered and `--since` the oldest,
so a re-run prints the same candidates in the same order.

usage: mine_fixes.py OWNER/REPO --head SHA [--since YYYY-MM-DD] [--max-files N] > candidates.jsonl
"""
import importlib.util, json, re, subprocess, sys
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("run_cases", HERE.parent / "real" / "run_cases.py")
run_cases = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(run_cases)
REPOS, CODE, git = run_cases.REPOS, run_cases.CODE, run_cases.git

# A word that blames, then a PR reference close behind it on the same line.
# "follow-up to", "since" and "after" were tried and dropped: 1,256 more pairs,
# nearly all planned continuations rather than defects.
BLAME = (r"regress\w*|broke\b|broken\b|breaks?\b|breakage|introduced|caused|fallout|missed|overlooked|"
         r"forgot\w*|oversight|bug in")
REF = re.compile(rf"\b({BLAME})\b([^\n]{{0,100}}?)(?:#|/pull/)(\d+)", re.I)
SUBJECT_PR = re.compile(r"\(#(\d+)\)\s*$")
TESTISH = re.compile(r"(^|/)(tests?|__tests__|testdata|e2e|spec|fixtures?|snapshots?)(/|$)|[._-](test|spec)\.|_test\.go$|\.snap$")


def is_code(path):
    return path.endswith(CODE) and not TESTISH.search(path)


def files(repo, sha):
    return [f for f in git(repo, "diff-tree", "--no-commit-id", "--name-only", "-r", "-m",
                           "--first-parent", sha).splitlines() if f]


def arg(name, default=None):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def main():
    name, head = sys.argv[1], arg("--head")
    if not head:
        sys.exit("--head is required: without it the window drifts as new commits land")
    since, max_files = arg("--since", "2026-01-01"), int(arg("--max-files", 40))
    repo = REPOS / name.replace("/", "_")
    if not repo.exists():
        REPOS.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", "-q", "--filter=blob:none", "--no-checkout",
                        f"https://github.com/{name}.git", str(repo)], check=True)
    if subprocess.run(["git", "-C", str(repo), "cat-file", "-e", f"{head}^{{commit}}"],
                      capture_output=True).returncode:
        # A clone made before the pinned head was published lacks it.
        subprocess.run(["git", "-C", str(repo), "fetch", "-q", "--filter=blob:none", "origin", head], check=True)
    log = git(repo, "log", "--first-parent", f"--since={since}T00:00:00Z", head,
              "--format=%H%x1f%cI%x1f%s%x1f%b%x1e")
    commits = [c.strip("\n").split("\x1f") for c in log.split("\x1e") if c.strip()]
    by_pr = {}
    for sha, date, subject, body in commits:
        m = SUBJECT_PR.search(subject)
        if m:
            by_pr.setdefault(int(m.group(1)), (sha, date, subject))
    n = 0
    for sha, date, subject, body in commits:
        if subject.lower().startswith(("revert", "reapply", "reland")):
            continue  # a revert undoes the whole change; it locates nothing
        own = SUBJECT_PR.search(subject)
        own = int(own.group(1)) if own else None
        seen = set()
        for m in REF.finditer(subject + "\n" + body):
            pr = int(m.group(3))
            if pr == own or pr in seen or pr not in by_pr:
                continue
            seen.add(pr)
            intro_sha, intro_date, intro_subject = by_pr[pr]
            # %cI carries each commit's own UTC offset: compare instants, not strings.
            if datetime.fromisoformat(intro_date) >= datetime.fromisoformat(date) or intro_subject.lower().startswith(("revert", "reapply", "reland")):
                continue
            intro_files, fix_files = files(repo, intro_sha), files(repo, sha)
            intro_code = [f for f in intro_files if is_code(f)]
            fix_code = [f for f in fix_files if is_code(f)]
            if not intro_code or not fix_code or len(intro_files) > max_files:
                continue
            n += 1
            print(json.dumps({
                "repo": name, "intro_pr": pr, "commit": intro_sha, "base": intro_sha + "^",
                "intro_subject": intro_subject, "intro_date": intro_date,
                "fix_pr": own, "fix_commit": sha, "fix_subject": subject, "fix_date": date,
                "blame": m.group(1).lower(), "phrase": m.group(0)[:200],
                "intro_files": intro_code, "fix_files": fix_code,
                "fix_in_diff": [f for f in fix_code if f in intro_files],
                "fix_outside_diff": [f for f in fix_code if f not in intro_files],
            }), flush=True)
    print(f"{name}: {len(commits)} commits, {n} candidates", file=sys.stderr)


if __name__ == "__main__":
    main()
