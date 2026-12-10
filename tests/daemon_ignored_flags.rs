//! #792: a review flag the `--daemon` path does not honour is refused with
//! exit 3 before any request, naming every such flag in one message. It used
//! to be dropped: `review --daemon --judge` ran without the judge and did not
//! say so.

mod support;

use std::net::TcpListener;
use tempfile::TempDir;

/// `quorum review --daemon <extra> input.rs` against a port nothing but this
/// listener holds. Returns the exit code, stderr, and whether the client
/// opened a connection to the "daemon" at all.
fn review_daemon_with(extra: &[&str]) -> (Option<i32>, String, bool) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let home = TempDir::new().unwrap();
    let file = home.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let port_arg = port.to_string();
    let mut args = vec!["review", "--daemon", "--json", "--daemon-port", &port_arg];
    args.extend_from_slice(extra);
    args.push(file.to_str().unwrap());
    let output = support::quorum(home.path()).args(&args).output().unwrap();

    // The client has exited, so any connection it made is already queued
    // on the listener: a non-blocking accept sees it.
    listener.set_nonblocking(true).unwrap();
    let connected = match listener.accept() {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(e) => panic!("accept failed: {e}"),
    };
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        connected,
    )
}

#[test]
fn daemon_with_judge_is_refused_before_any_request() {
    let (code, stderr, connected) = review_daemon_with(&["--judge"]);
    assert_eq!(code, Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("--judge"),
        "the refusal must name --judge; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("drop --daemon"),
        "the refusal must give the way out; stderr:\n{stderr}"
    );
    assert!(
        !connected,
        "no request may reach the daemon once a flag is refused; stderr:\n{stderr}"
    );
}

#[test]
fn every_refused_flag_is_named_in_one_message() {
    let (code, stderr, connected) = review_daemon_with(&["--judge", "--deep", "--parallel", "2"]);
    assert_eq!(code, Some(3), "stderr:\n{stderr}");
    let line = stderr
        .lines()
        .find(|l| l.contains("--judge"))
        .unwrap_or_else(|| panic!("no line names --judge; stderr:\n{stderr}"));
    for flag in ["--deep", "--parallel"] {
        assert!(
            line.contains(flag),
            "{flag} must be named on the same line as --judge; stderr:\n{stderr}"
        );
    }
    assert!(!connected, "stderr:\n{stderr}");
}
