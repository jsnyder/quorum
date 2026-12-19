mod support;

use assert_cmd::Command;
use predicates::prelude::*;

/// A private, empty quorum home per test, so the calibrator has no data to
/// load and no test shares state with another.
///
/// Returns the `TempDir` alongside the command: it must outlive the spawned
/// process, so callers bind it (`let (_home, cmd) = quorum();`).
///
/// Issue #23 -- `review_unknown_extension_llm_only_fallback` asserting exit 0
/// on the assumption that no LLM is configured -- was the first symptom of
/// #501. That assumption is enforced by `support::quorum` rather than by this
/// file remembering one `env_remove`.
///
/// #503: these tests previously all shared the fixed path
/// `/tmp/quorum-test-home`, so every spawned process opened the same
/// `.quorum/quorum.db`. That is shared mutable state across concurrently
/// spawned tests, it persisted between runs so a stale database could break a
/// later one, and a fixed path in a world-writable directory is the
/// `predictable-tmp` pattern quorum's own bash rules flag.
fn quorum() -> (tempfile::TempDir, Command) {
    let home = tempfile::tempdir().expect("create per-test quorum home");
    let cmd = support::quorum(home.path());
    (home, cmd)
}

#[test]
fn version_exits_zero() {
    let (_home, mut cmd) = quorum();
    cmd.arg("version")
        .assert()
        .success()
        .stdout(predicate::str::contains("quorum"));
}

#[test]
fn review_clean_file_exits_zero() {
    // When piped (assert_cmd), output is JSON auto-detected
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg("tests/fixtures/rust/clean.rs")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("[]"));
}

#[test]
fn review_complex_file_exits_nonzero() {
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg("--complexity-threshold")
        .arg("10")
        .arg("tests/fixtures/rust/complex.rs")
        .assert()
        .code(predicate::gt(0))
        .stdout(predicate::str::contains("complexity"));
}

/// Complexity is opt-in: without the flag the same file is clean, and the
/// exit code says so. Corpus precision on complexity is flat and low, and it
/// was most of the in-diff noise on every PR review.
#[test]
fn review_complex_file_is_clean_without_the_threshold_flag() {
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg("tests/fixtures/rust/complex.rs")
        .assert()
        .code(0)
        .stdout(predicate::str::contains("complexity").not());
}

#[test]
fn review_insecure_python_finds_eval() {
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg("tests/fixtures/python/insecure.py")
        .assert()
        .code(2) // critical finding = exit 2
        .stdout(predicate::str::contains("eval"));
}

#[test]
fn review_json_flag_outputs_valid_json() {
    let (_home, mut cmd) = quorum();
    let output = cmd
        .arg("review")
        .arg("--json")
        .arg("tests/fixtures/rust/clean.rs")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    // JSON output is a stream containing a `_meta` envelope element plus one
    // element per reviewed file. clean.rs must produce no `findings`.
    let total_findings: usize = parsed
        .iter()
        .filter_map(|el| el.get("findings").and_then(|f| f.as_array()))
        .map(|arr| arr.len())
        .sum();
    assert_eq!(total_findings, 0, "clean.rs produced findings: {stdout}");
}

#[test]
fn review_json_output_no_ansi() {
    let (_home, mut cmd) = quorum();
    let output = cmd
        .arg("review")
        .arg("--json")
        .arg("tests/fixtures/rust/complex.rs")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("\x1b["));
}

#[test]
fn review_nonexistent_file_exits_three() {
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg("nonexistent_file.rs")
        .assert()
        .code(3);
}

#[test]
fn review_unknown_extension_llm_only_fallback() {
    // Unknown extensions use LLM-only review; without LLM configured, returns 0 findings
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("example.go");
    std::fs::write(
        &file,
        "package main\nfunc main() { fmt.Println(\"hello\") }\n",
    )
    .unwrap();
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg(file.to_str().unwrap())
        .assert()
        .code(0);
}

#[test]
fn review_multiple_files() {
    // JSON output when piped; should contain complexity findings
    let (_home, mut cmd) = quorum();
    cmd.arg("review")
        .arg("--complexity-threshold")
        .arg("10")
        .arg("tests/fixtures/rust/clean.rs")
        .arg("tests/fixtures/rust/complex.rs")
        .assert()
        .code(predicate::gt(0))
        .stdout(predicate::str::contains("complexity"));
}

