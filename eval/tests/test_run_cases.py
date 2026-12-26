"""eval/real/run_cases.py: a review whose model calls failed is an errored
case, not a completed one (#761).

Three fable runs on 2026-12-09 had 311, 120 and 423 of 507 axis calls fail.
The harness read stdout only, saw normal JSON, and scored 17 of 29 cases as
completed reviews when they were effectively AST-only.
"""

import importlib.util
import json
import subprocess
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("run_cases", HERE / "real" / "run_cases.py")
assert spec is not None and spec.loader is not None
run_cases = importlib.util.module_from_spec(spec)
spec.loader.exec_module(run_cases)

WT = Path("/work/case")
CASE = {
    "id": "o/r#1@abc",
    "defects": [{"path": "src/a.rs", "start_line": 10, "line": 12, "url": "u1"}],
}
STDOUT = '[{"file": "src/a.rs", "findings": [{"line_start": 11, "line_end": 11, "title": "bug", "in_diff": true}]}]'
FAILED_STDERR = (
    "Warning: correctness/m reviewer call failed: API Error (400): Budget has been exceeded!\n"
    + "x" * 2000
    + "\nError: 2 of 3 skill axes failed on src/a.rs: correctness/m (provider_budget)\n"
    "Reviewed 1 file(s) in 1.0s using m: 1 finding(s), 2 of 3 skill axes failed (review incomplete)\n"
)


def proc(code, stdout=STDOUT, stderr=""):
    return subprocess.CompletedProcess(args=["quorum"], returncode=code, stdout=stdout, stderr=stderr)


def test_completed_review_is_scored_and_records_its_exit_code():
    r = run_cases.result_from_run(CASE, WT, proc(1), "audit")
    assert "error" not in r
    assert r["returncode"] == 1
    assert [h["hit"] for h in r["hits"]] == [True]


def test_exit_3_is_an_errored_case_with_the_full_stderr():
    r = run_cases.result_from_run(CASE, WT, proc(3, stderr=FAILED_STDERR), "audit")
    assert r["returncode"] == 3
    assert r["error"]
    # Full stderr, not a tail: the provider's message is near the top.
    assert r["stderr"] == FAILED_STDERR
    assert "Budget has been exceeded" in r["stderr"]


def test_a_skill_axes_failed_line_is_an_error_whatever_the_exit_code():
    # An older binary floored failed axes at exit 1.
    r = run_cases.result_from_run(CASE, WT, proc(1, stderr=FAILED_STDERR), "audit")
    assert r["error"]
    assert r["stderr"] == FAILED_STDERR


def test_a_review_that_times_out_is_an_errored_case(monkeypatch, tmp_path):
    # Raised inside the thread pool, it used to abort the whole run.
    monkeypatch.setattr(run_cases, "prepare", lambda case: (tmp_path, tmp_path / "p.patch", ["src/a.rs"]))

    def timeout(cmd, **kw):
        raise subprocess.TimeoutExpired(cmd, kw.get("timeout"), output=b"", stderr=b"Budget has been exceeded!\n")

    monkeypatch.setattr(run_cases.subprocess, "run", timeout)
    r = run_cases.review(CASE, "m", "quorum")
    assert r["returncode"] is None
    assert "timed out" in r["error"]
    assert "Budget has been exceeded!" in r["stderr"]
    assert r["hits"] == [] and r["findings"] == 0


def test_summary_names_errored_cases_and_scores_only_completed_ones():
    ok = run_cases.result_from_run(CASE, WT, proc(1), "audit")
    bad = run_cases.result_from_run(dict(CASE, id="o/r#2@def"), WT, proc(3, stderr=FAILED_STDERR), "audit")
    text = run_cases.summary("m", [ok, bad])
    assert "1/1 defects position-matched" in text, text
    assert "1 errored case" in text, text
    assert "o/r#2@def" in text, text
    assert "skill axes failed" in text, text


def test_a_forwarded_argument_is_not_read_as_a_runner_option():
    """quorum on #806: `--quorum-arg --jobs` made the runner read `--jobs`."""
    opts = run_cases.parse_args(["cases.json", "--quorum-arg", "--jobs", "--quorum-arg", "7",
                                 "--model", "m", "--jobs", "2", "--quorum-arg", "--model"])
    assert opts == {"cases": "cases.json", "model": "m", "quorum": "quorum", "jobs": 2,
                    "extra": ["--jobs", "7", "--model"], "calibrator_model": None}


