//! Local context injection through the binary (#877).
//!
//! From v0.25.0 the injector compared `inject_min_score` (0.80) with the
//! multi-source fusion score (at most about 0.03), so no review ever carried
//! retrieved context. These tests run `quorum review` against a
//! checked-in index of `tests/fixtures/context/repos/mini-rust` and look at
//! what reached the model.
//!
//! The index was built with the 384-dim `HashEmbedder` the review path falls
//! back to under `QUORUM_DISABLE_EMBEDDINGS`, which `tests/support` sets.
//! Regenerate it with
//! `cargo test --bin quorum regenerate_mini_rust_index_fixture -- --ignored`.

mod support;

use std::path::{Path, PathBuf};

/// The sandbox tag `review::build_review_prompt` wraps an injected block in.
const INJECTED: &str = "<referenced_context>";

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/context")
        .join(rel)
}

/// `$HOME/.quorum` with the mini-rust index and a `sources.toml` whose
/// `[context]` sets only `auto_inject` and a recency floor of 1.0. The floor
/// keeps the checked-in index from decaying with age; every other threshold
/// is the shipped default, `inject_min_score` 0.80 and multi-source on.
fn state_dir_with_index(home: &Path, auto_inject: bool) {
    let state = home.join(".quorum");
    let dest = state.join("sources/mini-rust");
    std::fs::create_dir_all(&dest).unwrap();
    let src = fixture("home-mini-rust/sources/mini-rust");
    for name in ["index.db", "chunks.jsonl"] {
        std::fs::copy(src.join(name), dest.join(name))
            .unwrap_or_else(|e| panic!("fixture {name}: {e}"));
    }
    std::fs::write(
        state.join("sources.toml"),
        format!(
            "[context]\nauto_inject = {auto_inject}\nrerank_recency_floor = 1.0\n\n\
             [[source]]\nname = \"mini-rust\"\nkind = \"rust\"\npath = {:?}\n",
            fixture("repos/mini-rust").display().to_string()
        ),
    )
    .unwrap();
}

/// A file that calls the indexed `verify_token`.
fn caller(dir: &Path) -> PathBuf {
    let file = dir.join("handler.rs");
    std::fs::write(
        &file,
        "use mini_rust::{verify_token, Claims, AuthError, VerifyOpts};\n\n\
         pub fn handle(bearer: &str) -> Result<Claims, AuthError> {\n    \
         verify_token(bearer, VerifyOpts { allow_expired: false })\n}\n",
    )
    .unwrap();
    file
}

fn review_bodies(home: &Path, file: &Path) -> (std::process::Output, Vec<String>) {
    let (out, sent) = support::with_cassette(home, "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--skip-context7")
            .arg("--axes")
            .arg("correctness")
            .arg(file)
            .output()
            .unwrap()
    });
    let bodies = sent.iter().map(|b| b.to_string()).collect();
    (out, bodies)
}

#[test]
fn a_review_with_an_indexed_source_injects_the_called_definition() {
    let home = tempfile::tempdir().unwrap();
    state_dir_with_index(home.path(), true);
    let proj = tempfile::tempdir().unwrap();
    let file = caller(proj.path());

    let (out, bodies) = review_bodies(home.path(), &file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "a normal exit: {:?}\n{stderr}",
        out.status
    );
    assert!(!bodies.is_empty(), "no model call was made:\n{stderr}");
    assert!(
        bodies
            .iter()
            .any(|b| b.contains(INJECTED) && b.contains("pub fn verify_token")),
        "no request carried the indexed definition of verify_token:\n{stderr}"
    );
}

/// `auto_inject = false` in `sources.toml` is the off switch: the same index
/// and file, and nothing is injected.
#[test]
fn auto_inject_false_injects_nothing() {
    let home = tempfile::tempdir().unwrap();
    state_dir_with_index(home.path(), false);
    let proj = tempfile::tempdir().unwrap();
    let file = caller(proj.path());

    let (out, bodies) = review_bodies(home.path(), &file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!bodies.is_empty(), "no model call was made:\n{stderr}");
    assert!(
        bodies.iter().all(|b| !b.contains(INJECTED)),
        "auto_inject = false still injected context"
    );
}
