//! #758: an unreadable feedback store must fail a daemon review, not yield an
//! uncalibrated one. The handler used `load_all().unwrap_or_default()`, so a
//! corrupt `feedback.jsonl` reviewed with no feedback and no signal. A state
//! dir with no feedback yet (a fresh install) is not unreadable: it is no
//! feedback.

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Output;
use std::time::Duration;
use tempfile::TempDir;

/// Start the daemon with `HOME` at `home` and `QUORUM_HOME` at `quorum_home`
/// (which need not exist).
fn start_daemon(home: &Path, quorum_home: &Path) -> (support::daemon::Daemon, u16) {
    let daemon = support::daemon::start(
        || {
            let mut cmd = support::quorum_std(home);
            cmd.env("QUORUM_HOME", quorum_home);
            cmd
        },
        home,
    );
    let port = daemon.port;
    (daemon, port)
}

fn review_via_daemon(port: u16) -> Output {
    let client_home = TempDir::new().unwrap();
    let file = client_home.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    support::quorum_with_quorum_home(client_home.path())
        .args([
            "review",
            "--daemon",
            "--json",
            "--daemon-port",
            &port.to_string(),
            file.to_str().unwrap(),
        ])
        .output()
        .unwrap()
}

#[test]
fn unreadable_feedback_store_fails_the_daemon_review_with_the_reason() {
    let daemon_home = TempDir::new().unwrap();
    // Not valid UTF-8: `load_all` cannot read it at all, which is different
    // from a malformed line (those are skipped and counted).
    std::fs::write(
        daemon_home.path().join("feedback.jsonl"),
        b"\xff\xfe not utf-8\n",
    )
    .unwrap();
    let (_daemon, port) = start_daemon(daemon_home.path(), daemon_home.path());

    let output = review_via_daemon(port);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "a review that could not load feedback is a tool error; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Failed to read feedback file"),
        "the daemon's reason must reach the user; stderr:\n{stderr}"
    );
}

/// Codex on #779: a daemon whose state dir does not exist yet (a fresh
/// install) returned 500 on every review once the store error stopped being
/// swallowed. No state dir is no feedback, not an unreadable store.
#[test]
fn a_daemon_on_a_state_dir_that_does_not_exist_yet_reviews_normally() {
    let home = TempDir::new().unwrap();
    let fresh = home.path().join("not-created-yet");
    assert!(!fresh.exists());
    let (_daemon, port) = start_daemon(home.path(), &fresh);
    assert!(
        fresh.is_dir(),
        "the daemon creates its state dir at startup, as the CLI does"
    );

    let output = review_via_daemon(port);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Send `GET <path>` to the daemon and return the raw HTTP response.
fn http_get(port: u16, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

/// #774: `/stats` counted the store with `count().unwrap_or(0)`, so a store
/// it could not read reported `"feedback_count":0`, the same answer as a
/// fresh install. It is an error with the reason, as `/review` is (#758).
#[test]
fn unreadable_feedback_store_fails_daemon_stats_with_the_reason() {
    let daemon_home = TempDir::new().unwrap();
    std::fs::write(
        daemon_home.path().join("feedback.jsonl"),
        b"\xff\xfe not utf-8\n",
    )
    .unwrap();
    let (_daemon, port) = start_daemon(daemon_home.path(), daemon_home.path());

    let response = http_get(port, "/stats");

    assert!(
        response.starts_with("HTTP/1.1 500"),
        "an unreadable store is a server error, not a count of 0; response:\n{response}"
    );
    assert!(
        response.contains("Could not load feedback store")
            && response.contains("Failed to read feedback file"),
        "the reason must reach the caller; response:\n{response}"
    );
    assert!(
        !response.contains("feedback_count"),
        "no count may be reported for a store that was not read; response:\n{response}"
    );
}

/// The other side of #774: a readable store still reports its count, so the
/// error above is not an endpoint that always fails.
#[test]
fn daemon_stats_reports_the_feedback_count_of_a_readable_store() {
    let daemon_home = TempDir::new().unwrap();
    let (_daemon, port) = start_daemon(daemon_home.path(), daemon_home.path());

    let response = http_get(port, "/stats");

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "response:\n{response}"
    );
    assert!(
        response.contains("\"feedback_count\":0"),
        "response:\n{response}"
    );
}
