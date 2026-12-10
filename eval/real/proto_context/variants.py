"""PROTOTYPE (throwaway, #context-spike): which context makes the reviewer
catch the eval/real defects it misses?

Takes the prompts capture.py recorded, adds one kind of source at a time,
sends each variant to the reviewer model directly, and has a judge model
decide whether any finding matches each defect's `bug` text.
usage: python3 variants.py [--reviewer gpt-6.1-terra] [--judge claude-sonnet-5-5] [--only V0,V3]
Prints a table; writes results.json. Spends money.
"""
import copy, glob, json, os, re, subprocess, sys, time, urllib.error, urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
CAP = 30_000  # chars per added section
ARGS = sys.argv[1:]
REVIEWER = ARGS[ARGS.index("--reviewer") + 1] if "--reviewer" in ARGS else "gpt-6.1-terra"
JUDGE = ARGS[ARGS.index("--judge") + 1] if "--judge" in ARGS else "claude-sonnet-5-5"
ONLY = set(ARGS[ARGS.index("--only") + 1].split(",")) if "--only" in ARGS else None
CASES = {c["id"]: c for c in json.load(open(HERE.parent / "cases.json"))}


CACHE_DIR = HERE / "cache"
CACHE_DIR.mkdir(exist_ok=True)


def chat(body):
    """Cached on disk by request body: a rerun never pays twice."""
    import hashlib
    body = dict(body, timeout=600)  # LiteLLM per-request timeout (proxy default 60 s)
    key = hashlib.sha256((os.environ.get("REP", "") + json.dumps(body, sort_keys=True)).encode()).hexdigest()
    hit = CACHE_DIR / f"{key}.txt"
    if hit.exists():
        return hit.read_text()
    out = _chat(body)
    hit.write_text(out)
    return out


def _chat(body):
    base = os.environ["QUORUM_BASE_URL"].rstrip("/")
    req = urllib.request.Request(base + "/chat/completions", data=json.dumps(body).encode(), headers={
        "Authorization": "Bearer " + os.environ["QUORUM_API_KEY"], "Content-Type": "application/json"})
    for a in range(6):
        try:
            with urllib.request.urlopen(req, timeout=900) as r:
                return json.load(r)["choices"][0]["message"]["content"] or ""
        except urllib.error.HTTPError as e:
            if e.code < 500 and e.code not in (408, 429):
                # Fail fast: budget, auth or model errors are not "no match".
                raise SystemExit(f"FATAL {e.code}: {e.read().decode()[:300]}")
            err = e
            time.sleep(3 * (a + 1))
        except Exception as e:
            err = e
            time.sleep(3 * (a + 1))
    raise SystemExit(f"FATAL after retries: {err}")


def git(wt, *a):
    return subprocess.run(["git", "-C", wt, *a], capture_output=True, text=True).stdout


# ---------------------------------------------------------------- context sources
DEF_PATS = [
    r"\bfn\s+([A-Za-z_]\w*)",                                   # rust
    r"\bfunction\s+([A-Za-z_$][\w$]*)",                          # js/ts
    r"\b(?:const|let)\s+([A-Za-z_$][\w$]*)\s*=\s*(?:async\s*)?\(",  # ts arrow
    r"^\s*(?:public |private |protected |static |async )*([A-Za-z_$][\w$]*)\s*\([^)]*\)\s*[:{]",  # method
    r"\bdef\s+([A-Za-z_]\w*)",                                   # python
]
KEYWORDS = {"if", "for", "while", "switch", "return", "match", "catch", "function", "await", "new",
            "typeof", "Some", "Ok", "Err", "None", "Vec", "String", "Box", "self", "super", "map",
            "unwrap", "expect", "clone", "push", "get", "len", "iter", "into", "from", "as_ref"}


def changed_lines(patch_text, path):
    """'+' lines of one file in the patch, and the hunk headers' context."""
    out, cur = [], None
    for l in patch_text.splitlines():
        if l.startswith("+++ b/"):
            cur = l[6:]
        elif cur == path and l.startswith("@@"):
            out.append(l.split("@@")[-1])
        elif cur == path and l.startswith("+") and not l.startswith("+++"):
            out.append(l[1:])
    return out


def defined_names(lines):
    names = []
    for l in lines:
        for p in DEF_PATS:
            for m in re.finditer(p, l):
                n = m.group(1)
                if n not in KEYWORDS and len(n) > 2:
                    names.append(n)
    return list(dict.fromkeys(names))


