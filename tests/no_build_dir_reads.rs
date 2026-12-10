//! Issue #604: production code never reads the build checkout at runtime.
//!
//! `ast_grep::load_rules` read the "bundled" rules from
//! `env!("CARGO_MANIFEST_DIR")/rules` with `read_dir` at runtime. A copied or
//! installed binary on a machine without that checkout loaded no bundled rules
//! and said nothing, and an installed binary read whatever the checkout's
//! working tree held today. The rules are now compiled in by `build.rs`.
//!
//! An integration test cannot see this regression: the checkout exists
//! wherever the tests run, so a binary that reads it again still finds every
//! rule. So this guard scans the source instead: a `CARGO_MANIFEST_DIR` outside
//! test code under `src/` fails. Test code is an inline `#[cfg(test)] mod ... {`
//! block or a `*_tests.rs` file (each is declared behind `#[cfg(test)]`).
//! Comment lines are not code and are skipped.
//!
//! Scope: source text, so it catches the ordinary mistake and not a determined
//! evasion -- the same ceiling as `tests/state_dir_guard.rs`.

use std::path::{Path, PathBuf};

const MARKER: &str = "CARGO_MANIFEST_DIR";

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Lines (1-based) of `source` that mention the marker outside an inline
/// `#[cfg(test)] mod name {` block and outside comments.
fn production_mentions(source: &str) -> Vec<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let mut hits = Vec::new();
    // Brace depth inside the current test module; `None` outside one.
    let mut test_depth: Option<i64> = None;
    let mut cfg_test_pending = false;
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(depth) = test_depth.as_mut() {
            *depth += brace_delta(line);
            if *depth <= 0 {
                test_depth = None;
            }
            continue;
        }
        if trimmed == "#[cfg(test)]" {
            cfg_test_pending = true;
            continue;
        }
        if cfg_test_pending && trimmed.starts_with("#[") {
            continue;
        }
        if cfg_test_pending && trimmed.starts_with("mod ") && trimmed.ends_with('{') {
            cfg_test_pending = false;
            let depth = brace_delta(line);
            if depth > 0 {
                test_depth = Some(depth);
            }
            continue;
        }
        cfg_test_pending = false;
        if trimmed.starts_with("//") {
            continue;
        }
        if line.contains(MARKER) {
            hits.push(i + 1);
        }
    }
    hits
}

fn brace_delta(line: &str) -> i64 {
    let open = line.matches('{').count();
    let close = line.matches('}').count();
    i64::try_from(open).unwrap() - i64::try_from(close).unwrap()
}

#[test]
fn no_production_code_reads_the_build_checkout() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut sources = Vec::new();
    rust_sources(&src, &mut sources);
    assert!(sources.len() > 10, "found too few sources under src/");

    let mut violations = Vec::new();
    for path in sources {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with("_tests.rs") || name == "test_support.rs" {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        for line in production_mentions(&source) {
            violations.push(format!("{}:{line}", path.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "{MARKER} in production code: the build checkout does not exist where an \
         installed or copied binary runs. Embed the data at compile time instead \
         (build.rs, include_str!), as #604 did for the bundled rules:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn the_scanner_tells_test_modules_from_production_code() {
    let source = "\
fn prod() { let _ = env!(\"CARGO_MANIFEST_DIR\"); }
// a comment naming CARGO_MANIFEST_DIR is not code
#[cfg(test)]
mod tests {
    fn t() {
        let _ = env!(\"CARGO_MANIFEST_DIR\");
    }
}
fn after() { let _ = env!(\"CARGO_MANIFEST_DIR\"); }
";
    assert_eq!(production_mentions(source), vec![1, 9]);
}