/// #517: the binary must be able to say what it was built from, so a stale
/// install diagnoses itself instead of looking identical to a fresh one.
///
/// Either shape is acceptable -- a git build names its commit, a build from a
/// release tarball says it cannot -- but a bare `quorum <version>` is not,
/// because that is exactly the ambiguity the issue is about.
#[test]
fn version_reports_build_provenance() {
    let (_home, mut cmd) = quorum();
    let assert = cmd.arg("version").assert().success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).expect("utf8 stdout");
    let line = stdout.trim();

    assert!(line.starts_with("quorum "), "unexpected shape: {line:?}");
    assert!(line.contains("built "), "no build date: {line:?}");

    let names_a_commit = line.split(['(', ',']).any(|field| {
        let field = field.trim();
        field.len() == 12 && field.chars().all(|c| c.is_ascii_hexdigit())
    });
    assert!(
        names_a_commit || line.contains("commit unknown"),
        "version line neither names a commit nor admits it cannot: {line:?}"
    );
}

/// #636: `--version` and `-V` print exactly what the `version` subcommand
/// prints, so the flag cannot drift into clap's bare `quorum <version>`.
#[test]
fn version_flag_matches_version_subcommand() {
    let (_home, mut cmd) = quorum();
    let expected = cmd
        .arg("version")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(!expected.is_empty(), "`quorum version` printed nothing");

    for flag in ["--version", "-V"] {
        let (_home, mut cmd) = quorum();
        let assert = cmd.arg(flag).assert().success();
        let out = assert.get_output();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&expected),
            "`quorum {flag}` differs from `quorum version`"
        );
        assert!(out.stderr.is_empty(), "`quorum {flag}` wrote to stderr");
    }
}

/// With `--diff-file`, findings outside the changed lines are hidden by
/// default and the summary line says how many; `--show-out-of-diff` restores
/// them. Corpus precision on out-of-diff findings is 7% against 88% inside,
/// and CI has no feedback corpus to suppress them with.
#[test]
fn diff_file_hides_out_of_diff_findings_unless_asked() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    // Line 2 (`unwrap`) is added by the diff; `untouched` is not in the diff
    // and trips the complexity threshold.
    let mut source = String::from("pub fn changed(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n\n");
    source.push_str("pub fn untouched(n: u32) -> u32 {\n");
    for i in 0..12 {
        source.push_str(&format!(
            "    if n == {i} {{\n        return {i};\n    }}\n"
        ));
    }
    source.push_str("    0\n}\n");
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(&lib, source).unwrap();
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n pub fn changed(x: Option<u32>) -> u32 {\n+    x.unwrap()\n }\n",
    )
    .unwrap();

    let titles = |stdout: &str| -> Vec<String> {
        let parsed: Vec<serde_json::Value> = serde_json::from_str(stdout).unwrap();
        parsed
            .iter()
            .filter_map(|el| el.get("findings").and_then(|f| f.as_array()))
            .flatten()
            .map(|f| f["title"].as_str().unwrap_or("").to_string())
            .collect()
    };

    let (_home, mut cmd) = quorum();
    let output = cmd
        .arg("review")
        .arg("--json")
        .arg("--complexity-threshold")
        .arg("10")
        .arg("--diff-file")
        .arg(&diff)
        .arg(&lib)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let shown = titles(&stdout);
    assert!(
        shown.iter().any(|t| t.contains("unwrap")),
        "the in-diff unwrap finding must survive: {shown:?}\n{stderr}"
    );
    assert!(
        !shown.iter().any(|t| t.contains("cyclomatic")),
        "the out-of-diff complexity finding must be hidden: {shown:?}"
    );
    assert!(
        stderr.contains("outside the diff hidden (run with --show-out-of-diff"),
        "the summary must say findings were hidden:\n{stderr}"
    );

    let (_home, mut cmd) = quorum();
    let output = cmd
        .arg("review")
        .arg("--json")
        .arg("--complexity-threshold")
        .arg("10")
        .arg("--diff-file")
        .arg(&diff)
        .arg("--show-out-of-diff")
        .arg(&lib)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let shown = titles(&stdout);
    assert!(
        shown.iter().any(|t| t.contains("cyclomatic")),
        "--show-out-of-diff must restore the complexity finding: {shown:?}\n{stderr}"
    );
    assert!(
        !stderr.contains("outside the diff hidden"),
        "nothing hidden, nothing to announce:\n{stderr}"
    );
}

