//! #800: the whole-diff section is built once per run, in one place, so
//! every model call carries the same bytes and no path can show the model
//! a different (or unredacted, or scope-ignoring) whole diff.
//!
//! - `wrap_whole_diff(` is called only by `pipeline::whole_diff`;
//! - `wrap_pr_description(` (#815) is called only by `pipeline::run_section`,
//!   which joins the PR description and the whole diff into the run's one
//!   section;
//! - `whole_diff_for_run(` and `run_section(` are each called once, in
//!   `main.rs`, the first's result feeding the second;
//! - with the related diff (#928) `related_diff_for_run(` takes the place
//!   of `whole_diff_for_run(`, and `wrap_related_diff(` is called only by
//!   `RelatedDiff::section_for`;
//! - a `whole_diff` field is only ever set to `None`, to a file's section
//!   (`<x>.section_for(file)`) or an executor's copy of it
//!   (`config.whole_diff.clone()`), or, once, from `run_section`'s result.
//!   `PipelineConfig.whole_diff` itself is read only by `section_for`, so no
//!   review mode can send the shared section where the related diff is on.
//!
//! Like `tests/diff_view_chokepoint_guard.rs`, it reads source text, so it
//! cannot see a path that sends no section at all: that is pinned at the
//! wire, per path, by `tests/whole_diff.rs`.

use std::path::{Path, PathBuf};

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

