//! #758: an unreadable feedback store must fail a daemon review, not yield an
//! uncalibrated one. The handler used `load_all().unwrap_or_default()`, so a
//! corrupt `feedback.jsonl` reviewed with no feedback and no signal. A state
//! dir with no feedback yet (a fresh install) is not unreadable: it is no
//! feedback.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Kills the daemon when the test ends, pass or fail.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// True when the process on `port` is a quorum daemon: its `/health` body
/// carries quorum's own fields. A bare TCP connect cannot tell the daemon
/// from another process that took the port after `free_port` released it.
fn is_quorum_daemon(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.starts_with("HTTP/1.1 200")
        && response.contains("\"cache_size\"")
        && response.contains("\"cache_misses\"")
}

/// Start the daemon on a free port with `HOME` at `home` and `QUORUM_HOME` at
/// `quorum_home` (which need not exist). The port is probed then released,
/// so another process can take it first; the daemon then exits on bind, and
/// this retries on a new port rather than flaking.
fn start_daemon(home: &Path, quorum_home: &Path) -> (Daemon, u16) {
    for _ in 0..3 {
        let port = free_port();
        if let Some(daemon) = try_start_daemon(home, quorum_home, port) {
            return (daemon, port);
        }
    }
    panic!("daemon did not start on any of three ports");
}

fn try_start_daemon(home: &Path, quorum_home: &Path, port: u16) -> Option<Daemon> {
    let mut child = support::quorum_std(home)
        .env("QUORUM_HOME", quorum_home)
        .args([
            "daemon",
            "--port",
            &port.to_string(),
            "--watch-dir",
            home.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut daemon = Daemon(child);

    // A health probe alone cannot tell this daemon from another quorum
    // daemon (another test's) that took the released port first. This
    // daemon prints "Listening on http://127.0.0.1:<port>" only after its
    // own bind succeeded, so that line is the proof the port is ours.
    // The reader thread keeps draining stderr so the daemon never blocks.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let listening = format!("Listening on http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) if line.contains(&listening) => break,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            // stderr closed: the daemon exited (bind failed, port taken).
            Err(RecvTimeoutError::Disconnected) => {
                let status = daemon.0.wait().unwrap();
                eprintln!("daemon exited before listening on {port} ({status}); retrying");
                return None;
            }
        }
        assert!(Instant::now() < deadline, "daemon never listened on {port}");
    }
    while !is_quorum_daemon(port) {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            eprintln!("daemon exited before listening on {port} ({status}); retrying");
            return None;
        }
        assert!(Instant::now() < deadline, "daemon never answered on {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(daemon)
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
