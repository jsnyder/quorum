#!/usr/bin/env python3
"""Group kept.jsonl (one judged defect per line) into cases.json: one case per (repo, pr, reviewed commit).

The case fields are the ones eval/real/run_cases.py reads (id, repo, pr, commit,
base, defects[].path/start_line/line/url); the rest (needs, shape, evidence,
why_not_visible, ...) is carried through for judging and is ignored by the runner.
"""
import json
from pathlib import Path

HERE = Path(__file__).parent
SHAPES = {"callee-contract", "caller-not-updated", "sibling-invariant", "shadowed-definition", "other"}
DEFECT = ("path", "start_line", "line", "url", "title", "bug", "shape", "needs", "evidence", "why_not_visible",
          "anchored_at_cause", "source", "language", "confidence")


def build():
    cases = {}
    for n, l in enumerate((HERE / "kept.jsonl").read_text().splitlines(), 1):
        d = json.loads(l)
        assert d["shape"] in SHAPES, (n, d["shape"])
        assert d["needs"] and all(set(x) == {"path", "symbol", "why"} for x in d["needs"]), n
        assert set(d["evidence"]) == {"url", "how"} and d["start_line"] <= d["line"], n
        d["url"] = d["evidence"]["url"]
        k = (d["repo"], d["pr"], d["commit"])
        c = cases.setdefault(k, {"id": f"{d['repo'].split('/')[1]}-{d['pr']}-{d['commit'][:7]}", "repo": d["repo"],
                                 "pr": d["pr"], "commit": d["commit"], "base": d["base"], "defects": []})
        assert c["base"] == d["base"], n
        c["defects"].append({f: d[f] for f in DEFECT})
    return list(cases.values())


def main():
    cs = build()
    (HERE / "cases.json").write_text(json.dumps(cs, indent=1) + "\n")
    print(len(cs), "cases,", sum(len(c["defects"]) for c in cs), "defects")


if __name__ == "__main__":
    main()