/// In a monorepo the diff's paths are relative to the git root, not to the
/// nested project (`sub/Cargo.toml`). Before the fix nothing matched and
/// every finding was hidden as out-of-diff without a word. A reviewed file
/// that really is absent from the diff is named on stderr.
#[test]
fn diff_file_matches_nested_project_paths_and_names_files_not_in_diff() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    let sub = repo.path().join("sub");
    std::fs::create_dir_all(sub.join("src")).unwrap();
    std::fs::write(
        sub.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let lib = sub.join("src/lib.rs");
    std::fs::write(
        &lib,
        "pub fn changed(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n",
    )
    .unwrap();
    let other = sub.join("src/other.rs");
    std::fs::write(
        &other,
        "pub fn f(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n",
    )
    .unwrap();
    let diff = repo.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/sub/src/lib.rs b/sub/src/lib.rs\n--- a/sub/src/lib.rs\n+++ b/sub/src/lib.rs\n@@ -1,2 +1,3 @@\n pub fn changed(x: Option<u32>) -> u32 {\n+    x.unwrap()\n }\n",
    )
    .unwrap();

    let (_home, mut cmd) = quorum();
    let output = cmd
        .arg("review")
        .arg("--json")
        .arg("--diff-file")
        .arg(&diff)
        .arg(&lib)
        .arg(&other)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let lib_titles: Vec<&str> = parsed
        .iter()
        .filter(|el| el["file"].as_str().is_some_and(|f| f.ends_with("lib.rs")))
        .filter_map(|el| el["findings"].as_array())
        .flatten()
        .filter_map(|f| f["title"].as_str())
        .collect();
    assert!(
        lib_titles.iter().any(|t| t.contains("unwrap")),
        "the in-diff unwrap in sub/src/lib.rs must be shown: {lib_titles:?}\n{stderr}"
    );
    let note = stderr
        .lines()
        .find(|l| l.contains("not in the diff"))
        .unwrap_or_else(|| panic!("no not-in-diff note:\n{stderr}"));
    assert!(
        note.contains("other.rs") && !note.contains("lib.rs"),
        "{note}"
    );
}

/// An outside-hunk model finding inside the changed function is shown by
/// default; rule findings outside the hunk stay hidden, in the changed
/// function or not. The `unwrap()` on line 2 is far enough from the hunk to
/// be outside the diff ranges.
#[test]
fn diff_file_rescues_model_findings_inside_the_changed_function() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let mut source = String::from(
        "pub fn changed(x: Option<u32>, y: Option<u32>) -> u32 {\n    let a = x.unwrap();\n",
    );
    for i in 0..12 {
        source.push_str(&format!("    let _pad{i} = {i};\n"));
    }
    source.push_str("    let b = y.map(|v| v + 1).unwrap_or(0);\n    a + b\n}\n\n");
    source.push_str("pub fn untouched(p: *const u32) -> u32 {\n    unsafe { *p }\n}\n");
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(&lib, source).unwrap();
    // The diff touches only the `let b` line, deep in `changed`.
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -15,1 +15,1 @@\n-    let b = y.map(|v| v + 1).unwrap_or(1);\n+    let b = y.map(|v| v + 1).unwrap_or(0);\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    // The cassette's model finding is on line 2: inside `changed`, outside the hunk.
    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff)
            .arg(&lib)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let files: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let shown: Vec<(u64, String)> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .map(|f| {
            (
                f["line_start"].as_u64().unwrap(),
                f["source"].as_str().unwrap_or("llm").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [(2, "llm".to_owned())],
        "only the model finding in the changed function is shown:\n{stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("2 outside the diff hidden"),
        "the rule findings (unwrap in `changed`, unsafe in `untouched`) are hidden:\n{stderr}"
    );
}

/// A hidden finding is recorded with the review, so a verdict recorded
/// against it later resolves to its finding id instead of dangling.
#[test]
fn hidden_finding_can_still_receive_a_linked_verdict() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let mut source = String::from("pub fn changed(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n\n");
    source.push_str("pub fn untouched(p: *const u32) -> u32 {\n    unsafe { *p }\n}\n");
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(&lib, source).unwrap();
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n pub fn changed(x: Option<u32>) -> u32 {\n+    x.unwrap()\n }\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .arg("review")
        .arg("--json")
        .arg("--diff-file")
        .arg(&diff)
        .arg(&lib)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1 outside the diff hidden"),
        "precondition: the `untouched` unwrap is hidden:\n{stderr}"
    );
    // Record a verdict on the hidden finding by title; it must link.
    let fb = support::quorum(home.path())
        .arg("feedback")
        .arg("--file")
        .arg(&lib)
        .arg("--finding")
        .arg("Use of `unsafe` block")
        .arg("--verdict")
        .arg("tp")
        .arg("--in-diff")
        .arg("false")
        .arg("--reason")
        .arg("hidden but real")
        .output()
        .unwrap();
    let fb_out = String::from_utf8_lossy(&fb.stdout);
    let linked: serde_json::Value = serde_json::from_str(fb_out.trim()).expect("feedback json");
    let linked_id = linked["linked"]
        .as_str()
        .unwrap_or_else(|| panic!("the verdict must resolve to a recorded finding id:\n{fb_out}"));
    // And to the hidden one, not to the visible unwrap finding by fuzzy title.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let files: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let visible_ids: Vec<&str> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(!visible_ids.is_empty(), "{stdout}");
    assert!(
        !visible_ids.contains(&linked_id),
        "linked to a visible finding {linked_id}, not the hidden one"
    );
}

