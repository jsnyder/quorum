//! #767: every prompt that reviews or judges code under `--diff-file` gets
//! its view of the file from one place, `pipeline::change_view`. Before,
//! the axes built a diff view and `--deep`, `--ensemble`, `--mode plan|docs`
//! and the judge did not, so the model saw the file and never the edit.
//! This fails when a site renders a view (or cuts hunks out of the diff,
//! or numbers lines) itself, which is how a new path would show a
//! different view.
//!
//! It cannot see a path that sends no view at all: that omission is
//! covered at the wire, per path, by `tests/diff_on_every_path.rs`.
//!
//! #800 adds one more reader of hunks: `pipeline::whole_diff_hunks`, which
//! takes every changed file's hunks for the whole-diff section through
//! `hunks_for_file` (each from its file redacted whole, as `change_view`
//! does). It is the only other site allowed, for that renderer only.

use std::path::{Path, PathBuf};

/// The renderers `pipeline::change_view` wraps.
const RENDERERS: &[&str] = &["diff_view(", "whole_view(", "hunks_for_file("];

/// `focus::number_lines` numbers a plain whole file. Its one caller outside
/// focus.rs is `wrap_code_to_review`, for a file sent with no view (no
/// diff); anything else numbering lines is building a view of its own.
const NUMBER_LINES: &str = "number_lines(";
/// The axes' code block, and `deep_input` for `--deep` without a diff (#975).
const NUMBER_LINES_CALLERS: [&str; 2] = ["skill_prompt_defense.rs", "main.rs"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Call sites of `name` in `src`: an occurrence not preceded by an
/// identifier character (so `fn diff_view(` and `x.diff_view(` count, and
/// a longer name ending in it does not), on a line that is not a comment.
fn call_sites(src: &str, name: &str) -> Vec<usize> {
    src.match_indices(name)
        .filter(|&(i, _)| {
            let before = src[..i].chars().next_back();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
        .filter(|&(i, _)| {
            let line_start = src[..i].rfind('\n').map_or(0, |n| n + 1);
            !src[line_start..i].trim_start().starts_with("//")
        })
        .map(|(i, _)| i)
        .collect()
}

/// The byte span of `fn <name>(` (public or not) up to the next top-level
/// `fn`.
fn fn_span(src: &str, name: &str) -> (usize, usize) {
    let start = src
        .find(&format!("\npub fn {name}("))
        .or_else(|| src.find(&format!("\nfn {name}(")))
        .map(|i| i + 1)
        .unwrap_or_else(|| panic!("pipeline::{name} exists"));
    let end = src[start + 1..]
        .find("\npub fn ")
        .into_iter()
        .chain(src[start + 1..].find("\nfn "))
        .min()
        .map_or(src.len(), |o| start + 1 + o);
    (start, end)
}

#[test]
fn diff_views_are_built_only_in_change_view() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let pipeline = std::fs::read_to_string(root.join("pipeline.rs")).unwrap();
    let (start, end) = fn_span(&pipeline, "change_view");
    let (w_start, w_end) = fn_span(&pipeline, "whole_diff_hunks");
    let mut whole_diff_calls = 0usize;
    let mut stray = Vec::new();
    let mut inside: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for file in &files {
        // focus.rs defines the renderers (and `diff_view` calls `whole_view`).
        if file.ends_with("focus.rs") {
            continue;
        }
        let src = std::fs::read_to_string(file).unwrap();
        // Unit tests build views to feed what they test; no prompt is sent
        // from a test module.
        // Cut at the first inline test module (`mod x {`), not at a
        // `#[cfg(test)] mod x;` declaration near the top of a file.
        let cut = src.match_indices("#[cfg(test)]\nmod ").find(|&(i, _)| {
            src[i..]
                .lines()
                .nth(1)
                .is_some_and(|l| l.trim_end().ends_with('{'))
        });
        let src = cut.map_or(src.as_str(), |(i, _)| &src[..i]);
        let numbering = call_sites(src, NUMBER_LINES).len();
        let allowed = usize::from(NUMBER_LINES_CALLERS.iter().any(|c| file.ends_with(c)));
        if numbering != allowed {
            stray.push(format!(
                "{}: {numbering} {NUMBER_LINES} call(s), {allowed} allowed",
                file.display()
            ));
        }
        for name in RENDERERS {
            for at in call_sites(src, name) {
                if file.ends_with("pipeline.rs") && at > start && at < end {
                    *inside.entry(name).or_default() += 1;
                } else if file.ends_with("pipeline.rs")
                    && *name == "hunks_for_file("
                    && at > w_start
                    && at < w_end
                {
                    whole_diff_calls += 1;
                } else {
                    let line = src[..at].matches('\n').count() + 1;
                    stray.push(format!("{}:{line}: {name}", file.display()));
                }
            }
        }
    }
    assert!(
        stray.is_empty(),
        "a diff view is rendered outside pipeline::change_view; route the prompt through it:\n{}",
        stray.join("\n")
    );
    let expected: std::collections::BTreeMap<&str, usize> =
        RENDERERS.iter().map(|n| (*n, 1)).collect();
    assert_eq!(
        inside, expected,
        "change_view must call each renderer once (diff_view, whole_view, hunks_for_file)"
    );
    assert_eq!(
        whole_diff_calls, 1,
        "pipeline::whole_diff_hunks must take the whole diff's hunks through hunks_for_file once (#800)"
    );
}
