//! #800: under `--diff-file`, every review call also gets the whole diff:
//! the hunks of every changed file, as a reference section placed before
//! the per-file block, byte-identical in every call of a run (so a
//! provider's prompt cache can serve it). The #763 spike measured it at
//! 10.3 to 17.3 of 39 defects on eval/real: a defect whose cause sits in
//! another changed file cannot be seen from one file and its own hunks.
//!
//! Pinned at the wire, per path, like `tests/diff_on_every_path.rs`: the
//! request for file A carries file B's hunk under the section's heading,
//! and the section is the same text in every request.

mod support;

use std::path::{Path, PathBuf};

const OPEN: &str = "<whole_diff>";
const CLOSE: &str = "</whole_diff>";
/// A line of b.rs's hunk: only the whole diff can show it in a.rs's request.
const B_HUNK_LINE: &str = "+    left + WHOLE_DIFF_B_ADDED";
/// A line of a.rs's hunk.
const A_HUNK_LINE: &str = "-    text.parse().unwrap_or(0)";

const A_SRC: &str = "pub fn parse(text: &str) -> i32 {\n    text.parse().unwrap()\n}\n";
const B_SRC: &str = "pub fn total(left: i32) -> i32 {\n    left + WHOLE_DIFF_B_ADDED\n}\n";
const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n pub fn parse(text: &str) -> i32 {\n-    text.parse().unwrap_or(0)\n+    text.parse().unwrap()\n }\ndiff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1,3 +1,3 @@\n pub fn total(left: i32) -> i32 {\n-    left\n+    left + WHOLE_DIFF_B_ADDED\n }\n";

/// A git repository holding `src/a.rs`, `src/b.rs` and the patch that
/// changed both.
fn project() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let a = dir.path().join("src").join("a.rs");
    let b = dir.path().join("src").join("b.rs");
    std::fs::write(&a, A_SRC).unwrap();
    std::fs::write(&b, B_SRC).unwrap();
    let diff = dir.path().join("change.patch");
    std::fs::write(&diff, DIFF).unwrap();
    (dir, a, b, diff)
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

/// The whole-diff section of a prompt, tags included. Panics naming the
/// prompt when there is none, or more than one.
fn section_of(prompt: &str) -> &str {
    let start = prompt
        .find(OPEN)
        .unwrap_or_else(|| panic!("no {OPEN} section in the request:\n{prompt}"));
    assert_eq!(
        prompt.matches(OPEN).count(),
        1,
        "one section per request:\n{prompt}"
    );
    let end = prompt[start..].find(CLOSE).expect("the section is closed") + start + CLOSE.len();
    &prompt[start..end]
}

/// The per-file part of a request: everything outside the section.
fn outside_section(prompt: &str) -> String {
    match prompt.find(OPEN) {
        Some(start) => {
            let end = prompt[start..].find(CLOSE).unwrap() + start + CLOSE.len();
            format!("{}{}", &prompt[..start], &prompt[end..])
        }
        None => prompt.to_owned(),
    }
}

fn review(args: &[&std::ffi::OsStr]) -> (std::process::Output, Vec<String>) {
    let home = tempfile::tempdir().unwrap();
    // Answers every path: a findings envelope that also carries the
    // candidate list and verdicts `--deep`'s last two turns ask for (#882).
    let (out, sent) = support::with_cassette(home.path(), "deep_unwrap_candidates", |mut cmd| {
        cmd.arg("review").arg("--json").arg("--skip-context7");
        for a in args {
            cmd.arg(a);
        }
        cmd.output().unwrap()
    });
    (out, sent.iter().map(prompt_of).collect())
}

/// The request for a.rs carries b.rs's hunk inside the section, and every
/// request carries the same section.
fn assert_whole_diff(
    label: &str,
    out: &std::process::Output,
    prompts: &[String],
    a: &Path,
    reviewed: &[&Path],
) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "{label}: not a completed review:\n{stderr}"
    );
    assert!(!prompts.is_empty(), "{label}: no model call:\n{stderr}");
    for f in reviewed {
        let name = f.to_string_lossy();
        assert!(
            prompts.iter().any(|p| outside_section(p).contains(&*name)),
            "{label}: {name} was not reviewed:\n{stderr}"
        );
    }
    let a_name = a.to_string_lossy();
    let for_a: Vec<&String> = prompts
        .iter()
        .filter(|p| outside_section(p).contains(&*a_name))
        .collect();
    assert!(
        !for_a.is_empty(),
        "{label}: no request reviews a.rs:\n{stderr}"
    );
    for p in &for_a {
        let section = section_of(p);
        assert!(
            section.contains(B_HUNK_LINE) && section.contains("src/b.rs"),
            "{label}: a.rs's request must carry b.rs's hunk in the section:\n{section}"
        );
        assert!(
            !outside_section(p).contains(B_HUNK_LINE),
            "{label}: b.rs's hunk belongs in the section only:\n{p}"
        );
    }
    let first = section_of(&prompts[0]);
    assert!(first.contains(A_HUNK_LINE), "{label}: {first}");
    for p in prompts {
        assert_eq!(
            section_of(p),
            first,
            "{label}: the section must be byte-identical in every request"
        );
    }
}