/// A project suppression rule applies to hidden findings too: a suppressed
/// hidden finding is not recorded, so it cannot be linked or fed to the
/// calibrator for a rule the project never wants to see.
#[test]
fn suppressed_hidden_finding_is_not_recorded() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join(".quorum")).unwrap();
    std::fs::write(
        proj.path().join(".quorum").join("suppress.toml"),
        "[[suppress]]\npattern = \"unsafe\"\nreason = \"raw pointer access is reviewed by hand\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let mut source = String::from("pub fn changed(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n\n");
    source.push_str("pub fn untouched(p: *const u32) -> u32 {\n    unsafe { *p }\n}\n");
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(&lib, source).unwrap();
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n pub fn changed(x: Option<u32>) -> u32 {\n+    x.unwrap()\n }\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .arg("review")
        .arg("--json")
        .arg("--diff-file")
        .arg(&diff)
        .arg(&lib)
        .output()
        .unwrap();
    assert!(
        out.status.success() || out.status.code() == Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let fb = support::quorum(home.path())
        .arg("feedback")
        .arg("--file")
        .arg(&lib)
        .arg("--finding")
        .arg("Use of `unsafe` block")
        .arg("--verdict")
        .arg("tp")
        .arg("--in-diff")
        .arg("false")
        .arg("--reason")
        .arg("hidden and suppressed")
        .output()
        .unwrap();
    let fb_out = String::from_utf8_lossy(&fb.stdout);
    let v: serde_json::Value = serde_json::from_str(fb_out.trim()).expect("feedback json");
    assert!(
        v.get("linked").is_none_or(|l| l.is_null()),
        "a suppressed hidden finding must not be recorded, yet the verdict linked:\n{fb_out}"
    );
}

/// A verdict recorded with only `--file`, `--finding`, `--verdict` and
/// `--reason` is attributed to what produced the finding: the review's model,
/// the axis, its version and manifest, `in_diff`, and the category. Before,
/// 86% of the corpus had no model and no row had a skill.
#[test]
fn feedback_is_attributed_from_the_recorded_review() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(
        &lib,
        "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,3 @@\n pub fn changed(text: &str) -> i32 {\n-    text.parse::<i32>().unwrap_or(0)\n+    text.parse::<i32>().unwrap()\n }\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness")
            .arg("--diff-file")
            .arg(&diff)
            .arg(&lib)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("unwrap() on a fallible parse can panic"),
        "{stdout}"
    );

    let fb = support::quorum(home.path())
        .arg("feedback")
        .arg("--file")
        .arg(&lib)
        .arg("--finding")
        .arg("unwrap() on a fallible parse can panic")
        .arg("--verdict")
        .arg("tp")
        .arg("--reason")
        .arg("real")
        .output()
        .unwrap();
    assert!(
        fb.status.success(),
        "{}",
        String::from_utf8_lossy(&fb.stderr)
    );
    let store =
        std::fs::read_to_string(home.path().join(".quorum").join("feedback.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(store.lines().last().unwrap()).unwrap();
    assert_eq!(row["model"], "gpt-6.1-terra", "{row}");
    assert_eq!(row["skill_name"], "correctness", "{row}");
    assert!(
        row["skill_version"].is_string() && row["manifest_sha256"].is_string(),
        "{row}"
    );
    assert_eq!(row["in_diff"], true, "{row}");
    assert_eq!(row["finding_category"], "correctness", "{row}");
    assert!(row["finding_id"].is_string(), "{row}");

    // An explicit blank category stays blank (#499): the flag's presence
    // decides, not its content, so a placeholder is never laundered in.
    let fb = support::quorum(home.path())
        .arg("feedback")
        .arg("--file")
        .arg(&lib)
        .arg("--finding")
        .arg("unwrap() on a fallible parse can panic")
        .arg("--verdict")
        .arg("tp")
        .arg("--category")
        .arg("   ")
        .arg("--reason")
        .arg("real, category deliberately blank")
        .output()
        .unwrap();
    assert!(fb.status.success());
    let store =
        std::fs::read_to_string(home.path().join(".quorum").join("feedback.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(store.lines().last().unwrap()).unwrap();
    assert_eq!(row["finding_category"], "", "blank must stay blank: {row}");
}

/// A verdict on a rule finding inherits no model and no category: the
/// review's configured model never saw it, and its category is a folded
/// placeholder, not a stated one (#499).
#[test]
fn feedback_on_a_rule_finding_inherits_no_model_or_category() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(
        &lib,
        "pub fn changed(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .arg("review")
        .arg("--json")
        .arg(&lib)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("unwrap()"));
    let fb = support::quorum(home.path())
        .arg("feedback")
        .arg("--file")
        .arg(&lib)
        .arg("--finding")
        .arg("Use of `.unwrap()` may panic at runtime")
        .arg("--verdict")
        .arg("fp")
        .arg("--fp-kind")
        .arg("pattern-overgeneralization")
        .arg("--reason")
        .arg("guarded")
        .output()
        .unwrap();
    assert!(
        fb.status.success(),
        "{}",
        String::from_utf8_lossy(&fb.stderr)
    );
    let store =
        std::fs::read_to_string(home.path().join(".quorum").join("feedback.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(store.lines().last().unwrap()).unwrap();
    assert!(row["finding_id"].is_string(), "linked: {row}");
    assert!(
        row["rule_id"].as_str().unwrap_or("").contains("unwrap"),
        "{row}"
    );
    assert!(
        row["model"].is_null(),
        "no model produced a rule finding: {row}"
    );
    assert_eq!(
        row["finding_category"], "",
        "a folded category is not a stated one: {row}"
    );
}

/// #631: named selections at the wire, one call per axis, and the
/// `test_files_only` gate: `testing-antipatterns` gets no call for a file
/// with no test code, so a plain review of such a file is still two calls.
#[test]
fn named_axis_selections_expand_at_the_wire() {
    let proj = tempfile::tempdir().unwrap();
    let plain = proj.path().join("lib.rs");
    std::fs::write(
        &plain,
        "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let with_tests = proj.path().join("with_tests.rs");
    std::fs::write(
        &with_tests,
        "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert_eq!(super::changed(\"1\"), 1);\n    }\n}\n",
    )
    .unwrap();
    let cases: [(&std::path::Path, Option<&str>, usize); 5] = [
        (&plain, None, 2),
        (&with_tests, None, 3),
        (&with_tests, Some("default"), 3),
        (&with_tests, Some("audit"), 6),
        (&with_tests, Some("default,performance"), 4),
    ];
    for (file, selection, calls) in cases {
        let home = tempfile::tempdir().unwrap();
        let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
            cmd.arg("review").arg("--json").arg("--skip-context7");
            if let Some(sel) = selection {
                cmd.arg("--axes").arg(sel);
            }
            cmd.arg(file).output().unwrap()
        });
        assert!(
            out.status.code().is_some_and(|c| c < 3),
            "{file:?} --axes {selection:?} was rejected: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            sent.len(),
            calls,
            "{} --axes {selection:?}: one call per applicable axis expected",
            file.file_name().unwrap().to_string_lossy()
        );
    }
}

/// The shipped `testing-antipatterns` manifest, and the same without
/// `test_files_only` (a copy from before #631).
fn shipped_and_stale_testing_manifest() -> (String, String) {
    let shipped = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/testing-antipatterns.toml"),
    )
    .unwrap();
    assert!(
        shipped.contains("\ntest_files_only = true\n"),
        "the stale copy models one from before the gate; the shipped manifest must have it"
    );
    let stale = shipped.replace("\ntest_files_only = true\n", "\n");
    (shipped, stale)
}

/// Placing the binary twice in one directory must be refused, never a copy
/// over the first placement: that is a hard link to the built binary, so
/// the copy truncates the build itself. A stand-in file plays the binary.
#[test]
fn placing_the_binary_twice_in_one_dir_leaves_the_build_intact() {
    let build = tempfile::tempdir().unwrap();
    let built = build.path().join("quorum");
    std::fs::write(&built, "the build").unwrap();
    let dir = tempfile::tempdir().unwrap();
    support::place_binary(&built, dir.path());
    let again = std::panic::catch_unwind(|| support::place_binary(&built, dir.path()));
    assert_eq!(std::fs::read_to_string(&built).unwrap(), "the build");
    assert!(again.is_err(), "a second placement must be refused");
}

/// Review a plain (non-test) file off the cassette with `manifest` written
/// to `skills/testing-antipatterns.toml` beside the binary (`beside_binary`)
/// or in `$QUORUM_HOME/skills`. Returns the output, the requests sent and
/// the manifest's path.
fn review_with_testing_manifest(
    manifest: &str,
    beside_binary: bool,
) -> (std::process::Output, Vec<serde_json::Value>, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("skills")).unwrap();
    let path = dir.path().join("skills/testing-antipatterns.toml");
    std::fs::write(&path, manifest).unwrap();
    let proj = tempfile::tempdir().unwrap();
    let plain = proj.path().join("lib.rs");
    std::fs::write(
        &plain,
        "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let base = if beside_binary {
        support::quorum_relocated(home.path(), dir.path())
    } else {
        support::quorum_with_separate_quorum_home(home.path(), dir.path())
    };
    let (out, sent) = support::with_cassette_on(base, 200, "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg(&plain)
            .output()
            .unwrap()
    });
    (out, sent, path.display().to_string())
}

/// The binary also loads `skills/*.toml` from its own directory, and a file
/// there used to replace the built-in axis of the same name without a word.
/// `target/release/skills/` still held the June 10 manifests, from before
/// #631 added `test_files_only`, so an eval/real run of main 8129322 sent
/// `testing-antipatterns` to all 222 files where v0.36.0 sent it to 63
/// (correctness and security ran their June prompts too). A copy that differs
/// from the built-in manifest must stop the run, naming the file, before any
/// call is made (#780).
#[test]
fn a_stale_manifest_next_to_the_binary_cannot_replace_a_built_in_axis() {
    let (_, stale) = shipped_and_stale_testing_manifest();
    let (out, sent, path) = review_with_testing_manifest(&stale, true);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        sent.len(),
        0,
        "a stale manifest beside the binary must not reach the model ({} calls); stderr: {stderr}",
        sent.len()
    );
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(
        stderr.contains(&path) && stderr.contains("built-in"),
        "the error must name the file and what it would replace: {stderr}"
    );
}