def called_names(lines):
    names = []
    for l in lines:
        for m in re.finditer(r"([A-Za-z_$][\w$]*)\s*(?:::<[^>]*>)?\(", l):
            n = m.group(1)
            if n not in KEYWORDS and len(n) > 3:
                names.append(n)
    return list(dict.fromkeys(names))


def snippet(wt, f, line, before, after):
    try:
        src = (Path(wt) / f).read_text(errors="replace").splitlines()
    except Exception:
        return ""
    a, b = max(0, line - 1 - before), min(len(src), line + after)
    return f"// {f}:{a + 1}-{b}\n" + "\n".join(src[a:b])


_GREP = {}


def word_hits(wt, names):
    """One git grep for all names (cached): [(file, line, text)]."""
    key = (wt, tuple(names))
    if key not in _GREP:
        if not names:
            _GREP[key] = []
        else:
            args = ["grep", "-n", "-w", "-I"]
            for n in names:
                args += ["-e", n]
            out = git(wt, *args, "--", ".")
            rows = []
            for hit in out.splitlines():
                parts = hit.split(":", 2)
                if len(parts) == 3 and parts[1].isdigit():
                    rows.append((parts[0], int(parts[1]), parts[2]))
            _GREP[key] = rows
    return _GREP[key]


def callers(wt, path, lines):
    """Call sites in other files of functions defined in the changed lines."""
    names = defined_names(lines)[:12]
    parts, per_name = [], {}
    for f, ln, text in word_hits(wt, names):
        if f == path:
            continue
        n = next((n for n in names if re.search(rf"\b{re.escape(n)}\b", text)), None)
        if n is None or per_name.get(n, 0) >= 6:
            continue
        per_name[n] = per_name.get(n, 0) + 1
        parts.append(snippet(wt, f, ln, 8, 8))
        if sum(map(len, parts)) > CAP:
            break
    return "\n\n".join(parts)[:CAP]


def callee_bodies(wt, path, lines):
    """Definitions in other files of functions the changed lines call."""
    names = called_names(lines)[:25]
    if not names:
        return ""
    alt = "|".join(re.escape(n) for n in names)
    pat = rf"(fn|function|def)\s+({alt})\b|(const|let)\s+({alt})\s*=|^\s*(async\s+)?({alt})\s*\([^)]*\)\s*[:{{]"
    out = git(wt, "grep", "-n", "-E", "-I", pat, "--", ".")
    parts, seen = [], set()
    for hit in out.splitlines():
        f, ln, text = (hit.split(":", 2) + ["", ""])[:3]
        if f == path or not ln.isdigit():
            continue
        n = next((n for n in names if re.search(rf"\b{re.escape(n)}\b", text)), None)
        if n is None or n in seen:
            continue
        seen.add(n)
        parts.append(snippet(wt, f, int(ln), 2, 40))
        if sum(map(len, parts)) > CAP:
            break
    return "\n\n".join(parts)[:CAP]


def rest_of_diff(patch_text, path):
    keep, cur = [], None
    for l in patch_text.splitlines():
        if l.startswith("diff --git"):
            cur = l.split(" b/")[-1]
        if cur and cur != path:
            keep.append(l)
    return "\n".join(keep)[:CAP]


PR_INTENT = {}


def pr_intent(case):
    """PR title and description (the intent a bot like CodeRabbit sees)."""
    key = (case["repo"], case["pr"])
    if key not in PR_INTENT:
        out = subprocess.run(["gh", "api", f"repos/{case['repo']}/pulls/{case['pr']}", "--jq",
                              '.title + "\n\n" + (.body // "")'], capture_output=True, text=True).stdout
        PR_INTENT[key] = out[:6000]
    return PR_INTENT[key]


def related_tests(wt, path, lines):
    parts = []
    for f, ln, _ in word_hits(wt, defined_names(lines)[:12]):
        if f == path or not re.search(r"(^|/)(tests?|__tests__|spec)(/|$)|\.(test|spec)\.|_test\.", f):
            continue
        parts.append(snippet(wt, f, ln, 10, 15))
        if sum(map(len, parts)) > CAP:
            break
    return "\n\n".join(parts)[:CAP]


def file_hunks(patch_text, path):
    """This file's hunks with the removed lines: the before/after view."""
    keep, cur = [], None
    for l in patch_text.splitlines():
        if l.startswith("diff --git"):
            cur = l.split(" b/")[-1]
        if cur == path:
            keep.append(l)
    return "\n".join(keep)[:CAP]


