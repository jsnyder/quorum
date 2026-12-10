//! Issue #604: the bundled ast-grep rules are part of the binary.
//!
//! They used to be read at runtime from the build checkout's `rules/`, so a
//! binary anywhere else had none. Here the binary is placed in a fresh
//! directory, run from a working directory with no `rules/`, with an empty
//! `HOME`, and must still flag what a bundled rule flags.
//!
//! On its own this test cannot tell an embedded rule from one read out of the
//! checkout, which exists wherever tests run; `tests/no_build_dir_reads.rs`
//! closes that half.
mod support;

#[test]
fn a_relocated_binary_with_no_rules_on_disk_still_runs_the_bundled_rules() {
    let bin_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    // A file the bundled `subprocess-shell-true` rule flags.
    let file = work.path().join("run.py");
    std::fs::write(
        &file,
        "import subprocess\n\n\ndef run(cmd):\n    subprocess.run(cmd, shell=True, check=True)\n",
    )
    .unwrap();
    assert!(!work.path().join("rules").exists());

    let out = support::quorum_relocated(home.path(), bin_dir.path())
        .current_dir(work.path())
        .args(["review", "--json", "--skip-context7", "run.py"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let files: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("json output ({e}):\n{stdout}\nstderr:\n{stderr}"));
    let rule_ids: Vec<&str> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter_map(|f| f["rule_id"].as_str())
        .collect();
    assert!(
        rule_ids.contains(&"ast-grep:python/subprocess-shell-true"),
        "the bundled rule must fire from a relocated binary; got {rule_ids:?}\nstderr:\n{stderr}"
    );
}