/// The other half: a copy identical to the built-in manifest changes
/// nothing, so a directory beside an installed binary that matches the
/// build still reviews, and the gate still holds (two calls, not three).
#[test]
fn an_identical_manifest_next_to_the_binary_is_accepted() {
    let (shipped, _) = shipped_and_stale_testing_manifest();
    let (out, sent, _) = review_with_testing_manifest(&shipped, true);
    assert!(
        out.status.code().is_some_and(|c| c < 3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(sent.len(), 2, "correctness and security only");
}

/// #782: axis names are matched case-insensitively, so a stale copy renamed
/// `Testing-Antipatterns` beside the binary loaded next to the built-in,
/// sorted first and was selected in its place. It is the same axis, so it
/// must stop the run like any other differing copy.
#[test]
fn a_case_variant_beside_the_binary_cannot_replace_a_built_in_axis() {
    let (_, stale) = shipped_and_stale_testing_manifest();
    let renamed = stale.replacen(
        "name = \"testing-antipatterns\"",
        "name = \"Testing-Antipatterns\"",
        1,
    );
    assert_ne!(renamed, stale, "the fixture must rename the skill");
    let (out, sent, path) = review_with_testing_manifest(&renamed, true);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 0, "no call may be made; stderr: {stderr}");
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(
        stderr.contains(&path),
        "the error must name the file: {stderr}"
    );
}

/// #780: a user override in `$QUORUM_HOME/skills` that does not parse used
/// to be skipped with a hidden warning, so the built-in ran in its place.
/// It must stop the run, naming the file, before any call.
#[test]
fn a_broken_user_override_stops_the_review() {
    let (out, sent, path) =
        review_with_testing_manifest("name = \"testing-antipatterns\"\nversion = [", false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 0, "no call may be made; stderr: {stderr}");
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
    assert!(
        stderr.contains(&path),
        "the error must name the file: {stderr}"
    );
}

/// #639: `--deep --diff-file` went straight from the agent loop to output,
/// never stamping `in_diff` or hiding what fell outside the diff. The
/// cassette's finding is on line 2, inside `untouched`; the diff changes
/// `changed`, so the finding must be hidden and counted.
#[test]
fn deep_review_hides_findings_outside_the_diff() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(
        &lib,
        "pub fn untouched(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n\npub fn changed(v: Option<u32>) -> u32 {\n    v.unwrap_or(0)\n}\n",
    )
    .unwrap();
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -6,1 +6,1 @@\n-    v.unwrap_or(1)\n+    v.unwrap_or(0)\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "deep_unwrap_candidates", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--deep")
            .arg("--diff-file")
            .arg(&diff)
            .arg(&lib)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // JSON omits a file with nothing shown, so presence of the file result is
    // pinned by `deep_review_json_output_carries_its_findings`; here the
    // hidden count on stderr is what proves the finding was seen.
    let files: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let shown: Vec<&serde_json::Value> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .collect();
    assert!(
        shown.is_empty(),
        "a deep finding outside the diff was shown:\n{stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("1 outside the diff hidden"),
        "the hidden finding is not counted:\n{stderr}"
    );

    // And the toggle restores it on the deep path too.
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "deep_unwrap_candidates", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--deep")
            .arg("--diff-file")
            .arg(&diff)
            .arg("--show-out-of-diff")
            .arg(&lib)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("unwrap() on a fallible parse can panic"),
        "--show-out-of-diff did not restore the deep finding:\n{stdout}"
    );
}

