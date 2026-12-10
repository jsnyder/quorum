//! #758: the user rules dir is configuration. Any error reading it other
//! than "not there" must fail the run, not silently drop every user rule.
#![cfg(unix)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Restores the mode on drop so `TempDir` can delete the tree.
struct Unreadable(PathBuf);

impl Unreadable {
    fn new(dir: &Path) -> Self {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        Unreadable(dir.to_path_buf())
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn an_unreadable_user_rules_dir_fails_the_review_with_exit_3() {
    let home = TempDir::new().unwrap();
    let rules = home.path().join("rules");
    std::fs::create_dir_all(rules.join("rust")).unwrap();
    let _guard = Unreadable::new(&rules);
    if std::fs::read_dir(&rules).is_ok() {
        // root (or a filesystem that ignores modes) can read it anyway.
        eprintln!("skipping: permissions are not enforced for this user");
        return;
    }

    let out = support::quorum_with_quorum_home(home.path())
        .args(["review", "--json", "tests/fixtures/rust/clean.rs"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "unreadable user rules are a tool error; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("user rules"),
        "stderr must name the user rules dir; got:\n{stderr}"
    );
}

#[test]
fn a_missing_user_rules_dir_is_fine() {
    let home = TempDir::new().unwrap();
    let out = support::quorum_with_quorum_home(home.path())
        .args(["review", "--json", "tests/fixtures/rust/clean.rs"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn review_clean_rs(home: &Path) -> (Option<i32>, String) {
    let out = support::quorum_with_quorum_home(home)
        .args(["review", "--json", "tests/fixtures/rust/clean.rs"])
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// CodeRabbit on #779: an invalid metadata block in a user rule was
/// defaulted, so a rule asking for `judge: required` loaded without it.
#[test]
fn a_user_rule_with_invalid_metadata_fails_the_review_with_exit_3() {
    let home = TempDir::new().unwrap();
    let rust = home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rust).unwrap();
    std::fs::write(
        rust.join("odd-meta.yml"),
        "id: odd-meta\nlanguage: Rust\nseverity: warning\nmessage: m\n\
         rule:\n  pattern: todo!()\nmetadata:\n  precision: nonsense\n  judge: required\n",
    )
    .unwrap();

    let (code, stderr) = review_clean_rs(home.path());

    assert_eq!(code, Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("odd-meta.yml") && stderr.contains("metadata block is invalid"),
        "stderr:\n{stderr}"
    );
}

/// Codex on #779: metadata is validated per YAML document, so an invalid
/// block in the second rule of a multi-document file is still caught.
#[test]
fn invalid_metadata_in_a_later_document_fails_the_review_with_exit_3() {
    let home = TempDir::new().unwrap();
    let rust = home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rust).unwrap();
    std::fs::write(
        rust.join("pair.yml"),
        "id: pair-ok\nlanguage: Rust\nseverity: warning\nmessage: m\n\
         rule:\n  pattern: todo!()\n\
         ---\n\
         id: pair-odd\nlanguage: Rust\nseverity: warning\nmessage: m\n\
         rule:\n  pattern: unimplemented!()\nmetadata:\n  precision: nonsense\n",
    )
    .unwrap();

    let (code, stderr) = review_clean_rs(home.path());

    assert_eq!(code, Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("pair.yml") && stderr.contains("metadata block is invalid"),
        "stderr:\n{stderr}"
    );
}

/// #145 keeps the bundled rule when a user copy reuses its id (a user who
/// copied a rule to customise it must not start failing reviews); #758 makes
/// the skipped copy visible.
#[test]
fn a_user_copy_of_a_bundled_rule_is_skipped_with_a_note() {
    let home = TempDir::new().unwrap();
    let rust = home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rust).unwrap();
    std::fs::copy(
        "rules/rust/expect-empty-message.yml",
        rust.join("expect-empty-message.yml"),
    )
    .unwrap();

    let (code, stderr) = review_clean_rs(home.path());

    assert_eq!(code, Some(0), "stderr:\n{stderr}");
    assert!(
        stderr.contains("note: user rule") && stderr.contains("expect-empty-message"),
        "stderr:\n{stderr}"
    );
}

/// The #120 guard refuses a symlinked rules root; #758 makes the refusal
/// visible and fatal instead of a hidden `tracing::warn`.
#[test]
fn a_symlinked_user_rules_dir_is_refused_with_exit_3() {
    let home = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    std::fs::create_dir_all(elsewhere.path().join("rust")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), home.path().join("rules")).unwrap();

    let (code, stderr) = review_clean_rs(home.path());

    assert_eq!(code, Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("is a symlink"), "stderr:\n{stderr}");
}

/// A mode-000 language dir under the user root dropped all of that
/// language's user rules behind a `let Ok(..) = read_dir else { continue }`.
#[test]
fn an_unreadable_user_rules_language_dir_fails_the_review_with_exit_3() {
    let home = TempDir::new().unwrap();
    let rust = home.path().join("rules").join("rust");
    std::fs::create_dir_all(&rust).unwrap();
    let _guard = Unreadable::new(&rust);
    if std::fs::read_dir(&rust).is_ok() {
        eprintln!("skipping: permissions are not enforced for this user");
        return;
    }

    let (code, stderr) = review_clean_rs(home.path());

    assert_eq!(code, Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains(&rust.display().to_string()),
        "stderr must name the language dir; got:\n{stderr}"
    );
}

/// Codex on #779: with QUORUM_HOME at the project, the project's `rules/` is
/// also the user rules root. The project pass loaded it leniently and the
/// shared-root dedupe then skipped the user pass, so a malformed user rule
/// was skipped and the review exited 0. The shared root is the user's, and
/// gets the user root's strictness.
#[test]
fn a_project_rules_dir_that_is_the_user_root_is_loaded_strictly() {
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"p\"\n",
    )
    .unwrap();
    let rust_rules = project.path().join("rules").join("rust");
    std::fs::create_dir_all(&rust_rules).unwrap();
    std::fs::write(rust_rules.join("bad.yml"), "not: valid: yaml: rule:").unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::copy("tests/fixtures/rust/clean.rs", src.join("lib.rs")).unwrap();

    // Run from the project with a relative path, as a user would: the
    // project root is then `.`, and `./rules` is the user root spelled
    // differently.
    let out = support::quorum_with_quorum_home(project.path())
        .current_dir(project.path())
        .args(["review", "--json", "src/lib.rs"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("cannot load user rules") && stderr.contains("bad.yml"),
        "stderr:\n{stderr}"
    );
}
