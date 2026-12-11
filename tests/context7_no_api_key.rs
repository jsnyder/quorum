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
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "a normal exit, not a tool error or a crash: {:?}\n{stderr}",
        out.status
    );
}

/// A detected framework with no key is still not fatal: the missing key is
/// the documented default, so the axes keep their context and the run says
/// why there are no docs.
#[test]
fn a_framework_without_a_context7_key_is_reviewed_with_its_context() {
    let proj = tempfile::tempdir().unwrap();
    let subject = proj.path().join("automations.yaml");
    std::fs::write(
        &subject,
        "- alias: Door\n  trigger:\n    - platform: state\n      entity_id: binary_sensor.door\n  action:\n    - service: light.turn_on\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--framework")
            .arg("home-assistant")
            .arg("--axes")
            .arg("correctness")
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("context for the axes unavailable"),
        "a missing key must not cost the axes their context:\n{stderr}"
    );
    assert_eq!(
        stderr
            .matches("Context7: no API key; reviewing without library docs")
            .count(),
        1,
        "{stderr}"
    );
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "a normal exit: {:?}\n{stderr}",
        out.status
    );
}
