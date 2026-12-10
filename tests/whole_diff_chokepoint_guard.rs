//! #800: the whole-diff section is built once per run, in one place, so
//! every model call carries the same bytes and no path can show the model
//! a different (or unredacted, or scope-ignoring) whole diff.
//!
//! - `wrap_whole_diff(` is called only by `pipeline::whole_diff`;
//! - `whole_diff_for_run(` is called once, in `main.rs`;
//! - a `whole_diff` field is only ever set to `None`, to the run's value
//!   (`<x>.whole_diff.clone()` / `.as_deref()`), or, once, from
//!   `whole_diff_for_run`'s result (`pipeline_cfg.whole_diff = section`).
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
                || rhs.contains("whole_diff.clone()")
                || rhs.contains("whole_diff.as_deref()")
            {
                continue;
            }
            if name == "main.rs" && t == "Ok(section) => pipeline_cfg.whole_diff = section," {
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
        (wraps, for_run, set_from_builder),
        (1, 1, 1),
        "one wrap_whole_diff call in pipeline::whole_diff, one whole_diff_for_run call and one assignment from it in main.rs"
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