/// The default path (the axes), both files reviewed, sequentially and in
/// parallel: every axis call of both files carries the same section.
#[test]
fn every_axis_request_carries_the_whole_diff() {
    for parallel in ["1", "2"] {
        let (_dir, a, b, diff) = project();
        let (out, prompts) = review(&[
            "--parallel".as_ref(),
            parallel.as_ref(),
            "--diff-file".as_ref(),
            diff.as_os_str(),
            a.as_os_str(),
            b.as_os_str(),
        ]);
        assert!(
            prompts.len() >= 4,
            "--parallel {parallel}: two axes per file at least, got {}",
            prompts.len()
        );
        assert_whole_diff(
            &format!("axes --parallel {parallel}"),
            &out,
            &prompts,
            &a,
            &[&a, &b],
        );
    }
}

/// Only a.rs reviewed: b.rs is still shown, read from disk.
#[test]
fn a_changed_file_not_under_review_is_shown_too() {
    let (_dir, a, _b, diff) = project();
    let (out, prompts) = review(&["--diff-file".as_ref(), diff.as_os_str(), a.as_os_str()]);
    assert_whole_diff("axes, a.rs only", &out, &prompts, &a, &[&a]);
}

/// The single-prompt path (`--ensemble`) and `--deep`.
#[test]
fn ensemble_and_deep_requests_carry_the_whole_diff() {
    for (label, extra) in [
        (
            "--ensemble",
            vec!["--ensemble", "--model", "model-a,model-b"],
        ),
        ("--deep", vec!["--deep"]),
    ] {
        let (_dir, a, b, diff) = project();
        let mut args: Vec<&std::ffi::OsStr> = extra.iter().map(|s| s.as_ref()).collect();
        args.extend([
            "--diff-file".as_ref(),
            diff.as_os_str(),
            a.as_os_str(),
            b.as_os_str(),
        ]);
        let (out, prompts) = review(&args);
        assert_whole_diff(label, &out, &prompts, &a, &[&a, &b]);
        if label == "--deep" {
            // Review round 1: `--deep`'s system prompt names the file, so
            // the section goes first, a prefix every file's loop shares.
            let section = section_of(&prompts[0]);
            for p in &prompts {
                assert!(
                    p.starts_with(section),
                    "--deep: the system message must start with the whole diff:\n{p}"
                );
            }
        }
    }
}

/// Review round 1: a file `.quorum/review.toml` keeps from the model was
/// sent anyway, in every other file's whole diff. It is named instead.
/// #890: under `--deep` too, which applies the scopes now.
#[test]
fn a_file_the_repository_keeps_from_the_model_is_not_in_the_whole_diff() {
    for deep in [false, true] {
        a_kept_file_is_not_in_the_whole_diff(deep);
    }
}

fn a_kept_file_is_not_in_the_whole_diff(deep: bool) {
    let (dir, a, b, diff) = project();
    std::fs::create_dir_all(dir.path().join(".quorum")).unwrap();
    std::fs::write(
        dir.path().join(".quorum").join("review.toml"),
        "[[scope]]\npaths = [\"src/b.rs\"]\naxes = []\n",
    )
    .unwrap();
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "--diff-file".as_ref(),
        diff.as_os_str(),
        a.as_os_str(),
        b.as_os_str(),
    ];
    if deep {
        args.push("--deep".as_ref());
    }
    let (out, prompts) = review(&args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "deep={deep}: {stderr}"
    );
    assert!(!prompts.is_empty(), "a.rs is reviewed:\n{stderr}");
    for p in &prompts {
        assert!(
            !p.contains("WHOLE_DIFF_B_ADDED"),
            "deep={deep}: b.rs reached the model:\n{p}"
        );
        let section = section_of(p);
        assert!(
            !section.contains(B_HUNK_LINE),
            "b.rs's hunk was sent:\n{section}"
        );
        assert!(
            section.contains("src/b.rs: kept from the model by .quorum/review.toml"),
            "{section}"
        );
        assert!(section.contains(A_HUNK_LINE), "{section}");
    }
    assert!(
        stderr.contains("src/b.rs (kept from the model by .quorum/review.toml)"),
        "announced on stderr:\n{stderr}"
    );
}

