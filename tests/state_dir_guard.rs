//! Issue #716: only `src/state_dir.rs` reads `HOME` to locate quorum state.
//!
//! `QUORUM_HOME` is supposed to relocate every piece of state. It did not,
//! because the pipeline, the daemon, the context CLI and the model cache each
//! read `HOME` themselves: user ast-grep rules and `judge_cache.jsonl` kept
//! coming from the real `~/.quorum` with `QUORUM_HOME` set (#716), and pipeline
//! unit tests loaded the developer's real rules (#558). Each was a per-path
//! "remember to use quorum_dir()" that someone forgot.
//!
//! This guard makes the resolver a chokepoint: a `"HOME"` or `"USERPROFILE"`
//! string literal anywhere under `src/` outside the allowlist fails here. That
//! catches `env::var("HOME")`, `env::var_os("HOME")` and a lookup closure
//! called with `"HOME"`, which a narrower `env::var("HOME")` match would miss.
//!
//! Scope: source text, so it catches the ordinary mistake and not a determined
//! evasion -- the same ceiling as `tests/no_env_mutation.rs`.

use std::path::Path;

const MARKERS: &[&str] = &["\"HOME\"", "\"USERPROFILE\""];

/// Files allowed to contain the markers, relative to `src/`, each with the
/// reason. Keep it short: an entry without a reason is a guard that has
/// stopped guarding.
const ALLOWED: &[(&str, &str)] = &[
    (
        "state_dir.rs",
        "the resolver itself; every other site goes through it",
    ),
    (
        "storage.rs",
        "test-only `refuse_real_home` (#503) must compare against the REAL \
         `$HOME/.quorum` -- routing it through the resolver would let \
         QUORUM_HOME redirect the very path it exists to refuse",
    ),
];

fn rust_sources(dir: &Path, root: &Path, out: &mut Vec<(String, std::path::PathBuf)>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            rust_sources(&path, root, out);
            continue;
        }
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push((rel, path));
    }
}

#[test]
fn only_the_state_dir_resolver_reads_home() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut sources = Vec::new();
    rust_sources(&src, &src, &mut sources);
    assert!(
        sources.iter().any(|(rel, _)| rel == "state_dir.rs"),
        "src/state_dir.rs not found -- the guard would pass vacuously"
    );

    let mut offenders = Vec::new();
    for (rel, path) in &sources {
        if ALLOWED.iter().any(|(f, _)| f == rel) {
            continue;
        }
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        for (i, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if let Some(m) = MARKERS.iter().find(|m| line.contains(*m)) {
                offenders.push(format!("{rel}:{} contains {m}", i + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "Only src/state_dir.rs may read HOME/USERPROFILE (#716).\n\n\
         Every quorum state path must resolve through \
         `quorum::state_dir::quorum_dir()` so QUORUM_HOME relocates all of it. \
         A file that is the user's own rather than quorum state (like \
         ~/.context7_key) uses `state_dir::user_home()`.\n\n\
         Offending sites:\n  {}",
        offenders.join("\n  ")
    );
}

/// The allowlist names real files. A stale entry would silently exempt
/// whatever file next takes that name.
#[test]
fn every_allowlisted_file_exists() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for (f, _) in ALLOWED {
        assert!(src.join(f).is_file(), "allowlisted src/{f} does not exist");
    }
}
