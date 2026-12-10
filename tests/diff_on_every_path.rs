//! #767: every prompt that reviews or judges code under `--diff-file` says
//! what changed. The axes got the diff view in #762 (`tests/diff_first_input.rs`);
//! the paths that bypass them -- `--ensemble`, `--deep`, `--mode plan|docs`,
//! the judge -- used the diff only to scope hydration, so the model saw the
//! file and never the edit. Pinned at the wire: the request body each path
//! sends must carry the file's hunks (or the new-file note), and a path that
//! deliberately sends no diff must say so.

mod support;

use std::path::{Path, PathBuf};

const DIFF_HEADER: &str = "===== unified diff for this file (- removed, + added) =====";
const NEW_FILE_NOTE: &str = "===== new file: every line above is added =====";
const REMOVED_LINE: &str = "-    let n: i32 = text.parse().unwrap_or(0);";

/// A changed function at the top and an untouched one far below, so the
/// diff view is focused (as on the axes path).
fn subject() -> String {
    let mut s = String::from(
        "fn changed(text: &str) -> i32 {\n    qh_probe_marker();\n    let n: i32 = text.parse().unwrap();\n    n\n}\n\n",
    );
    for i in 0..40 {
        s.push_str(&format!("fn filler_{i}() -> u32 {{\n    {i}\n}}\n\n"));
    }
    s.push_str("fn far_away_untouched() -> &'static str {\n    \"SENTINEL_FAR_AWAY_BODY\"\n}\n");
    s
}

const SUBJECT_DIFF: &str = "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -1,5 +1,5 @@\n fn changed(text: &str) -> i32 {\n     qh_probe_marker();\n-    let n: i32 = text.parse().unwrap_or(0);\n+    let n: i32 = text.parse().unwrap();\n     n\n }\n";

/// A git repository (so the diff's paths resolve against its root) holding
/// `src/subject.rs` and the patch that changed it.
fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let subject_path = dir.path().join("src").join("subject.rs");
    std::fs::write(&subject_path, subject()).unwrap();
    let diff_path = dir.path().join("change.patch");
    std::fs::write(&diff_path, SUBJECT_DIFF).unwrap();
    (dir, subject_path, diff_path)
}

/// Every message's text in one request, joined: what the model was shown.
fn prompt_of(req: &serde_json::Value) -> String {
    req["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn review(
    home: &Path,
    cassette: &str,
    args: &[&std::ffi::OsStr],
) -> (std::process::Output, Vec<String>) {
    let (out, sent) = support::with_cassette(home, cassette, |mut cmd| {
        cmd.arg("review").arg("--json").arg("--skip-context7");
        for a in args {
            cmd.arg(a);
        }
        cmd.output().unwrap()
    });
    let prompts: Vec<String> = sent.iter().map(prompt_of).collect();
    (out, prompts)
}

fn assert_diff_shown(path: &str, prompt: &str) {
    assert!(
        prompt.contains(DIFF_HEADER),
        "{path}: the diff section must reach the model:\n{prompt}"
    );
    assert!(
        prompt.contains(REMOVED_LINE),
        "{path}: the removed line must reach the model:\n{prompt}"
    );
}

#[test]
fn ensemble_prompts_carry_the_diff() {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--ensemble".as_ref(),
            "--model".as_ref(),
            "model-a,model-b".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(prompts.len(), 2, "one call per ensemble model:\n{stderr}");
    for prompt in &prompts {
        assert_diff_shown("--ensemble", prompt);
        assert!(
            prompt.contains("\"kind\":\"focused\""),
            "the metadata must state the view:\n{prompt}"
        );
        assert!(
            !prompt.contains("SENTINEL_FAR_AWAY_BODY"),
            "the view is the axes' focused view, not the whole file:\n{prompt}"
        );
    }
}

/// A new file is announced rather than repeated as `+` lines.
#[test]
fn ensemble_prompt_announces_a_new_file() {
    let (dir, _subject, diff_path) = project();
    let fresh = dir.path().join("src").join("fresh.rs");
    std::fs::write(
        &fresh,
        "fn fresh(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    std::fs::write(
        &diff_path,
        "diff --git a/src/fresh.rs b/src/fresh.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/fresh.rs\n@@ -0,0 +1,3 @@\n+fn fresh(text: &str) -> i32 {\n+    text.parse::<i32>().unwrap()\n+}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (_out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--ensemble".as_ref(),
            "--model".as_ref(),
            "model-a".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            fresh.as_os_str(),
        ],
    );
    assert!(!prompts.is_empty(), "the binary must have called the LLM");
    for prompt in &prompts {
        assert!(prompt.contains(NEW_FILE_NOTE), "{prompt}");
        assert!(prompt.contains("\"new_file\":true"), "{prompt}");
    }
}

