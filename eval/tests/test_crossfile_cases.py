"""eval/crossfile: cases.json is what make_cases.py builds from kept.jsonl, and
every case carries the fields eval/real/run_cases.py reads plus the cross-file
labels. Offline: no clone, no network."""

import importlib.util
import json
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent / "crossfile"
spec = importlib.util.spec_from_file_location("crossfile_make_cases", HERE / "make_cases.py")
assert spec is not None and spec.loader is not None
make_cases = importlib.util.module_from_spec(spec)
spec.loader.exec_module(make_cases)

CASES = json.loads((HERE / "cases.json").read_text())


def test_cases_json_is_built_from_kept_jsonl():
    assert make_cases.build() == CASES


def test_every_case_has_what_the_runner_reads():
    assert CASES
    for case in CASES:
        assert {"id", "repo", "pr", "commit", "base", "defects"} <= set(case)
        assert len(case["commit"]) == 40 and len(case["base"]) == 40
        for d in case["defects"]:
            assert isinstance(d["path"], str) and d["start_line"] <= d["line"]
            assert d["url"].startswith("https://github.com/" + case["repo"])


def test_every_defect_names_code_outside_its_own_file():
    for case in CASES:
        for d in case["defects"]:
            assert d["shape"] in make_cases.SHAPES
            assert d["needs"] and all(n["path"] != d["path"] for n in d["needs"])
            assert d["evidence"]["how"] and d["why_not_visible"]


def test_screening_log_covers_every_candidate_and_matches_the_kept_set():
    n = len((HERE / "candidates.jsonl").read_text().splitlines())
    rows = [l.split("\t") for l in (HERE / "screened.tsv").read_text().splitlines()[1:]]
    assert [int(r[0]) for r in rows] == list(range(n))
    kept = {f"fix:{r[0]}" for r in rows if r[1] == "keep"}
    from_fixes = {l["cand"] for l in map(json.loads, (HERE / "kept.jsonl").read_text().splitlines())
                  if l["cand"].startswith("fix:")}
    assert kept == from_fixes