def random_code(wt, exclude, n_chars, seed):
    """Unrelated code from the same repository, about n_chars long."""
    import random
    files = [f for f in git(wt, "ls-files").splitlines()
             if f.endswith((".ts", ".tsx", ".rs", ".py", ".js")) and f not in exclude]
    random.Random(seed).shuffle(files)
    parts, total = [], 0
    for f in files:
        try:
            t = (Path(wt) / f).read_text(errors="replace")
        except Exception:
            continue
        parts.append(f"// {f}\n{t}")
        total += len(t)
        if total >= n_chars:
            break
    return "\n\n".join(parts)[:n_chars]


def tweak_user(body, extra):
    b = copy.deepcopy(body)
    u = [m for m in b["messages"] if m["role"] == "user"][0]
    u["content"] = u["content"] + "\n\n" + extra
    return b


def add_section(body, tag, text):
    b = copy.deepcopy(body)
    sysm = [m for m in b["messages"] if m["role"] == "system"][0]
    block = (f"<{tag}>\nContext from elsewhere in the repository, for reference only; review "
             f"only the code in <code_to_review>.\n{text}\n</{tag}>\n\n")
    i = sysm["content"].find("<code_to_review>")
    sysm["content"] = sysm["content"][:i] + block + sysm["content"][i:] if i >= 0 else block + sysm["content"]
    return b


def variants(cap, req):
    body = copy.deepcopy(req["body"])
    body["model"] = REVIEWER
    body.pop("cache", None)
    body["cache"] = {"no-cache": True}
    wt, patch = cap["worktree"], Path(cap["patch"]).read_text(errors="replace")
    sysm = [m for m in body["messages"] if m["role"] == "system"][0]["content"]
    path = next((f for f in cap["files"] if f in sysm), cap["files"][0])
    lines = changed_lines(patch, path)
    src = {
        "full_file": (Path(wt) / path).read_text(errors="replace")[:CAP * 2],
        "cross_file_callers": callers(wt, path, lines),
        "callee_definitions": callee_bodies(wt, path, lines),
        "rest_of_pr_diff": rest_of_diff(patch, path),
    }
    v = {"V0_baseline": body}
    hi = copy.deepcopy(body); hi["reasoning_effort"] = "high"; v["V1_effort_high"] = hi
    v["V2_full_file"] = add_section(body, "full_file", src["full_file"])
    v["V3_callers"] = add_section(body, "cross_file_callers", src["cross_file_callers"])
    v["V4_callees"] = add_section(body, "callee_definitions", src["callee_definitions"])
    v["V5_rest_of_pr"] = add_section(body, "rest_of_pr_diff", src["rest_of_pr_diff"])
    all3 = add_section(body, "cross_file_callers", src["cross_file_callers"])
    all3 = add_section(all3, "callee_definitions", src["callee_definitions"])
    v["V6_callers_callees_pr"] = add_section(all3, "rest_of_pr_diff", src["rest_of_pr_diff"])
    # Noise: the baseline three times.
    v["V0_baseline"] = body
    v["V0b_baseline_repeat"] = copy.deepcopy(body)
    v["V0c_baseline_repeat"] = copy.deepcopy(body)
    case = CASES[cap["case"]]
    other = [l[6:] for l in patch.splitlines() if l.startswith("+++ b/")]
    combined = len(src["cross_file_callers"]) + len(src["callee_definitions"]) + len(src["rest_of_pr_diff"])
    # Controls
    v["X1_random_code_length_matched"] = add_section(
        body, "related_code", random_code(wt, set(other), max(combined, 2000), cap["case"]))
    dropped = copy.deepcopy(body)
    sm = [m for m in dropped["messages"] if m["role"] == "system"][0]
    sm["content"] = re.sub(r"<review_context>.*?</review_context>\s*", "", sm["content"], flags=re.S)
    v["X2_drop_existing_context"] = dropped
    v["X3_nudge_there_is_a_bug"] = tweak_user(body, "This code contains at least one real defect. Find it.")
    # Prompt structure
    v["P1_hypothesis_then_verify"] = tweak_user(body, (
        "Before answering, for each suspicious change form a hypothesis, trace the concrete execution "
        "path that would trigger it, and check the code (including any context given) for evidence that "
        "confirms or refutes it. Report only confirmed defects, in the required JSON."))
    # More sources
    v["S1_pr_intent"] = add_section(body, "pull_request_description", pr_intent(case))
    v["S2_related_tests"] = add_section(body, "related_tests", related_tests(wt, path, lines))
    v["S3_before_after_hunks"] = add_section(body, "file_diff_with_removed_lines", file_hunks(patch, path))
    sizes = {k: len(s) for k, s in src.items()}
    sizes["random"] = max(combined, 2000)
    return path, v, sizes