/// `src` without its inline test modules (`#[cfg(test)] mod x { .. }`,
/// up to the `}` at column 0 that closes it): unit tests build sections to feed what they test,
/// and send no prompt. Unlike a cut at the first one, code after a test
/// module (most of `main.rs`) is still scanned.
fn without_tests(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(i) = rest.find("#[cfg(test)]\nmod ") {
        let header = i + "#[cfg(test)]\n".len();
        let line_end = rest[header..].find('\n').map_or(rest.len(), |n| header + n);
        if !rest[header..line_end].trim_end().ends_with('{') {
            // `#[cfg(test)] mod x;`: a declaration; keep scanning past it.
            out.push_str(&rest[..line_end]);
            rest = &rest[line_end..];
            continue;
        }
        out.push_str(&rest[..i]);
        // rustfmt closes a top-level module with `}` alone at column 0;
        // counting braces would count them inside strings too.
        let end = rest[header..]
            .find("\n}\n")
            .map_or(rest.len(), |n| header + n + 2);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Code lines (not comments, not `fn` definitions) holding a call of `name`.
fn calls<'a>(src: &'a str, name: &str) -> Vec<&'a str> {
    src.lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.starts_with("//") && !t.starts_with("pub fn ") && !t.starts_with("fn ")
        })
        .filter(|l| {
            l.match_indices(name).any(|(i, _)| {
                !l[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
        })
        .collect()
}

/// The byte span of `fn <name>(` up to the next top-level `fn`.
fn fn_span(src: &str, name: &str) -> (usize, usize) {
    let start = src
        .find(&format!("\npub fn {name}("))
        .expect("the builder exists")
        + 1;
    let end = src[start + 1..]
        .find("\npub fn ")
        .into_iter()
        .chain(src[start + 1..].find("\nfn "))
        .min()
        .map_or(src.len(), |o| start + 1 + o);
    (start, end)
}

#[test]
fn the_whole_diff_is_built_and_set_in_one_place() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut stray = Vec::new();
    let mut wraps = 0usize;
    let mut for_run = 0usize;
    let mut set_from_builder = 0usize;
    let mut pr_wraps = 0usize;
    let mut sections = 0usize;
    let mut whole_from_builder = 0usize;
    let mut related = (0usize, 0usize);
    for file in &files {
        let full = std::fs::read_to_string(file).unwrap();
        let src = without_tests(&full);
        let src = src.as_str();
        let name = file.strip_prefix(&root).unwrap().display().to_string();

        for line in calls(src, "wrap_whole_diff(") {
            let at = src.find(line).unwrap();
            let in_builder = name == "pipeline.rs" && {
                let (s, e) = fn_span(src, "whole_diff");
                at > s && at < e
            };
            if in_builder {
                wraps += 1;
            } else {
                stray.push(format!(
                    "{name}: wrap_whole_diff outside pipeline::whole_diff: {line}"
                ));
            }
        }
        for line in calls(src, "wrap_related_diff(") {
            if name == "pipeline.rs" {
                related.0 += 1;
            } else {
                stray.push(format!("{name}: {line}"));
            }
        }
        for line in calls(src, "related_diff_for_run(") {
            if name == "main.rs" {
                related.1 += 1;
            } else {
                stray.push(format!("{name}: {line}"));
            }
        }
        for owner in ["pipeline_cfg.whole_diff", "pipeline_config.whole_diff"] {
            for line in calls(src, owner) {
                if !line.contains(".whole_diff = ") {
                    stray.push(format!("{name}: bypasses section_for: {line}"));
                }
            }
        }
        for line in calls(src, "wrap_pr_description(") {
            let at = src.find(line).unwrap();
            let in_builder = name == "pipeline.rs" && {
                let (s, e) = fn_span(src, "run_section");
                at > s && at < e
            };
            if in_builder {
                pr_wraps += 1;
            } else {
                stray.push(format!(
                    "{name}: wrap_pr_description outside pipeline::run_section: {line}"
                ));
            }
        }
        for line in calls(src, "run_section(") {
            if name == "main.rs" {
                sections += 1;
            } else {
                stray.push(format!("{name}: {line}"));
            }
        }
        if name == "main.rs" {
            whole_from_builder += src
                .lines()
                .filter(|l| l.trim() == "Ok(section) => whole = section,")
                .count();
        }
        for line in calls(src, "whole_diff_for_run(") {
            if name == "main.rs" {
                for_run += 1;
            } else {
                stray.push(format!("{name}: {line}"));
            }
        }
        for line in src.lines() {
            let t = line.trim();
            if t.starts_with("//") || t.contains("Option<") {
                continue;
            }
            // `whole_diff: x` as a field, not `no_whole_diff: x`.
            let field = t.match_indices("whole_diff: ").find(|&(i, _)| {
                !t[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            });
            let rhs = if let Some((i, _)) = field {
                &t[i + "whole_diff: ".len()..]
            } else if let Some(i) = t.find(".whole_diff = ") {
                &t[i + ".whole_diff = ".len()..]
            } else {
                continue;
            };
            if rhs.starts_with("None")
                || rhs.contains(".section_for(")
                || rhs.contains("config.whole_diff.clone()")
            {
                continue;
            }
            if name == "main.rs"
                && t == "pipeline_cfg.whole_diff = pipeline::run_section(pr_description.as_ref(), whole.as_deref());"
            {
                set_from_builder += 1;
                continue;
            }
            stray.push(format!("{name}: whole_diff set from elsewhere: {t}"));
        }
    }
    assert!(
        stray.is_empty(),
        "the whole diff is built only by pipeline::whole_diff (via main.rs's whole_diff_for_run) and copied unchanged everywhere else:\n{}",
        stray.join("\n")
    );
    assert_eq!(
        (wraps, for_run, whole_from_builder, set_from_builder),
        (1, 1, 1, 1),
        "one wrap_whole_diff call in pipeline::whole_diff, one whole_diff_for_run call in main.rs, its result kept as `whole`, and one assignment from run_section"
    );
    assert_eq!(
        related,
        (1, 1),
        "one wrap_related_diff call in pipeline::RelatedDiff, and one related_diff_for_run call in main.rs"
    );
    assert_eq!(
        (pr_wraps, sections),
        (1, 1),
        "one wrap_pr_description call in pipeline::run_section, and one run_section call in main.rs"
    );
}

/// quorum on #806: braces were counted inside strings, so a test module
/// holding `"{"` swallowed the production code after it, unscanned.
#[test]
fn a_brace_in_a_test_string_does_not_hide_the_code_after_it() {
    let src = "fn a() {}\n#[cfg(test)]\nmod tests {\n    const S: &str = \"{\";\n}\nfn after() { wrap_whole_diff(x) }\n";
    let kept = without_tests(src);
    assert!(kept.contains("fn after()"), "{kept}");
    assert!(!kept.contains("const S"), "{kept}");
}
