//! #784: a deeply nested file must be reviewed, not crash the process.
//!
//! Every syntax-tree walk a review runs on a file (the local-AST checks, the
//! complexity count, hydration, the diff view's function spans) used to
//! recurse once per nesting level. A generated, minified or hostile file
//! nested deeply enough overflowed the stack and aborted `quorum review`
//! with SIGABRT instead of a review or a reason. Measured on the debug
//! build with Rust parentheses: one file is reviewed on the main thread
//! (8 MiB) and died between 30,000 and 40,000 levels; with more than one
//! file the reviews run on tokio workers (2 MiB) and died between 7,500 and
//! 10,000.
//!
//! Each depth below is well past the crash depth of the thread it runs on,
//! so a walk that recurses again goes red.

mod support;

use std::path::{Path, PathBuf};
use std::process::Output;

/// One file on the main thread, and the model path: the issue's 100k.
const DEPTH: usize = 100_000;

/// Five files on 2 MiB workers, 2.5x past the deepest worker crash. Kept
/// below `DEPTH` because each language is parsed twice (tree-sitter and
/// ast-grep), and five 100k files made this the slowest test in the suite.
const WORKER_DEPTH: usize = 25_000;

/// One file per language quorum has local-AST checks for, nested `depth`
/// levels deep in an expression the grammar nests (not a flat token run).
fn deep_sources(depth: usize) -> Vec<(&'static str, String)> {
    let open = |s: &str| s.repeat(depth);
    vec![
        (
            "deep.rs",
            format!(
                "fn main() {{\n    let x = {}1{};\n}}\n",
                open("("),
                open(")")
            ),
        ),
        ("deep.py", format!("x = {}1{}\n", open("["), open("]"))),
        (
            "deep.ts",
            format!("const x = {}1{};\n", open("["), open("]")),
        ),
        ("deep.yaml", format!("x: {}1{}\n", open("["), open("]"))),
        (
            "deep.sh",
            format!(
                "#!/bin/bash\nset -euo pipefail\nx={}1{}\n",
                open("$(echo "),
                open(")")
            ),
        ),
    ]
}

fn write(dir: &Path, sources: Vec<(&'static str, String)>) -> Vec<PathBuf> {
    sources
        .into_iter()
        .map(|(name, body)| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            path
        })
        .collect()
}

/// Reviewed, with an exit code: 0-2 are the review's verdict. A stack
/// overflow is SIGABRT, which leaves no code at all.
fn assert_reviewed(output: &Output, what: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        matches!(output.status.code(), Some(0..=2)),
        "{what}: expected a review (exit 0-2), got {:?}\nstderr tail:\n{}",
        output.status,
        stderr.lines().rev().take(8).collect::<Vec<_>>().join("\n")
    );
    assert!(
        !stderr.contains("overflowed its stack"),
        "{what}: stack overflow\n{stderr}"
    );
}

/// AST-only, every language in one run: more than one file puts the reviews
/// on tokio worker threads, whose 2 MiB stack is the smallest a review runs
/// on. `--complexity-threshold` turns on the complexity walk.
#[test]
fn deeply_nested_files_are_reviewed_ast_only() {
    let tmp = tempfile::tempdir().unwrap();
    let files = write(tmp.path(), deep_sources(WORKER_DEPTH));
    let output = support::quorum(tmp.path())
        .arg("review")
        .arg("--json")
        .arg("--complexity-threshold")
        .arg("10")
        .args(&files)
        .output()
        .unwrap();
    assert_reviewed(&output, "AST-only review of deeply nested files");
}

/// One 100,000-level file, on the main thread: the single-file path is not
/// the multi-file one.
#[test]
fn a_single_deeply_nested_file_is_reviewed_ast_only() {
    let tmp = tempfile::tempdir().unwrap();
    let files = write(
        tmp.path(),
        deep_sources(DEPTH).into_iter().take(1).collect(),
    );
    let output = support::quorum(tmp.path())
        .arg("review")
        .arg("--json")
        .arg("--complexity-threshold")
        .arg("10")
        .arg(&files[0])
        .output()
        .unwrap();
    assert_reviewed(&output, "AST-only review of one deeply nested file");
}

/// The model path: hydration walks the tree for callees, types, imports and
/// callers, and `--diff-file` adds the focused view's function spans. Off a
/// recorded response, so no paid call.
#[test]
fn a_deeply_nested_file_is_hydrated_on_the_model_path() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let (_, body) = deep_sources(DEPTH).remove(0);
    let lib = proj.path().join("src").join("lib.rs");
    std::fs::write(&lib, &body).unwrap();
    let deep_line = body.lines().nth(1).unwrap();
    let diff = proj.path().join("change.patch");
    std::fs::write(
        &diff,
        format!(
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n\
             @@ -1,2 +1,3 @@\n fn main() {{\n+{deep_line}\n }}\n"
        ),
    )
    .unwrap();

    for with_diff in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let (output, sent) =
            support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
                cmd.arg("review").arg("--json");
                if with_diff {
                    cmd.arg("--diff-file").arg(&diff);
                }
                cmd.arg(&lib).output().unwrap()
            });
        let what = if with_diff {
            "model-path review with --diff-file"
        } else {
            "model-path review"
        };
        assert_reviewed(&output, what);
        assert!(
            !sent.is_empty(),
            "{what}: the model was never called, so hydration did not run"
        );
    }
}

/// #860: nested calls at this depth took over 120 s before the Rust check
/// for test code stopped climbing every call's ancestors.
const CALL_DEPTH: usize = 40_000;

/// Generous for a debug build under a loaded test run: the review takes
/// about 8 s at this depth (most of it ast-grep rules matching a regex
/// against each call's text), against over 120 s with the ancestor walk.
const CALL_BOUND: std::time::Duration = std::time::Duration::from_secs(40);

/// #860: `unwrap-in-non-test` asked, for every call expression, whether an
/// ancestor was a `#[cfg(test)]` module or a `#[test]` function, by climbing
/// to the root. Nested calls made that O(depth) parent steps per call, each
/// of which tree-sitter answers by descending from the root, so a generated
/// or hostile file stalled the review. The review is killed at the bound,
/// so a regression fails here instead of hanging the suite.
#[test]
fn deeply_nested_rust_calls_are_reviewed_in_linear_time() {
    let tmp = tempfile::tempdir().unwrap();
    let body = format!(
        "fn main() {{\n    let x = {}1{}.unwrap();\n}}\n",
        "f(".repeat(CALL_DEPTH),
        ")".repeat(CALL_DEPTH)
    );
    let path = tmp.path().join("calls.rs");
    std::fs::write(&path, body).unwrap();
    // Files, not pipes: a pipe nobody reads while we poll could fill and
    // stall the child, which would look like the slowness under test.
    let out_path = tmp.path().join("stdout");
    let err_path = tmp.path().join("stderr");
    let mut child = support::quorum_std(tmp.path())
        .arg("review")
        .arg("--json")
        .arg(&path)
        .stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > CALL_BOUND {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!(
                "a {CALL_DEPTH}-level nested-call file was still under review after {CALL_BOUND:?}"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    eprintln!(
        "{CALL_DEPTH}-level nested calls reviewed in {:?}",
        start.elapsed()
    );
    let output = Output {
        status,
        stdout: std::fs::read(&out_path).unwrap(),
        stderr: std::fs::read(&err_path).unwrap(),
    };
    assert_reviewed(&output, "AST-only review of deeply nested calls");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("local-ast:rust/unwrap-in-non-test"),
        "the outer .unwrap() is production code and must still be flagged:\n{}",
        stdout.chars().take(2000).collect::<String>()
    );
}
