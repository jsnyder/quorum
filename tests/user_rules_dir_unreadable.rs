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