/// The single-file (sequential) path dropped project suppressions from the
/// summary count while the parallel path counted them; one helper now
/// settles a file's findings on every path (#639).
#[test]
fn sequential_review_counts_project_suppressions_in_the_summary() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    std::fs::create_dir_all(proj.path().join(".quorum")).unwrap();
    std::fs::write(
        proj.path().join(".quorum").join("suppress.toml"),
        "[[suppress]]\npattern = \"unsafe\"\nreason = \"raw pointer access is reviewed by hand\"\n",
    )
    .unwrap();
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(
        &lib,
        "pub fn read(p: *const u32) -> u32 {\n    unsafe { *p }\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .arg("review")
        .arg("--json")
        .arg("--parallel")
        .arg("1")
        .arg(&lib)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1 suppressed"),
        "sequential path does not count the project suppression:\n{stderr}"
    );
}

/// Before #639 the single-file deep path never produced a file result, so
/// `--deep --json` printed `[]` while stderr counted a finding.
#[test]
fn deep_review_json_output_carries_its_findings() {
    let proj = tempfile::tempdir().unwrap();
    let lib = proj.path().join("lib.rs");
    std::fs::write(
        &lib,
        "pub fn parse(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "deep_unwrap_candidates", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--deep")
            .arg(&lib)
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let files: serde_json::Value = serde_json::from_str(&stdout).expect("json output");
    let titles: Vec<&str> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter_map(|f| f["title"].as_str())
        .collect();
    assert_eq!(
        titles,
        ["unwrap() on a fallible parse can panic"],
        "deep findings missing from JSON output:\n{stdout}"
    );
}
