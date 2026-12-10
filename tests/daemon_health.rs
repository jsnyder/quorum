mod support;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[test]
fn unhealthy_daemon_is_reported_without_false_fallback_message() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request);
        let body = "unhealthy";
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        stream.flush().unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
    });

    let home = TempDir::new().unwrap();
    let file = home.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let output = support::quorum_with_quorum_home(home.path())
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
    server.join().unwrap();

    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Daemon health check returned 503"),
        "health status should be reported; got:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "Daemon is running on port {port} but reported an unhealthy status"
        )),
        "a response proves the daemon is running; got:\n{stderr}"
    );
    assert!(
        !stderr.contains("Daemon not running") && !stderr.contains("Falling back to local review"),
        "health failure must not claim the daemon is stopped or that local review ran; got:\n{stderr}"
    );
}

/// The next connection on `listener`, or `None` after `limit`. Accepted
/// streams get a read timeout too, so no wait in a test server is unbounded.
fn accept_within(listener: &TcpListener, limit: Duration) -> Option<TcpStream> {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + limit;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(limit)).unwrap();
                return Some(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    }
}

/// Quorum CI on #779: a daemon that sends an error status and then stalls
/// on the body must not hang the client. The daemon client's timeout
/// (QUORUM_HTTP_TIMEOUT, else reqwest's 30 s) bounds every body read, so the
/// read fails and the status is still reported. Set to 1 s here so the test
/// takes about a second; this is also the test that proves the env var
/// reaches the daemon client.
#[test]
fn a_daemon_error_body_that_stalls_does_not_hang_the_client() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    // Every wait in the server is bounded, so a client that exits early
    // (before the second request) cannot leave this thread, and `join`,
    // blocked forever: the server gives up, and the assertions below report
    // what the client did.
    let server = thread::spawn(move || {
        // /health
        let Some(mut stream) = accept_within(&listener, Duration::from_secs(20)) else {
            return;
        };
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request);
        let body =
            r#"{"status":"ok","version":"x","cache_size":0,"cache_hits":0,"cache_misses":0}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        stream.flush().unwrap();
        drop(stream);
        // /review: headers promise a body that never comes.
        let Some(mut stream) = accept_within(&listener, Duration::from_secs(20)) else {
            return;
        };
        let _ = stream.read(&mut request);
        write!(
            stream,
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\n\r\npartial"
        )
        .unwrap();
        stream.flush().unwrap();
        // Hold the connection open until the client has given up.
        let _ = release_rx.recv_timeout(Duration::from_secs(120));
    });

    let home = TempDir::new().unwrap();
    let file = home.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let started = Instant::now();
    let output = support::quorum_with_quorum_home(home.path())
        .env("QUORUM_HTTP_TIMEOUT", "1")
        .args([
            "review",
            "--daemon",
            "--json",
            "--daemon-port",
            &port.to_string(),
            file.to_str().unwrap(),
        ])
        .timeout(Duration::from_secs(20))
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let _ = release_tx.send(());
    server.join().unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("Daemon returned 500"),
        "the status is reported even when the body cannot be read; got:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "QUORUM_HTTP_TIMEOUT=1 must bound the stalled body read; took {elapsed:?}"
    );
}