def findings_of(text):
    m = re.search(r"\{.*\}|\[.*\]", text, re.S)
    try:
        j = json.loads(m.group(0)) if m else None
    except Exception:
        j = None
    if j is None:
        return None  # unparseable reply: an error, not "no findings"
    return j.get("findings", j) if isinstance(j, dict) else j


def REASK(previous):
    return chat({"model": JUDGE, "messages": [{"role": "user", "content": ("Here is your previous answer about whether a finding matches a known defect:\n" + previous[:2000] + "\n\nRestate your conclusion as exactly one JSON object and nothing else: " '{"match": true|false, "index": <finding number or null>}')}],
                 "max_tokens": 1024})


def judge(defect, findings):
    if not findings:
        return False
    listing = "\n".join(f"{i}. lines {f.get('line_start')}-{f.get('line_end')}: {f.get('title')} -- "
                        f"{str(f.get('description', ''))[:400]}" for i, f in enumerate(findings[:40]))
    prompt = (f"A code reviewer produced these findings for {defect['path']}:\n{listing}\n\n"
              f"Known defect near line {defect['line']}: {defect['bug']}\n\nDoes any finding identify "
              "this same defect (same root cause; wording may differ)? Answer with JSON only: "
              '{"match": true|false, "index": <finding number or null>}')
    out = chat({"model": JUDGE, "messages": [{"role": "user", "content": prompt}],
                "max_tokens": 1024})
    for attempt in range(3):
        for m in re.finditer(r"\{[^{}]*\}", out):
            try:
                return bool(json.loads(m.group(0))["match"])
            except Exception:
                continue
        # Prose instead of JSON: ask again, strictly; fail loudly if it persists.
        out = REASK(out)
    raise SystemExit(f"FATAL: judge answer not parseable: {out[:200]!r}")


def main():
    jobs = []
    for f in sorted(glob.glob(str(HERE / "captured" / "*.json"))):
        cap = json.load(open(f))
        case = CASES[cap["case"]]
        for req in cap["requests"]:
            path, vs, sizes = variants(cap, req)
            defects = [d for d in case["defects"] if d["path"] == path]
            for name, body in vs.items():
                if ONLY and name.split("_")[0] not in ONLY:
                    continue
                jobs.append((cap["case"], path, name, body, defects, sizes))

    def run(j):
        case, path, name, body, defects, sizes = j
        text = chat(body)
        fs = findings_of(text)
        hits = [judge(d, fs or []) for d in defects]
        return {"case": case, "path": path, "variant": name, "error": fs is None,
                "n_findings": len(fs or []), "defects": [{"bug": d["bug"][:120], "needs_other_files": d["needs_other_files"],
                "difficulty": d["difficulty"], "hit": h} for d, h in zip(defects, hits)], "sizes": sizes}

    with ThreadPoolExecutor(8) as ex:
        res = list(ex.map(run, jobs))
    json.dump(res, open(HERE / f"results-{REVIEWER.replace('/', '_')}.json", "w"), indent=1)
    names = sorted({r["variant"] for r in res})
    print(f"reviewer {REVIEWER}, judge {JUDGE}; errors {sum(r['error'] for r in res)}/{len(res)}")
    print(f"{'variant':26} {'all /39':>8} {'needs_other /23':>16} {'local /16':>10} {'findings':>9}")
    for n in names:
        rs = [r for r in res if r["variant"] == n]
        ds = [d for r in rs for d in r["defects"]]
        oth = [d for d in ds if d["needs_other_files"]]
        loc = [d for d in ds if not d["needs_other_files"]]
        print(f"{n:26} {sum(d['hit'] for d in ds):5}/{len(ds):<3} {sum(d['hit'] for d in oth):10}/{len(oth):<5} "
              f"{sum(d['hit'] for d in loc):6}/{len(loc):<3} {sum(r['n_findings'] for r in rs):9}")


if __name__ == "__main__":
    main()
