//! #843: a review with library hints and no Context7 key goes ahead without
//! library docs (the documented default for a missing optional input) and
//! says so on stderr, once per run rather than once per file or axis.

mod support;

#[test]
fn a_review_without_a_context7_key_says_so_once() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n\n[dependencies]\nsqlx = \"0.8\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj.path().join("src")).unwrap();
    let source = "use sqlx::PgPool;\nuse sqlx::query_as;\n\npub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";
    let a = proj.path().join("src").join("a.rs");
    let b = proj.path().join("src").join("b.rs");
    std::fs::write(&a, source).unwrap();
    std::fs::write(&b, source).unwrap();
    let home = tempfile::tempdir().unwrap();

    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--axes")
            .arg("correctness,security")
            .arg(&a)
            .arg(&b)
            .output()
            .unwrap()
    });
    assert_eq!(sent.len(), 4, "two files, two axes");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .matches("Context7: no API key; reviewing without library docs")
            .count(),
        1,
        "the missing key is announced once per run:\n{stderr}"
    );
    assert_ne!(out.status.code(), Some(3), "not a tool error:\n{stderr}");
}