def test_each_recorded_finding_keeps_the_model_confidence():
    # #882: --deep's verify turn caps an unconfirmed finding at 0.5, so the
    # stated confidence is what splits confirmed from unconfirmed in a run.
    stdout = ('[{"file": "src/a.rs", "findings": ['
              '{"line_start": 11, "line_end": 11, "title": "confirmed", "llm_confidence": 0.9},'
              '{"line_start": 30, "line_end": 30, "title": "rule"}]}]')
    r = run_cases.result_from_run(CASE, WT, proc(1, stdout=stdout), "audit")
    assert [(f["title"], f["llm_confidence"]) for f in r["all"]] == [("confirmed", 0.9), ("rule", None)]


def test_each_recorded_finding_keeps_its_description_and_verdict():
    # Codex on #884: judging a hit needs the description, and a --deep run
    # splits into confirmed and unconfirmed findings (the title label, or the
    # verify turn's reasoning prefix).
    stdout = ('[{"file": "src/a.rs", "findings": ['
              '{"line_start": 11, "line_end": 11, "title": "Unconfirmed: race", "description": "d1",'
              ' "reasoning": "unconfirmed: callers not seen", "llm_confidence": 0.5},'
              '{"line_start": 12, "line_end": 12, "title": "panic", "description": "d2",'
              ' "reasoning": "confirmed: line 12 unwraps", "llm_confidence": 0.9},'
              '{"line_start": 30, "line_end": 30, "title": "rule", "description": "d3"}]}]')
    r = run_cases.result_from_run(
        CASE, WT, proc(1, stdout=stdout, stderr="Deep candidates: src/a.rs: candidates 2; ..."), "audit")
    assert [(f["description"], f["verdict"]) for f in r["all"]] == [
        ("d1", "unconfirmed"), ("d2", "confirmed"), ("d3", None)]


def test_an_unanswered_finding_is_not_recorded_as_unconfirmed():
    # #902: a candidate the verify turn skipped is kept with the same
    # "Unconfirmed: " title label, so only the `verify_verdict` field tells
    # it from one the model ruled unconfirmed.
    stdout = ('[{"file": "src/a.rs", "findings": ['
              '{"line_start": 11, "line_end": 11, "title": "Unconfirmed: race", "description": "d1",'
              ' "reasoning": "unanswered: the verify turn gave no verdict for this candidate",'
              ' "verify_verdict": "unanswered"},'
              '{"line_start": 12, "line_end": 12, "title": "Unconfirmed: leak", "description": "d2",'
              ' "reasoning": "unconfirmed: callers not seen", "verify_verdict": "unconfirmed"}]}]')
    r = run_cases.result_from_run(
        CASE, WT, proc(1, stdout=stdout, stderr="Deep candidates: src/a.rs: candidates 2; ..."), "audit")
    assert [f["verdict"] for f in r["all"]] == ["unanswered", "unconfirmed"]


def test_summary_reports_completion_and_a_conservative_recall():
    # Codex on #884: recall over completed cases alone flatters a run whose
    # failures fell on hard cases, so the summary also counts an errored
    # case's defects as misses.
    ok = run_cases.result_from_run(CASE, WT, proc(1), "audit")
    two = dict(CASE, id="o/r#2@def", defects=CASE["defects"] * 2)
    bad = run_cases.result_from_run(two, WT, proc(3, stderr=FAILED_STDERR), "audit")
    text = run_cases.summary("m", [ok, bad])
    assert "1 of 2 case(s) completed (50%)" in text, text
    assert "conservative recall 1/3 (errored cases' defects counted as misses)" in text, text


def test_a_run_without_verify_turns_records_no_verdicts():
    # quorum on #884: a single-pass (or standard) finding whose prose happens
    # to start with "confirmed:" went through no verify turn. Only a run whose
    # stderr shows the candidates turn ("Deep candidates:") has verdicts.
    stdout = ('[{"file": "src/a.rs", "findings": ['
              '{"line_start": 11, "line_end": 11, "title": "Unconfirmed: x", "reasoning": "confirmed: y"}]}]')
    single = run_cases.result_from_run(CASE, WT, proc(1, stdout=stdout), "audit")
    assert [f["verdict"] for f in single["all"]] == [None]
    deep = run_cases.result_from_run(
        CASE, WT, proc(1, stdout=stdout, stderr="Deep candidates: src/a.rs: candidates 1; ..."), "audit")
    assert [f["verdict"] for f in deep["all"]] == ["unconfirmed"]


# --- #972: a run can use a deployed calibrator model ---


