//! #795: under `--daemon`, a file without a review is named in the JSON's
//! `_meta.incomplete.files_failed`, as without it. It was only on stderr, so
//! a partial review read as a complete one.
mod support;

use serde_json::Value;

fn review(files: &[&std::path::Path]) -> (Option<i32>, Vec<Value>) {
    let home = tempfile::tempdir().unwrap();
    let args: Vec<_> = files.iter().map(|f| f.as_os_str()).collect();
    let (out, _) = support::daemon::review_on_cassette(home.path(), "rust_unwrap_finding", &args);
    let json = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("not JSON: {e}\n{}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code(), json)
}

#[test]
fn a_file_the_daemon_run_could_not_review_is_named_in_the_json() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("a.rs");
    std::fs::write(
        &good,
        "pub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let missing = dir.path().join("missing.rs");

    let (code, json) = review(&[&missing, &good]);
    assert_eq!(code, Some(3));
    let failed = &json[0]["_meta"]["incomplete"]["files_failed"];
    assert_eq!(failed.as_array().map(Vec::len), Some(1), "{json:?}");
    let failed = failed[0].as_str().unwrap();
    assert!(
        failed.starts_with(&format!("{}: ", missing.display())),
        "{failed}"
    );
    assert!(json[1]["title"].is_string(), "the other file: {json:?}");

    // A complete run is the findings alone, as before.
    let (_, json) = review(&[&good]);
    assert!(!json.is_empty());
    assert!(json.iter().all(|f| f["title"].is_string()), "{json:?}");
}

/// A daemon that goes away stops the run, and every file it left without a
/// review is named, not only the one that was being sent.
#[test]
fn files_after_the_daemon_went_away_are_named_too() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Answers the health check, then is gone.
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut s, _) = listener.accept().unwrap();
        let _ = s.read(&mut [0; 4096]).unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let files = ["a.rs", "b.rs"].map(|n| dir.path().join(n));
    for f in &files {
        std::fs::write(f, "fn f() {}\n").unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--daemon", "--json", "--daemon-port"])
        .arg(port.to_string())
        .args(&files)
        .output()
        .unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let json: Value = serde_json::from_slice(&out.stdout).expect("JSON even so");
    let failed = json[0]["_meta"]["incomplete"]["files_failed"]
        .as_array()
        .unwrap();
    assert_eq!(failed.len(), 2, "{failed:?}");
    for (label, file) in failed.iter().zip(&files) {
        let label = label.as_str().unwrap();
        assert!(label.starts_with(&file.display().to_string()), "{label}");
    }
}
