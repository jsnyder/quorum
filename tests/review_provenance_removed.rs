//! #797: `review --provenance` was parsed but read by no code path, so it
//! did nothing and said nothing. It is removed: the parser now rejects it.

mod support;

#[test]
fn review_provenance_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("a.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--provenance"])
        .arg(&file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a usage error, from the parser: {stderr}"
    );
    assert!(stderr.contains("--provenance"), "names the flag: {stderr}");
}