def fake_review(monkeypatch, tmp_path, traces=()):
    """`review` with git and quorum replaced; returns what quorum was given."""
    seen = {}
    monkeypatch.setattr(run_cases, "prepare", lambda case: (tmp_path, tmp_path / "p.patch", ["src/a.rs"]))

    def run(cmd, **kw):
        state = Path(kw["env"]["QUORUM_HOME"])
        model = state / "calibrator_model.toml"
        seen["model"] = model.read_text() if model.exists() else None
        if traces:
            state.mkdir(parents=True, exist_ok=True)
            (state / "calibrator_traces.jsonl").write_text("\n".join(json.dumps(t) for t in traces) + "\n")
        return proc(1)

    monkeypatch.setattr(run_cases.subprocess, "run", run)
    return seen


def test_a_run_without_a_calibrator_model_gives_quorum_none(monkeypatch, tmp_path):
    seen = fake_review(monkeypatch, tmp_path)
    r = run_cases.review(CASE, "m", "quorum")
    assert seen["model"] is None
    assert "calibrator_removed" not in r


def test_a_named_calibrator_model_reaches_quorum_and_its_removals_are_recorded(monkeypatch, tmp_path):
    model = tmp_path / "model.toml"
    model.write_text("deployed = true\n")
    seen = fake_review(monkeypatch, tmp_path, traces=[
        {"finding_title": "race on reload", "file_path": "src/a.rs", "action": "disputed", "real_p": 0.4},
        {"finding_title": "bug", "file_path": "src/a.rs", "action": None, "real_p": 0.9},
    ])
    r = run_cases.review(CASE, "m", "quorum", calibrator_model=model.read_bytes())
    assert seen["model"] == "deployed = true\n"
    assert model.read_text() == "deployed = true\n"
    assert r["calibrator_removed"] == [{"file": "src/a.rs", "title": "race on reload", "real_p": 0.4}]


def test_a_missing_calibrator_model_stops_the_run_before_any_review(monkeypatch, tmp_path):
    cases = tmp_path / "cases.json"
    cases.write_text(json.dumps([CASE]))
    monkeypatch.setattr(run_cases, "prepare", lambda case: pytest.fail("a case was prepared"))
    monkeypatch.setattr(run_cases.sys, "argv", ["run_cases.py", str(cases), "--model", "m",
                                                "--calibrator-model", str(tmp_path / "nope.toml")])
    with pytest.raises(SystemExit) as e:
        run_cases.main()
    assert "nope.toml" in str(e.value)


def test_the_results_name_the_calibrator_model_by_hash(monkeypatch, tmp_path, capsys):
    cases = tmp_path / "cases.json"
    cases.write_text(json.dumps([CASE]))
    model = tmp_path / "model.toml"
    model.write_text("deployed = true\n")
    fake_review(monkeypatch, tmp_path)
    monkeypatch.delenv("QUORUM_DISABLE_CALIBRATOR", raising=False)
    monkeypatch.setattr(run_cases, "WORK", tmp_path / "work")
    monkeypatch.setattr(run_cases.sys, "argv", ["run_cases.py", str(cases), "--model", "m",
                                                "--calibrator-model", str(model)])
    run_cases.main()
    out = json.loads(capsys.readouterr().out)
    # printf 'deployed = true\n' | shasum -a 256
    assert out["calibrator_model_sha256"] == "b6dad9c9de8649326b41b4738a1715b226c496c1dd1212ab7792686ab28c2a1e"


def test_a_calibrator_model_with_the_calibrator_off_stops_the_run(monkeypatch, tmp_path):
    cases = tmp_path / "cases.json"
    cases.write_text(json.dumps([CASE]))
    model = tmp_path / "model.toml"
    model.write_text("deployed = true\n")
    monkeypatch.setenv("QUORUM_DISABLE_CALIBRATOR", "1")
    monkeypatch.setattr(run_cases, "prepare", lambda case: pytest.fail("a case was prepared"))
    monkeypatch.setattr(run_cases.sys, "argv", ["run_cases.py", str(cases), "--model", "m",
                                                "--calibrator-model", str(model)])
    with pytest.raises(SystemExit) as e:
        run_cases.main()
    assert "QUORUM_DISABLE_CALIBRATOR" in str(e.value)


def test_a_malformed_trace_makes_one_errored_case_not_a_lost_run(monkeypatch, tmp_path):
    # First a record without its title, then a line cut short.
    fake_review(monkeypatch, tmp_path, traces=[{"no": "title", "action": "disputed"}])
    r = run_cases.review(CASE, "m", "quorum", calibrator_model=b"")
    assert "calibrator traces" in r["error"]
    for line in ('{"cut": ', "null"):
        monkeypatch.setattr(run_cases.json, "dumps", lambda t: line)
        assert "calibrator traces" in run_cases.review(CASE, "m", "quorum", calibrator_model=b"")["error"]
    assert "errored o/r#1@abc" in run_cases.summary("m", [r])
