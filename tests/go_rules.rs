//! Issue #694: the bundled Go ast-grep rules run on `.go` files.
//!
//! `ast_grep::ext_to_language` had no `go` arm, so all 18 Go rules loaded and
//! never ran: a `tls.Config{InsecureSkipVerify: true}` reviewed AST-only came
//! back `[]`, exit 0. The fixture test that should have caught it skipped any
//! `rules/<dir>` it could not map, Go included.
mod support;

#[test]
fn a_go_file_is_scanned_by_the_bundled_go_rules() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = work.path().join("tls.go");
    std::fs::write(
        &file,
        "package main\n\nimport \"crypto/tls\"\n\n\
         func config() *tls.Config {\n\treturn &tls.Config{InsecureSkipVerify: true}\n}\n",
    )
    .unwrap();

    let out = support::quorum(home.path())
        .current_dir(work.path())
        .args(["review", "--json", "--skip-context7", "tls.go"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let files: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("json output ({e}):\n{stdout}\nstderr:\n{stderr}"));
    let rule_ids: Vec<(&str, u64)> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter_map(|f| Some((f["rule_id"].as_str()?, f["line_start"].as_u64()?)))
        .collect();
    assert!(
        rule_ids.contains(&("ast-grep:go/tls-insecure-skip", 6)),
        "the Go TLS rule must fire on line 6; got {rule_ids:?}\nstderr:\n{stderr}"
    );
    assert_ne!(out.status.code(), Some(0), "a finding is not a clean run");
}