#[test]
fn deep_prompt_carries_the_diff() {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--deep".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Deep review failed"),
        "the deep path itself must answer:\n{stderr}"
    );
    // The cassette answers the first turn with final content: one call.
    assert_eq!(prompts.len(), 1, "{stderr}");
    assert_diff_shown("--deep", &prompts[0]);
    assert!(
        prompts[0].contains("\"kind\":\"focused\""),
        "the request must state the view:\n{}",
        prompts[0]
    );
}

/// Two files with `--parallel 2` take the parallel path, which runs its own
/// copy of the deep loop. Each request must carry its own file's hunks.
#[test]
fn deep_parallel_prompts_carry_each_files_diff() {
    let (dir, subject_path, diff_path) = project();
    let second = dir.path().join("src").join("second.rs");
    std::fs::write(
        &second,
        "fn second(v: Option<u8>) -> u8 {\n    v.unwrap()\n}\n",
    )
    .unwrap();
    std::fs::write(
        &diff_path,
        format!(
            "{SUBJECT_DIFF}diff --git a/src/second.rs b/src/second.rs\n--- a/src/second.rs\n+++ b/src/second.rs\n@@ -1,3 +1,3 @@\n fn second(v: Option<u8>) -> u8 {{\n-    v.unwrap_or(0)\n+    v.unwrap()\n }}\n"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--deep".as_ref(),
            "--parallel".as_ref(),
            "2".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
            second.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(prompts.len(), 2, "one deep call per file:\n{stderr}");
    let subject_prompt = prompts
        .iter()
        .find(|p| p.contains("subject.rs"))
        .expect("subject.rs was reviewed");
    assert_diff_shown("--deep --parallel", subject_prompt);
    let second_prompt = prompts
        .iter()
        .find(|p| p.contains("second.rs"))
        .expect("second.rs was reviewed");
    assert!(
        second_prompt.contains(DIFF_HEADER) && second_prompt.contains("-    v.unwrap_or(0)"),
        "{second_prompt}"
    );
}

/// The judge rules on findings anywhere in the file, so it gets the whole
/// file, then the diff. Needs `ast-grep` in PATH (the judge only judges
/// ast-grep rule hits): skipped with a note locally, a failure under CI.
#[test]
fn judge_prompt_carries_the_diff() {
    if !support::require_ast_grep("no rule hit reaches the judge") {
        return;
    }
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let quorum_home = tempfile::tempdir().unwrap();
    let rules = quorum_home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("qh-probe.yml"),
        "id: qh-probe\nlanguage: Rust\nseverity: warning\nmessage: \"qh-probe fired\"\n\
         rule:\n  pattern: qh_probe_marker()\n\
         metadata:\n  precision: speculative\n  judge: optional\n",
    )
    .unwrap();
    let (_out, sent) = support::with_cassette(home.path(), "judge_tp_dual_shape", |mut cmd| {
        cmd.env("QUORUM_HOME", quorum_home.path())
            .arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--judge")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&subject_path)
            .output()
            .unwrap()
    });
    let judged: Vec<String> = sent
        .iter()
        .map(prompt_of)
        .filter(|p| p.contains("<findings_to_judge>"))
        .collect();
    assert_eq!(judged.len(), 1, "one judge call for the one rule hit");
    let prompt = &judged[0];
    assert_diff_shown("--judge", prompt);
    assert!(
        prompt.contains("\"kind\":\"whole\""),
        "the judge sees the whole file:\n{prompt}"
    );
    assert!(
        prompt.contains("SENTINEL_FAR_AWAY_BODY"),
        "a finding may sit anywhere, so nothing is omitted:\n{prompt}"
    );
}

/// Plan and docs reviews read the whole document and deliberately send no
/// diff; the request says so rather than leaving the model to assume the
/// document is unchanged.
#[test]
fn plan_mode_says_the_diff_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let plan = dir.path().join("plan.md");
    std::fs::write(&plan, "# Plan\n\nStep one.\nStep two, revised.\n").unwrap();
    let diff_path = dir.path().join("change.patch");
    std::fs::write(
        &diff_path,
        "diff --git a/plan.md b/plan.md\n--- a/plan.md\n+++ b/plan.md\n@@ -4,1 +4,1 @@\n-Step two.\n+Step two, revised.\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (_out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--mode".as_ref(),
            "plan".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            plan.as_os_str(),
        ],
    );
    assert!(!prompts.is_empty(), "the binary must have called the LLM");
    for prompt in &prompts {
        assert!(
            prompt.contains("diff: not sent"),
            "the request must say the diff was left out:\n{prompt}"
        );
        assert!(!prompt.contains(DIFF_HEADER), "{prompt}");
    }
}

