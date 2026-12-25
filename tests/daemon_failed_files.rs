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

/// A daemon that goes away stops the run: what it reviewed is kept, and every
/// file left without a review is named, not only the one that was being sent.
#[test]
fn a_daemon_that_goes_away_keeps_finished_reviews_and_names_the_rest() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let finding = serde_json::json!({
        "title": "kept", "description": "d", "severity": "low", "category": "logic",
        "source": "local-ast", "line_start": 1, "line_end": 1, "evidence": [], "similar_precedent": [],
    });
    let review = serde_json::json!({"findings": [finding], "cache_hit": false}).to_string();
    // Answers the health check and one review, then is gone. Not joined: a
    // client that never calls must fail the asserts below, not hang here.
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for body in ["ok", &review] {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            // The health check has no body; the review's ends in `}`.
            while !(request.ends_with(b"\r\n\r\n") && request.starts_with(b"GET")
                || request.ends_with(b"}"))
            {
                match s.read(&mut chunk) {
                    Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let files = ["a.rs", "b.rs", "c.rs"].map(|n| dir.path().join(n));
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
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let json: Value = serde_json::from_slice(&out.stdout).expect("JSON even so");
    assert_eq!(json[1]["title"], "kept", "{json}\n{stderr}");
    let failed = json[0]["_meta"]["incomplete"]["files_failed"]
        .as_array()
        .unwrap();
    assert_eq!(failed.len(), 2, "{failed:?}");
    for (label, file) in failed.iter().zip(&files[1..]) {
        let label = label.as_str().unwrap();
        assert!(label.starts_with(&file.display().to_string()), "{label}");
    }
    assert!(stderr.contains("c.rs: not reviewed"), "{stderr}");
}
