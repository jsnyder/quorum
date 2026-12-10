"""PROTOTYPE (throwaway): what should the unit of review be?

Per case (one PR), built from the prompts quorum actually sent (captured/):
  A_file_plus_pr   one call per file + the rest of the PR diff (= V5 in variants.py)
  B_lang_group     one call per language group: every file's view together + the rest of the PR diff
  C1_contrib_desc  decompose (cheap model) from PR title/body + hunk headers -> review each contribution
  C2_contrib_commits  same, intent from the PR's commit messages
  C3_contrib_ast   deterministic grouping (hunks sharing identifiers), no intent, no decompose call
Reports recall (judged by meaning, same judge as variants.py) and up-front vs review cost (chars/4 ~ tokens).

usage: REP=1 python3 units.py [--only A,B,C1,C2,C3]
"""
import copy, glob, json, re, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import variants as V  # chat (cached), judge, findings_of, pr_intent, git, CASES, REVIEWER

HERE = V.HERE
DECOMPOSER = "gemini-3.5-flash-lite"
BG_CAP = 40_000  # whole-PR diff cap (chars); shared prefix across calls
ONLY = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
LANG = {".ts": "ts", ".tsx": "ts", ".js": "ts", ".mjs": "ts", ".rs": "rs", ".py": "py", ".go": "go"}
COST = {}  # arm -> {"upfront": chars, "review": chars, "calls": n, "upfront_s": secs}


def meter(arm, kind, chars, secs=0.0):
    c = COST.setdefault(arm, {"upfront": 0, "review": 0, "calls": 0, "upfront_s": 0.0})
    c[kind] += chars
    c["calls"] += 1
    if kind == "upfront":
        c["upfront_s"] += secs


def split_request(body):
    """(rules, per-file block, user) from one captured request."""
    s = [m for m in body["messages"] if m["role"] == "system"][0]["content"]
    u = [m for m in body["messages"] if m["role"] == "user"][0]["content"]
    c = s.rfind("<code_to_review>")
    r = s.rfind("<review_context>", 0, c)
    start = r if r >= 0 else c
    return s[:start], s[start:], u


def hunks(patch):
    """[(id, path, header, body)] for every hunk in the PR."""
    out, cur, h = [], None, None
    for l in patch.splitlines():
        if l.startswith("diff --git"):
            cur = l.split(" b/")[-1]
            h = None
        elif l.startswith("@@") and cur:
            h = [len(out), cur, l, []]
            out.append(h)
        elif h is not None and l[:1] in "+- ":
            h[3].append(l)
    return [(i, p, hd, "\n".join(b)) for i, p, hd, b in out]


def background(hs, exclude_ids):
    return "\n".join(f"--- {p} {hd}\n{b}" for i, p, hd, b in hs if i not in exclude_ids)[:BG_CAP]


def review(arm, rules, blocks, user, extra_sections, files, pr_diff):
    """One reviewer call over several files' blocks; findings must name their file.

    Prefix = rules + the whole PR diff, byte-identical for every call in a case, so a provider's
    prompt cache can serve it; only the unit-specific tail differs."""
    prefix = rules + (f"<pull_request_diff>\nThe whole change, for reference; report defects only in "
                      f"the files under review.\n{pr_diff}\n</pull_request_diff>\n\n")
    sysm = prefix
    for tag, text in extra_sections:
        if text.strip():
            sysm += (f"<{tag}>\nContext for reference only; report defects only in the files under "
                     f"review.\n{text}\n</{tag}>\n\n")
    sysm += "\n\n".join(blocks)
    note = ("" if len(files) == 1 else
            f"\n\nYou are reviewing {len(files)} files together as one change. Every finding must include "
            f'a "file" field with the exact path of the file it is in.')
    body = {"model": V.REVIEWER, "reasoning_effort": "low", "max_completion_tokens": 16384,
            "cache": {"no-cache": True},
            "messages": [{"role": "system", "content": sysm}, {"role": "user", "content": user + note}]}
    meter(arm, "review", len(sysm) + len(user))
    COST[arm]["cacheable"] = COST[arm].get("cacheable", 0) + len(prefix)
    fs = V.findings_of(V.chat(body))
    if fs is None:
        raise SystemExit(f"FATAL: unparseable reviewer reply ({arm})")
    if len(files) == 1:
        for f in fs:
            f.setdefault("file", files[0])
    return fs


def decompose(arm, intent, hs):
    """Cheap model: partition hunks into functional contributions. Input is headers + 3 lines each."""
    listing = "\n".join(f"[{i}] {p} {hd}\n" + "\n".join(b.splitlines()[:3]) for i, p, hd, b in hs)[:40_000]
    prompt = ("Split this code change into its functional contributions (each a coherent piece of "
              "behaviour the change adds or alters). Assign every hunk id to exactly one contribution.\n\n"
              f"Stated intent:\n{intent or '(none)'}\n\nHunks:\n{listing}\n\n"
              'Answer JSON only: {"contributions": [{"intent": "<one sentence>", "hunks": [ids]}]}')
    t = time.time()
    out = V.chat({"model": DECOMPOSER, "messages": [{"role": "user", "content": prompt}],
                  "max_tokens": 4096})
    meter(arm, "upfront", len(prompt), time.time() - t)
    j = V.findings_of(out)
    if not isinstance(j, dict) and not isinstance(j, list):
        raise SystemExit(f"FATAL: decomposition unparseable: {out[:200]!r}")
    cs = j.get("contributions", []) if isinstance(j, dict) else j
    seen = {h for c in cs for h in c.get("hunks", [])}
    missing = [i for i, *_ in hs if i not in seen]
    if missing:  # never drop a hunk: unassigned ones form their own contribution
        cs.append({"intent": "(unassigned hunks)", "hunks": missing})
    return [(c.get("intent", ""), set(c.get("hunks", []))) for c in cs]


