#!/usr/bin/env python3
"""Mechanical checks on cases.json against the repositories themselves.

For every defect: its file is in the reviewed diff (the same merge-base diff
eval/real/run_cases.py builds) and its lines exist at the reviewed commit; every
`needs` path exists at the reviewed commit and has no hunk in the diff; a
`needs` symbol's last identifier occurs in that file at that commit. This does
not judge whether the defect is real or needs the code: that was done by hand.
It only catches a record that drifted from the code.

Uses the clones under ~/.cache/quorum-eval-real (fetched if missing). No GitHub
API calls, no model calls. Exits 1 on any failure.

usage: verify.py [cases.json]
"""
import importlib.util, json, re, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("run_cases", HERE.parent / "real" / "run_cases.py")
run_cases = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(run_cases)
REPOS, git = run_cases.REPOS, run_cases.git


def have(repo, sha):
    return not subprocess.run(["git", "-C", str(repo), "cat-file", "-e", sha + "^{commit}"],
                              capture_output=True).returncode


def added_lines(patch):
    """New-side line numbers a unified patch for one file adds."""
    out, n = set(), 0
    for l in patch.splitlines():
        m = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)", l)
        if m:
            n = int(m.group(1))
        elif l.startswith("+") and not l.startswith("+++"):
            out.add(n)
            n += 1
        elif not l.startswith("-") and not l.startswith("\\"):
            n += 1
    return out


def check(case):
    repo = REPOS / case["repo"].replace("/", "_")
    if not repo.exists():
        REPOS.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", "-q", "--filter=blob:none", "--no-checkout",
                        f"https://github.com/{case['repo']}.git", str(repo)], check=True)
    commit, base = case["commit"], case["base"]
    if not (have(repo, commit) and have(repo, base)):
        git(repo, "fetch", "-q", "origin", commit, base)
    mb = git(repo, "merge-base", base, commit).strip()
    changed = set(git(repo, "diff", "--name-only", mb, commit).split("\n")) - {""}
    errs = []
    for d in case["defects"]:
        where = f'{case["id"]} {d["path"]}:{d["start_line"]}'
        if d["path"] not in changed:
            errs.append(f"{where}: defect file is not in the diff")
            continue
        shown = subprocess.run(["git", "-C", str(repo), "show", f'{commit}:{d["path"]}'],
                               capture_output=True, text=True)
        if shown.returncode:
            errs.append(f"{where}: defect file does not exist at the reviewed commit")
            continue
        n = len(shown.stdout.splitlines())
        if not 1 <= d["start_line"] <= d["line"] <= n:
            errs.append(f"{where}: lines outside the file ({n} lines)")
        added = added_lines(git(repo, "diff", mb, commit, "--", d["path"]))
        near = any(a in added for a in range(d["start_line"] - run_cases.SLACK, d["line"] + run_cases.SLACK + 1))
        d["_on_added_lines"] = near
        for need in d["needs"]:
            if need["path"] in changed:
                errs.append(f'{where}: needs {need["path"]} is in the diff')
                continue
            p = subprocess.run(["git", "-C", str(repo), "show", f'{commit}:{need["path"]}'],
                               capture_output=True, text=True)
            if p.returncode:
                errs.append(f'{where}: needs {need["path"]} does not exist at the reviewed commit')
                continue
            # The symbol is a name, then optional prose ("Item::reload (default
            # body)", "WM_NCHITTEST handling"): check the last identifier of the
            # name (`ToConds` in `FindRunnerOptions.ToConds`) as a whole word.
            ident = re.findall(r"[A-Za-z_][A-Za-z0-9_]*", need["symbol"].split()[0] if need["symbol"].split() else "")
            if ident and not re.search(rf"\b{re.escape(ident[-1])}\b", p.stdout):
                errs.append(f'{where}: {ident[-1]} does not occur in {need["path"]} at the reviewed commit')
    return errs, len(changed)


def main():
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "cases.json"
    cases = json.loads(path.read_text())
    bad = 0
    for c in cases:
        errs, nfiles = check(c)
        off = [d["path"] for d in c["defects"] if d.get("_on_added_lines") is False]
        print(f'{"FAIL" if errs else "ok  "} {c["id"]}: {len(c["defects"])} defect(s), {nfiles} file(s) in the diff'
              + (f"; not within {run_cases.SLACK} lines of an added line: {off}" if off else ""))
        for e in errs:
            print("   ", e)
        bad += bool(errs)
    print(f"{len(cases) - bad} of {len(cases)} cases pass")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
