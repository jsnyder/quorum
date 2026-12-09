//! Fail fast (#753): a file that fails to review makes the run exit 3 even
//! when other files have findings, and the JSON says which file failed.
mod support;

#[test]
fn a_failed_file_exits_3_and_is_recorded_even_with_findings_elsewhere() {
    let tmp = tempfile::tempdir().unwrap();
    let good = tmp.path().join("good.py");
    std::fs::write(&good, "def f(p):\n    return open(p).read()\n").unwrap();
    let missing = tmp.path().join("missing.py");
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--json"])
        .arg(&good)
        .arg(&missing)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let arr = v.as_array().unwrap();
    // The good file's findings are still reported.
    assert!(
        arr.iter()
            .any(|f| f["file"].as_str().is_some_and(|p| p.ends_with("good.py"))),
        "{stdout}"
    );
    let failed = arr
        .iter()
        .find_map(|e| e["_meta"]["incomplete"]["files_failed"].as_array())
        .unwrap_or_else(|| panic!("no files_failed in _meta: {stdout}"));
    assert!(
        failed
            .iter()
            .any(|f| f.as_str().unwrap_or("").contains("missing.py")),
        "{stdout}"
    );
}

/// Every file failed: still exit 3 through the same path that writes the
/// JSON (and posts to a PR), with the failure recorded.
#[test]
fn all_files_failed_exits_3_with_the_failure_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing.py");
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--json"])
        .arg(&missing)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .any(|e| e["_meta"]["incomplete"]["files_failed"][0]
                .as_str()
                .is_some_and(|f| f.contains("missing.py"))),
        "{stdout}"
    );
}