/// quorum on #806: the exclusion was checked against a symlink's target,
/// so a path the config keeps from the model, symlinked to a file it does
/// not, was sent. A symlink is named, never followed.
#[cfg(unix)]
#[test]
fn a_symlink_the_repository_keeps_from_the_model_is_not_in_the_whole_diff() {
    let (dir, a, b, diff) = project();
    let real = dir.path().join("real.rs");
    std::fs::rename(&b, &real).unwrap();
    std::os::unix::fs::symlink(&real, &b).unwrap();
    std::fs::create_dir_all(dir.path().join(".quorum")).unwrap();
    std::fs::write(
        dir.path().join(".quorum").join("review.toml"),
        "[[scope]]\npaths = [\"src/b.rs\"]\naxes = []\n",
    )
    .unwrap();
    let (out, prompts) = review(&["--diff-file".as_ref(), diff.as_os_str(), a.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!prompts.is_empty(), "a.rs is reviewed:\n{stderr}");
    for p in &prompts {
        let section = section_of(p);
        assert!(
            !section.contains(B_HUNK_LINE),
            "b.rs's hunk was sent:\n{section}"
        );
        assert!(section.contains("src/b.rs: a symlink"), "{section}");
    }
}

/// `--no-whole-diff` is the opt-out, for measuring before and after: no
/// request carries the section, and each still carries its own hunks.
#[test]
fn no_whole_diff_removes_the_section() {
    let (_dir, a, b, diff) = project();
    let (out, prompts) = review(&[
        "--no-whole-diff".as_ref(),
        "--diff-file".as_ref(),
        diff.as_os_str(),
        a.as_os_str(),
        b.as_os_str(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        prompts.len() >= 4,
        "the review must reach the model:\n{stderr}"
    );
    for p in &prompts {
        assert!(
            !p.contains(OPEN),
            "--no-whole-diff must remove the section:\n{p}"
        );
    }
    let for_a = prompts
        .iter()
        .find(|p| p.contains(&*a.to_string_lossy()))
        .expect("a.rs was reviewed");
    assert!(
        for_a.contains(A_HUNK_LINE),
        "a.rs keeps its own hunks:\n{for_a}"
    );
    assert!(
        !for_a.contains(B_HUNK_LINE),
        "without the section a.rs's request does not see b.rs:\n{for_a}"
    );
}

/// A diff of one file has no rest of the change to show: the file's own
/// hunks are already in its view, so the prompt stays as it was.
#[test]
fn a_one_file_diff_sends_no_section() {
    let (dir, a, _b, _) = project();
    let one = dir.path().join("one.patch");
    std::fs::write(&one, DIFF.split("diff --git a/src/b.rs").next().unwrap()).unwrap();
    let (out, prompts) = review(&["--diff-file".as_ref(), one.as_os_str(), a.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!prompts.is_empty(), "{stderr}");
    for p in &prompts {
        assert!(!p.contains(OPEN), "{p}");
    }
}

/// CodeRabbit on #806: startup validated `.quorum/review.toml` only for the
/// reviewed files, and the whole diff's exclusion check read a config that
/// failed to load as "no exclusions", so a broken nested config leaked its
/// file's hunks to the model. The run stops first, naming the config.
#[test]
fn a_broken_config_governing_another_changed_file_is_exit_3() {
    let (dir, a, _b, _) = project();
    let nested = dir.path().join("nested");
    std::fs::create_dir_all(nested.join(".quorum")).unwrap();
    std::fs::write(
        nested.join(".quorum").join("review.toml"),
        "[[scope]\nnot valid",
    )
    .unwrap();
    std::fs::write(nested.join("b.rs"), B_SRC).unwrap();
    let diff = dir.path().join("nested.patch");
    std::fs::write(&diff, DIFF.replace("src/b.rs", "nested/b.rs")).unwrap();
    let (out, prompts) = review(&["--diff-file".as_ref(), diff.as_os_str(), a.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(
            &std::path::Path::new("nested")
                .join(".quorum")
                .join("review.toml")
                .display()
                .to_string()
        ),
        "the config is named:\n{stderr}"
    );
    for p in &prompts {
        assert!(!p.contains(B_HUNK_LINE), "b.rs's hunk was sent:\n{p}");
    }
}

/// quorum on #806: a one-file diff sent no section even when the reviewed
/// file is not that file, so an unchanged caller never saw its callee's
/// change. It applies whenever a reviewed file's own hunks are not the
/// whole change.
#[test]
fn a_one_file_diff_of_a_file_not_under_review_is_shown() {
    let (dir, a, _b, _) = project();
    let only_b = dir.path().join("only_b.patch");
    let b_part = DIFF.split("diff --git a/src/b.rs").nth(1).unwrap();
    std::fs::write(&only_b, format!("diff --git a/src/b.rs{b_part}")).unwrap();
    let (out, prompts) = review(&["--diff-file".as_ref(), only_b.as_os_str(), a.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(matches!(out.status.code(), Some(0..=2)), "{stderr}");
    assert!(!prompts.is_empty(), "{stderr}");
    for p in &prompts {
        assert!(section_of(p).contains(B_HUNK_LINE), "{p}");
    }
}