/// The withheld note is for a non-code file. Code reviewed under
/// `--mode plan` is still code: it gets the diff like every other path.
#[test]
fn plan_mode_on_a_code_file_sends_the_diff() {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let (_out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--mode".as_ref(),
            "plan".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    assert!(!prompts.is_empty(), "the binary must have called the LLM");
    for prompt in &prompts {
        assert_diff_shown("--mode plan on a .rs file", prompt);
        assert!(
            prompt.contains("\"kind\":\"focused\""),
            "the view is stated:\n{prompt}"
        );
        assert!(!prompt.contains("diff: not sent"), "{prompt}");
    }
}

/// The single-prompt path keeps its review cap (`max_review_lines`, 500)
/// for a whole view: a 600-line new file sends its first 500 lines, says
/// the rest were cut (to the model and on stderr), and still ends with the
/// new-file note. Under `--ensemble` an uncapped view would be multiplied
/// by the pool.
#[test]
fn a_whole_view_over_the_review_cap_is_truncated_and_says_so() {
    let (dir, _subject, diff_path) = project();
    let big = dir.path().join("src").join("big.rs");
    let body: String = (0..600).map(|i| format!("// line {i}\n")).collect();
    std::fs::write(&big, &body).unwrap();
    let added: String = body.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/src/big.rs b/src/big.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/big.rs\n@@ -0,0 +1,600 @@\n{added}"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--ensemble".as_ref(),
            "--model".as_ref(),
            "model-a,model-b".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            big.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("big.rs: the diff view is capped at 500 of 600 lines"),
        "the cut must be announced on stderr:\n{stderr}"
    );
    assert_eq!(prompts.len(), 2, "{stderr}");
    for prompt in &prompts {
        assert!(
            prompt.contains("<truncation_notice>") && prompt.contains("lines 1-500 of 600"),
            "the model must be told the view is cut:\n{prompt}"
        );
        let numbered = prompt
            .lines()
            .filter(|l| {
                l.split_once('|')
                    .is_some_and(|(n, _)| !n.trim().is_empty() && n.trim().parse::<u32>().is_ok())
            })
            .count();
        assert!(
            (1..=500).contains(&numbered),
            "{numbered} numbered code lines sent; the cap is 500"
        );
        assert!(prompt.contains("500| // line 499"), "{prompt}");
        assert!(!prompt.contains("// line 500\n"), "{prompt}");
        assert!(prompt.contains(NEW_FILE_NOTE), "{prompt}");
    }
}

