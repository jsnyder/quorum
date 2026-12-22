//! #891: the deep agent's tools are built in one place, `main.rs`'s
//! `deep_tools`, which attaches the run's `ModelExclusions`. A
//! `ToolRegistry::new` anywhere else in production code would be a registry
//! that reads files `.quorum/review.toml` keeps from the model.
//!
//! It reads source text, so it cannot see what the registry then does: that
//! is pinned at the wire by `tests/review_config.rs`
//! (`deep_tools_keep_an_excluded_file_from_the_model`).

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

/// `src` without its inline test modules, as in
/// `tests/whole_diff_chokepoint_guard.rs`: unit tests build registries over
/// temporary directories and send nothing.
fn without_tests(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(i) = rest.find("#[cfg(test)]\nmod ") {
        let header = i + "#[cfg(test)]\n".len();
        let line_end = rest[header..].find('\n').map_or(rest.len(), |n| header + n);
        if !rest[header..line_end].trim_end().ends_with('{') {
            out.push_str(&rest[..line_end]);
            rest = &rest[line_end..];
            continue;
        }
        out.push_str(&rest[..i]);
        let end = rest[header..]
            .find("\n}\n")
            .map_or(rest.len(), |n| header + n + 2);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn the_deep_tools_are_built_only_by_deep_tools() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut sites = Vec::new();
    for file in &files {
        let src = without_tests(&std::fs::read_to_string(file).unwrap());
        let name = file.strip_prefix(&root).unwrap().display().to_string();
        for line in src.lines() {
            if line.contains("ToolRegistry::new(") && !line.trim_start().starts_with("//") {
                sites.push(format!("{name}: {}", line.trim()));
            }
        }
    }
    assert_eq!(
        sites,
        [
            "main.rs: tools::ToolRegistry::new(&deep_tool_root(file_path)).with_exclusions(exclusions.clone())"
        ],
        "a ToolRegistry built outside `deep_tools` (or without the run's exclusions) can read files the repository keeps from the model"
    );

    // And both deep paths, sequential and --parallel, go through it: each
    // calls `deep_review`, which builds the tools for the loop and for the
    // stages (#936) alike.
    let main = without_tests(&std::fs::read_to_string(root.join("main.rs")).unwrap());
    assert_eq!(
        (
            main.matches("= deep_tools(").count(),
            main.matches("= match deep_review(").count(),
            // The staged standard review (#938): defined once, and called
            // on both of its paths too.
            main.matches("= deep_review(").count(),
            main.matches(" add_staged_review(").count(),
            // Both reviewers are named there and nowhere else.
            main.matches("agent::agent_loop").count(),
            main.matches("agent::stages::staged_review").count(),
        ),
        (1, 2, 1, 3, 1, 1),
        "the sequential and the parallel path each review through `deep_review`, which builds its tools through `deep_tools`"
    );
}
