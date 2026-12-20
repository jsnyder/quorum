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

/// `prompt` without its whole-diff section (#800), if it has one.
fn without_whole_diff(prompt: &str) -> String {
    match (prompt.find("<whole_diff>"), prompt.find("</whole_diff>")) {
        (Some(a), Some(b)) => format!("{}{}", &prompt[..a], &prompt[b + "</whole_diff>".len()..]),
        _ => prompt.to_owned(),
    }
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
        "deep_unwrap_candidates",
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
    // The cassette answers the first turn with final content, then the
    // candidates and verify turns (#882) on the same history: three calls.
    assert_eq!(prompts.len(), 3, "{stderr}");
    for p in &prompts {
        assert_diff_shown("--deep, every turn", p);
    }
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
        "deep_unwrap_candidates",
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
    // Per file: the loop's turn, then the candidates and verify turns (#882).
    assert_eq!(prompts.len(), 6, "three deep calls per file:\n{stderr}");
    // #800: both requests carry the whole diff, which names both files and
    // holds both files' hunks; what is asked here is the per-file part.
    let prompts: Vec<String> = prompts.iter().map(|p| without_whole_diff(p)).collect();
    // The file a request reviews is the one its prompt names in backticks:
    // the project listing names both files in every request.
    let subject_prompt = prompts
        .iter()
        .find(|p| p.contains("subject.rs`"))
        .expect("subject.rs was reviewed");
    assert_diff_shown("--deep --parallel", subject_prompt);
    let second_prompt = prompts
        .iter()
        .find(|p| p.contains("second.rs`"))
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
        "deep_unwrap_candidates",
        &[
            "--deep".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            big.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The loop's turn, then the candidates and verify turns (#882).
    assert_eq!(prompts.len(), 3, "{stderr}");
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
        "deep_unwrap_candidates",
        &[
            "--deep".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            big.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The loop's turn, then the candidates and verify turns (#882).
    assert_eq!(prompts.len(), 3, "{stderr}");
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

/// #786: the daemon is sent the diff and builds the same view, so its
/// request to the model carries the hunks. It used to be sent no diff,
/// then (#767) `--daemon --diff-file` was refused.
#[test]
fn daemon_prompt_carries_the_diff() {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::daemon::review_on_cassette(
        home.path(),
        "rust_unwrap_finding",
        &[
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "a daemon diff review completes; stderr:\n{stderr}"
    );
    assert_eq!(sent.len(), 1, "one model call; stderr:\n{stderr}");
    let prompt = prompt_of(&sent[0]);
    assert_diff_shown("--daemon", &prompt);
    assert!(
        !prompt.contains("SENTINEL_FAR_AWAY_BODY"),
        "the view is the focused one, not the whole file:\n{prompt}"
    );
}

/// `review --daemon` with the given args against a fresh AST-only daemon.
fn review_on_ast_daemon(home: &Path, args: &[&std::ffi::OsStr]) -> std::process::Output {
    let daemon_home = tempfile::tempdir().unwrap();
    let daemon = support::daemon::start(
        || support::quorum_std_with_quorum_home(daemon_home.path()),
        daemon_home.path(),
    );
    support::quorum(home)
        .arg("review")
        .arg("--daemon")
        .arg("--json")
        .arg("--daemon-port")
        .arg(daemon.port.to_string())
        .args(args)
        .output()
        .unwrap()
}

/// A daemon diff review hides findings outside the change, as the CLI
/// does, and `--show-out-of-diff` shows them. The subject's only `unwrap`
/// is in `far_away_untouched`, which the diff does not touch.
#[test]
fn daemon_diff_review_hides_findings_outside_the_diff() {
    let (dir, subject_path, diff_path) = project();
    let src = subject().replace(
        "\"SENTINEL_FAR_AWAY_BODY\"",
        "Some(\"SENTINEL_FAR_AWAY_BODY\").unwrap()",
    );
    let src = src.replace(
        "    let n: i32 = text.parse().unwrap();\n",
        "    let n: i32 = text.parse().unwrap_or(1);\n",
    );
    std::fs::write(&subject_path, &src).unwrap();
    std::fs::write(
        &diff_path,
        SUBJECT_DIFF.replace(
            "+    let n: i32 = text.parse().unwrap();",
            "+    let n: i32 = text.parse().unwrap_or(1);",
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let args = [
        "--diff-file".as_ref(),
        diff_path.as_os_str(),
        subject_path.as_os_str(),
    ];

    let hidden = review_on_ast_daemon(home.path(), &args);
    let stderr = String::from_utf8_lossy(&hidden.stderr);
    let stdout = String::from_utf8_lossy(&hidden.stdout);
    assert_eq!(
        hidden.status.code(),
        Some(0),
        "stderr:\n{stderr}\nstdout:\n{stdout}"
    );
    assert!(!stdout.contains("unwrap"), "{stdout}");
    assert!(
        stderr.contains("outside the diff hidden"),
        "the hiding is announced; stderr:\n{stderr}"
    );

    let mut shown_args = args.to_vec();
    shown_args.push("--show-out-of-diff".as_ref());
    let shown = review_on_ast_daemon(home.path(), &shown_args);
    let stdout = String::from_utf8_lossy(&shown.stdout);
    assert!(
        stdout.contains("unwrap") && stdout.contains("\"in_diff\": false"),
        "{stdout}"
    );
    drop(dir);
}

/// A malformed diff fails before the daemon is asked, with the parser's
/// reason: never a plain-file review.
#[test]
fn daemon_with_a_malformed_diff_is_exit_3() {
    let (_dir, subject_path, diff_path) = project();
    std::fs::write(
        &diff_path,
        "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -1,9 +1,9 @@\n fn changed(text: &str) -> i32 {\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = review_on_ast_daemon(
        home.path(),
        &[
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("Regenerate it with `git diff`"), "{stderr}");
}

/// A diff that does not match the file (stale) fails before the daemon is
/// asked, naming the file, as on the local paths (#787).
#[test]
fn daemon_with_a_diff_that_does_not_match_is_exit_3() {
    let (_dir, subject_path, diff_path) = project();
    std::fs::write(
        &diff_path,
        "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -1,2 +1,2 @@\n fn changed(text: &str) -> i32 {\n-    old();\n+    not_in_the_file();\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = review_on_ast_daemon(
        home.path(),
        &[
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject_path.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("subject.rs"), "{stderr}");
}

/// A stand-in daemon on a loopback port. `/health` answers `health_reply`
/// and `/review` answers `review_reply`, both with 200. Every request is
/// recorded until [`FakeDaemon::stop`].
struct FakeDaemon {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: std::thread::JoinHandle<Vec<String>>,
}

/// What a daemon older than #786 answers: no findings, and nothing about
/// the `diff` field it ignored.
const UNCONFIRMED_REVIEW: &str = r#"{"findings":[],"cache_hit":false}"#;

/// `/health` of a daemon older than #786: no `diff` capability.
const HEALTH_OLD: &str =
    r#"{"status":"ok","version":"0.0.0","cache_size":0,"cache_hits":0,"cache_misses":0}"#;
/// `/health` of a daemon that takes a diff.
const HEALTH_DIFF: &str = r#"{"status":"ok","version":"0.0.0","cache_size":0,"cache_hits":0,"cache_misses":0,"diff":true}"#;

impl FakeDaemon {
    fn start(health_reply: &'static str, review_reply: &'static str) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let mut reader = BufReader::new(stream.unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let reply = if head.starts_with("GET /health") {
                    health_reply
                } else {
                    review_reply
                };
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
                seen.push(head + &String::from_utf8_lossy(&body));
            }
            seen
        });
        Self { port, stop, handle }
    }

    /// Stop serving and return every request received.
    fn stop(self) -> Vec<String> {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wake the accept loop so it sees the flag.
        drop(std::net::TcpStream::connect(("127.0.0.1", self.port)));
        self.handle.join().unwrap()
    }
}

fn review_on_fake_daemon(daemon: &FakeDaemon) -> std::process::Output {
    let (_dir, subject_path, diff_path) = project();
    let home = tempfile::tempdir().unwrap();
    support::quorum(home.path())
        .arg("review")
        .arg("--daemon")
        .arg("--json")
        .arg("--daemon-port")
        .arg(daemon.port.to_string())
        .arg("--diff-file")
        .arg(&diff_path)
        .arg(&subject_path)
        .output()
        .unwrap()
}

/// Version skew, caught before any paid call: a daemon whose `/health`
/// does not advertise the `diff` capability (older than #786) is never
/// sent `/review`, the request that would run the model.
#[test]
fn a_daemon_without_the_diff_capability_is_exit_3_before_any_review() {
    let daemon = FakeDaemon::start(HEALTH_OLD, UNCONFIRMED_REVIEW);
    let out = review_on_fake_daemon(&daemon);
    let seen = daemon.stop();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("does not support --diff-file") && stderr.contains("drop --daemon"),
        "{stderr}"
    );
    assert!(
        !seen.iter().any(|r| r.starts_with("POST /review")),
        "no review may be requested of a daemon that cannot take the diff: {seen:?}"
    );
}

/// Belt and braces: a daemon that claims the capability but does not
/// confirm it used the diff reviewed the whole file. That answer is
/// refused (exit 3), not shown as a diff-scoped review.
#[test]
fn a_daemon_that_does_not_confirm_the_diff_is_exit_3() {
    let daemon = FakeDaemon::start(HEALTH_DIFF, UNCONFIRMED_REVIEW);
    let out = review_on_fake_daemon(&daemon);
    let seen = daemon.stop();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("did not confirm"), "{stderr}");
    let review = seen
        .iter()
        .find(|r| r.starts_with("POST /review"))
        .unwrap_or_else(|| panic!("no review request: {seen:?}"));
    assert!(
        review.contains("\"diff\":") && review.contains("unwrap_or(0)"),
        "the request carries the diff: {review}"
    );
}

/// A daemon that applied the diff but could not match the file to it (it
/// resolves the path in another mount namespace, say) stamped every finding
/// outside the diff, and the CLI would hide them all. This client matched
/// the file, so the disagreement is exit 3, not an empty review.
#[test]
fn a_daemon_that_did_not_match_the_file_to_the_diff_is_exit_3() {
    let daemon = FakeDaemon::start(
        HEALTH_DIFF,
        r#"{"findings":[],"cache_hit":false,"diff_applied":true,"diff_names_file":false}"#,
    );
    let out = review_on_fake_daemon(&daemon);
    daemon.stop();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("did not match") && stderr.contains("subject.rs"),
        "{stderr}"
    );
}

/// The daemon takes request bodies up to axum's default limit (2 MiB),
/// and every request carries the file and the whole diff. One over it is
/// exit 3 saying so, not an opaque failure.
#[test]
fn a_daemon_request_over_the_body_limit_is_exit_3_saying_so() {
    let (dir, _subject, diff_path) = project();
    let big = dir.path().join("src").join("big.rs");
    let src: String = (0..40_000)
        .map(|i| format!("// padding line {i:05} for the request body limit\n"))
        .collect();
    std::fs::write(&big, &src).unwrap();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/src/big.rs b/src/big.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/big.rs\n@@ -0,0 +1,40000 @@\n{added}"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = review_on_ast_daemon(
        home.path(),
        &[
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            big.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("over the daemon's request size limit"),
        "{stderr}"
    );
}

/// CodeRabbit on #794: a `/health` body that does not decode is reported
/// as what it is, not as a daemon that needs upgrading.
#[test]
fn an_undecodable_daemon_health_response_is_exit_3_with_the_reason() {
    let daemon = FakeDaemon::start("not json at all", UNCONFIRMED_REVIEW);
    let out = review_on_fake_daemon(&daemon);
    let seen = daemon.stop();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("/health response") && !stderr.contains("does not support"),
        "{stderr}"
    );
    assert!(
        !seen.iter().any(|r| r.starts_with("POST /review")),
        "{seen:?}"
    );
}

/// A `git diff --no-prefix` patch (`+++ src/subject.rs`) named no file the
/// parser kept, so the review ran unscoped. It is exit 3 on the local path
/// and through the daemon, saying how to regenerate it.
#[test]
fn an_unprefixed_diff_is_exit_3_on_the_local_and_daemon_paths() {
    let (_dir, subject_path, diff_path) = project();
    std::fs::write(
        &diff_path,
        SUBJECT_DIFF
            .replace("--- a/src/subject.rs", "--- src/subject.rs")
            .replace("+++ b/src/subject.rs", "+++ src/subject.rs"),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let args = [
        "--diff-file".as_ref(),
        diff_path.as_os_str(),
        subject_path.as_os_str(),
    ];
    let local = support::quorum(home.path())
        .arg("review")
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    let daemon = review_on_ast_daemon(home.path(), &args);
    for (path, out) in [("local", local), ("--daemon", daemon)] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{path}: {stderr}");
        assert!(stderr.contains("--dst-prefix=b/"), "{path}: {stderr}");
    }
}

/// CodeRabbit on #794: the daemon picks the language from the path it is
/// sent. A symlink `link.rs` to an extensionless file was sent resolved,
/// and the daemon refused the target as an unsupported file type.
#[cfg(unix)]
#[test]
fn a_daemon_diff_review_of_a_symlink_keeps_its_file_name() {
    let (dir, _subject, diff_path) = project();
    let src = "fn a(x: Option<u8>) -> u8 {\n    x.unwrap()\n}\n";
    std::fs::write(dir.path().join("real_source"), src).unwrap();
    let link = dir.path().join("link.rs");
    std::os::unix::fs::symlink(dir.path().join("real_source"), &link).unwrap();
    std::fs::write(
        &diff_path,
        "diff --git a/real_source b/real_source\n--- a/real_source\n+++ b/real_source\n@@ -1,3 +1,3 @@\n fn a(x: Option<u8>) -> u8 {\n-    x.unwrap_or(0)\n+    x.unwrap()\n }\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = review_on_ast_daemon(
        home.path(),
        &[
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            link.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "stderr:\n{stderr}"
    );
    assert!(stdout.contains("unwrap"), "{stdout}");
}

/// `first.rs`'s one finding is an `unwrap` on line 3; `last.rs`'s is on
/// line 2. The daemon's findings carry no file name, so the line tells
/// whose result was written.
const FIRST_RS: &str = "fn a(x: Option<u8>) -> u8 {\n    let y = 1;\n    x.unwrap() + y\n}\n";
const LAST_RS: &str = "fn a(x: Option<u8>) -> u8 {\n    x.unwrap()\n}\n";
const UNWRAP_RULE: &str = "\"rule_id\": \"local-ast:rust/unwrap-in-non-test\"";

/// Two small files with one `unwrap` finding each around one over the
/// daemon's 2 MiB body limit, in a git repository. The diff changes one
/// line of the big file, so it is small.
fn files_around_an_oversized_one() -> (tempfile::TempDir, Vec<PathBuf>, PathBuf) {
    let (dir, _subject, diff_path) = project();
    let first = dir.path().join("src").join("first.rs");
    let last = dir.path().join("src").join("last.rs");
    std::fs::write(&first, FIRST_RS).unwrap();
    std::fs::write(&last, LAST_RS).unwrap();
    let big = dir.path().join("src").join("big.rs");
    let body: String = (0..60_000)
        .map(|i| format!("// padding line {i:05} for the request body limit\n"))
        .collect();
    std::fs::write(&big, &body).unwrap();
    std::fs::write(
        &diff_path,
        "diff --git a/src/big.rs b/src/big.rs\n--- a/src/big.rs\n+++ b/src/big.rs\n@@ -1 +1 @@\n-// old first line\n+// padding line 00000 for the request body limit\n",
    )
    .unwrap();
    (dir, vec![first, big, last], diff_path)
}

/// CodeRabbit on #794: an oversized file under `--diff-file` is exit 3
/// with the size diagnostic, and the files reviewed before it are still
/// written, not discarded.
#[test]
fn an_oversized_daemon_request_under_a_diff_keeps_the_completed_results() {
    let (_dir, files, diff_path) = files_around_an_oversized_one();
    let home = tempfile::tempdir().unwrap();
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "--show-out-of-diff".as_ref(),
        "--diff-file".as_ref(),
        diff_path.as_os_str(),
    ];
    args.extend(files.iter().map(|f| f.as_os_str()));
    let out = review_on_ast_daemon(home.path(), &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("over the daemon's request size limit"),
        "{stderr}"
    );
    assert_eq!(
        stdout.matches(UNWRAP_RULE).count(),
        1,
        "only the first file was reviewed: {stdout}"
    );
    assert!(
        stdout.contains("\"line_start\": 3"),
        "the finding written is first.rs's: {stdout}"
    );
}

/// Under `--diff-file` any daemon failure for a file is exit 3, after the
/// files completed before it are written: here a 400 for a file type the
/// daemon does not review, after `first.rs` produced a finding.
#[test]
fn a_daemon_error_under_a_diff_is_exit_3_with_completed_results() {
    let (dir, _subject, diff_path) = project();
    let first = dir.path().join("src").join("first.rs");
    std::fs::write(&first, FIRST_RS).unwrap();
    let notes = dir.path().join("notes.xyz");
    std::fs::write(&notes, "not code\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = review_on_ast_daemon(
        home.path(),
        &[
            "--show-out-of-diff".as_ref(),
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            first.as_os_str(),
            notes.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("Unsupported file type"), "{stderr}");
    assert!(
        stdout.contains(UNWRAP_RULE) && stdout.contains("\"line_start\": 3"),
        "first.rs's finding is written: {stdout}"
    );
}

/// Without a diff an oversized file is one failed file, as before #786:
/// its error is reported, the next file is still reviewed, every completed
/// result is written, and the run is not reported clean.
#[test]
fn an_oversized_daemon_request_without_a_diff_fails_that_file_only() {
    let (_dir, files, _diff) = files_around_an_oversized_one();
    let home = tempfile::tempdir().unwrap();
    let args: Vec<&std::ffi::OsStr> = files.iter().map(|f| f.as_os_str()).collect();
    let out = review_on_ast_daemon(home.path(), &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a file that failed to review is exit 3 even with findings (#753, #795); stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("over the daemon's request size limit"),
        "the pre-check, not a 413 or a transport error: {stderr}"
    );
    assert_eq!(
        stdout.matches(UNWRAP_RULE).count(),
        2,
        "both small files are reviewed and written: {stdout}"
    );
}

/// The CLI checks each request against the limit the daemon's `/health`
/// advertises, before sending it: a request over it never reaches
/// `/review`.
#[test]
fn a_request_over_the_advertised_limit_is_never_sent() {
    let daemon = FakeDaemon::start(
        r#"{"status":"ok","version":"0.0.0","cache_size":0,"cache_hits":0,"cache_misses":0,"diff":true,"max_request_bytes":100}"#,
        UNCONFIRMED_REVIEW,
    );
    let out = review_on_fake_daemon(&daemon);
    let seen = daemon.stop();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("over the daemon's request size limit (0 KiB)"),
        "{stderr}"
    );
    assert!(
        !seen.iter().any(|r| r.starts_with("POST /review")),
        "{seen:?}"
    );
}
