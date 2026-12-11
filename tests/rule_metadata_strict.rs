//! #820: an unknown rule metadata value is a load error in every rules root,
//! not only the user root (#758). A project rule with
//! `judge: suppress_if_matched` used to load with the default `judge: skip`.
mod support;

#[test]
fn a_project_rule_with_an_unknown_judge_value_fails_the_review_with_exit_3() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("Cargo.toml"), "").unwrap();
    let rust = project.path().join("rules").join("rust");
    std::fs::create_dir_all(&rust).unwrap();
    std::fs::write(
        rust.join("odd-judge.yml"),
        "id: odd-judge\nlanguage: Rust\nseverity: warning\nmessage: m\n\
         rule:\n  pattern: todo!()\nmetadata:\n  judge: suppress_if_matched\n",
    )
    .unwrap();
    let file = project.path().join("lib.rs");
    std::fs::write(&file, "pub fn f() -> u32 {\n    1\n}\n").unwrap();

    let out = support::quorum(home.path())
        .args(["review", "--json"])
        .arg(&file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("odd-judge.yml") && stderr.contains("suppress_if_matched"),
        "stderr must name the file and the value:\n{stderr}"
    );
}