IDENT = re.compile(r"\b[A-Za-z_][A-Za-z0-9_]{3,}\b")
STOP = set(V.KEYWORDS) | {"const", "self", "this", "true", "false", "null", "None", "return", "async",
                          "await", "impl", "type", "string", "number", "import", "from", "export"}


def ast_groups(hs):
    """Deterministic: union hunks in the same file or sharing a changed identifier."""
    parent = list(range(len(hs)))

    def find(x):
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    owner = {}
    for i, p, hd, b in hs:
        changed = "\n".join(l[1:] for l in b.splitlines() if l[:1] in "+-")
        for name in set(IDENT.findall(changed)) - STOP | {f"file:{p}"}:
            if name in owner:
                parent[find(i)] = find(owner[name])
            else:
                owner[name] = i
    groups = {}
    for i, *_ in hs:
        groups.setdefault(find(i), set()).add(i)
    return [("", g) for g in groups.values()]


def commit_messages(case, wt):
    mb = V.git(wt, "merge-base", case["base"], case["commit"]).strip()
    return V.git(wt, "log", "--format=%s%n%b", f"{mb}..{case['commit']}")[:6000]


def run_case(path_json):
    cap = json.load(open(path_json))
    case = V.CASES[cap["case"]]
    patch = Path(cap["patch"]).read_text(errors="replace")
    hs = hunks(patch)
    pr = background(hs, set())  # whole PR diff, capped
    parts = {}
    for req in cap["requests"]:
        rules, block, user = split_request(req["body"])
        f = json.loads(block[block.rfind("<code_to_review>"):].splitlines()[1])["filename"]
        parts[f] = (rules, block, user)
    files = list(parts)
    rules, _, user = parts[files[0]]
    out = {}  # arm -> {file: [findings]}

    def add(arm, fs):
        for x in fs:
            out.setdefault(arm, {}).setdefault(x.get("file", ""), []).append(x)

    def own(f):
        return {i for i, p, *_ in hs if p == f}

    if not ONLY or "A" in ONLY:
        for f in files:
            add("A_file_plus_pr", review("A_file_plus_pr", rules, [parts[f][1]], user,
                                         [], [f], pr))
    if not ONLY or "B" in ONLY:
        by = {}
        for f in files:
            by.setdefault(LANG.get(Path(f).suffix, Path(f).suffix), []).append(f)
        for g in by.values():
            ids = set().union(*(own(f) for f in g))
            add("B_lang_group", review("B_lang_group", rules, [parts[f][1] for f in g], user,
                                       [], g, pr))
    for arm, key in (("C1_contrib_desc", "C1"), ("C2_contrib_commits", "C2"), ("C3_contrib_ast", "C3")):
        if ONLY and key not in ONLY:
            continue
        if key == "C3":
            contribs = ast_groups(hs)
        else:
            intent = V.pr_intent(case) if key == "C1" else commit_messages(case, cap["worktree"])
            contribs = decompose(arm, intent, hs)
        for intent, ids in contribs:
            fs_in = [f for f in files if own(f) & ids]
            if not fs_in:
                continue  # contribution touches no file under review in this capture
            mine = "\n".join(f"--- {p} {hd}\n{b}" for i, p, hd, b in hs if i in ids)[:30_000]
            extra = [("contribution_intent", intent)] if intent else []
            extra += [("contribution_diff", mine)]
            add(arm, review(arm, rules, [parts[f][1] for f in fs_in], user, extra, fs_in, pr))

    res = []
    for arm, byfile in out.items():
        for d in case["defects"]:
            if d["path"] not in files:
                continue
            fs = byfile.get(d["path"], [])
            res.append({"case": cap["case"], "arm": arm, "path": d["path"], "hit": V.judge(d, fs),
                        "needs_other_files": d["needs_other_files"], "n_findings": len(fs)})
    return res


def main():
    paths = sorted(glob.glob(str(HERE / "captured" / "*.json")))
    with ThreadPoolExecutor(6) as ex:  # cases in parallel; calls inside a case are sequential
        res = [r for rs in ex.map(run_case, paths) for r in rs]
    json.dump({"results": res, "cost": COST}, open(HERE / f"units-REP{__import__('os').environ.get('REP', '')}.json", "w"), indent=1)
    print(f"{'arm':20} {'all/39':>7} {'other/23':>9} {'local/16':>9} {'findings':>9} {'calls':>6} {'upfront ktok':>13} {'review ktok':>12} {'upfront s':>10} {'cacheable':>10}")
    for arm in sorted({r["arm"] for r in res}):
        rs = [r for r in res if r["arm"] == arm]
        o = [r for r in rs if r["needs_other_files"]]
        l = [r for r in rs if not r["needs_other_files"]]
        c = COST.get(arm, {})
        print(f"{arm:20} {sum(r['hit'] for r in rs):3}/{len(rs):<3} {sum(r['hit'] for r in o):5}/{len(o):<3} "
              f"{sum(r['hit'] for r in l):5}/{len(l):<3} {sum(r['n_findings'] for r in rs):9} {c.get('calls', 0):6} "
              f"{c.get('upfront', 0)/4000:13.1f} {c.get('review', 0)/4000:12.1f} {c.get('upfront_s', 0):10.1f} {c.get('cacheable', 0)/max(c.get('review', 1), 1):10.0%}")


if __name__ == "__main__":
    main()