/// A focused view keeps fewer lines than the file by design; it is not a
/// truncation. Labelling it one told the model "lines 1-N" for an excerpt
/// elsewhere in the file, and stamped that range on every finding's
/// `based_on_excerpt` (Codex on #787).
#[test]
fn a_focused_view_is_not_labelled_a_truncation() {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--ensemble".as_ref(),
            "--model".as_ref(),
            "model-a".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!prompts.is_empty(), "the binary must have called the LLM");
    for prompt in &prompts {
        assert!(prompt.contains("\"kind\":\"focused\""), "{prompt}");
        assert!(
            !prompt.contains("<truncation_notice>"),
            "a focused view is not a truncation:\n{prompt}"
        );
    }
    assert!(
        stdout.contains("unwrap() on a fallible parse can panic"),
        "the model finding must be shown, or the next check proves nothing:\n{stdout}\n{stderr}"
    );
    assert!(
        !stdout.contains("based_on_excerpt"),
        "no finding may claim an excerpt range for a focused view:\n{stdout}"
    );
    assert!(!stderr.contains("the diff view is capped"), "{stderr}");
}

/// `--deep` bounds its code by bytes (100 KB) and used to cut the tail,
/// which is where the view's hunks are: a large view lost the whole diff
/// while the request still said `diff_follows`. The change is reserved;
/// the code before it is cut, and the cut is stated (Codex on #787).
#[test]
fn deep_keeps_the_diff_when_a_large_view_is_cut() {
    let (dir, _subject, diff_path) = project();
    let big = dir.path().join("src").join("big.rs");
    let mut src = String::from("fn big() {\n");
    for i in 0..3000 {
        src.push_str(&format!(
            "    let _pad_{i} = {i}; // padding padding padding\n"
        ));
    }
    src.push_str("    let tail = 2;\n}\n");
    std::fs::write(&big, &src).unwrap();
    assert!(src.len() > 100_000, "the view must exceed --deep's budget");
    let tail_line = src.lines().count() - 1;
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/src/big.rs b/src/big.rs\n--- a/src/big.rs\n+++ b/src/big.rs\n@@ -{tail_line},2 +{tail_line},2 @@\n-    let tail = 1;\n+    let tail = 2;\n }}\n"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--deep".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            big.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(prompts.len(), 1, "{stderr}");
    let prompt = &prompts[0];
    assert!(
        prompt.contains("\"kind\":\"whole\""),
        "one function spanning the file is a whole view:\n{stderr}"
    );
    assert!(
        prompt.contains(DIFF_HEADER) && prompt.contains("-    let tail = 1;"),
        "the hunks must survive the byte budget:\n{}",
        &prompt[prompt.len().saturating_sub(2000)..]
    );
    assert!(
        prompt.contains("truncated"),
        "the cut must be stated:\n{}",
        &prompt[prompt.len().saturating_sub(2000)..]
    );
}

/// When the diff alone outgrows `--deep`'s byte budget (here `<`, which
/// the agent escapes to four bytes), the diff itself is cut. The request
/// must say so instead of letting `diff_follows` promise it (quorum on
/// #787).
#[test]
fn deep_says_so_when_the_diff_itself_is_cut() {
    let (dir, _subject, diff_path) = project();
    let big = dir.path().join("src").join("angle.rs");
    let line = "<".repeat(150);
    let src: String = (0..400).map(|_| format!("{line}\n")).collect();
    std::fs::write(&big, &src).unwrap();
    let removed: String = (0..400).map(|_| format!("-{line}>\n")).collect();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/src/angle.rs b/src/angle.rs\n--- a/src/angle.rs\n+++ b/src/angle.rs\n@@ -1,400 +1,400 @@\n{removed}{added}"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, prompts) = review(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--deep".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            big.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(prompts.len(), 1, "{stderr}");
    let prompt = &prompts[0];
    assert!(
        prompt.contains("\"diff_follows\":true"),
        "the view carries hunks:\n{stderr}"
    );
    assert!(
        prompt.contains("The size limit cut this view"),
        "the request must say the diff is cut"
    );
    assert!(
        prompt.contains("the diff after the code is cut too"),
        "the cut note must name the diff"
    );
}

/// The daemon has no diff path: it reviews whole files and never sees the
/// patch. `--daemon --diff-file` used to accept the flag and ignore it.
#[test]
fn daemon_with_a_diff_file_is_exit_3_before_any_request() {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .arg("review")
        .arg("--daemon")
        .arg("--daemon-port")
        .arg("9")
        .arg("--diff-file")
        .arg(&diff_path)
        .arg(&subject_path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("--diff-file is not supported with --daemon"),
        "{stderr}"
    );
}
