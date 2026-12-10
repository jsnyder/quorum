//! #758: an unreadable feedback store must fail a daemon review, not yield an
//! uncalibrated one. The handler used `load_all().unwrap_or_default()`, so a
//! corrupt `feedback.jsonl` reviewed with no feedback and no signal.

mod support;

use std::net::{TcpListener, TcpStream};
use std::process::{Child, Stdio};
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

/// Start the daemon on a free port. The port is probed then released, so
/// another process can take it first; the daemon then exits on bind, and
/// this retries on a new port rather than flaking.
fn start_daemon(quorum_home: &std::path::Path) -> (Daemon, u16) {
    for _ in 0..3 {
        let port = free_port();
        if let Some(daemon) = try_start_daemon(quorum_home, port) {
            return (daemon, port);
        }
    }
    panic!("daemon did not start on any of three ports");
}

fn try_start_daemon(quorum_home: &std::path::Path, port: u16) -> Option<Daemon> {
    let child = support::quorum_std_with_quorum_home(quorum_home)
        .args([
            "daemon",
            "--port",
            &port.to_string(),
            "--watch-dir",
            quorum_home.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut daemon = Daemon(child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            eprintln!("daemon exited before listening on {port} ({status}); retrying");
            return None;
        }
        assert!(Instant::now() < deadline, "daemon never listened on {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(daemon)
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
    let (_daemon, port) = start_daemon(daemon_home.path());

    let client_home = TempDir::new().unwrap();
    let file = client_home.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let output = support::quorum_with_quorum_home(client_home.path())
        .args([
            "review",
            "--daemon",
            "--json",
            "--daemon-port",
            &port.to_string(),
            file.to_str().unwrap(),
        ])
        .output()
        .unwrap();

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
