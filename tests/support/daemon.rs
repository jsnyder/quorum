//! A `quorum daemon` for integration tests, killed when the test ends.
//!
//! The daemon is spawned from a command the caller builds with a helper in
//! `support` (`quorum_std`), so it gets the same sanitised env as every
//! other spawn; `make` is called once per port attempt.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

/// Kills the daemon when the test ends, pass or fail.
pub struct Daemon {
    child: Child,
    pub port: u16,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn free_port() -> u16 {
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

/// Start `quorum daemon` (built by `make`) on a free port, watching
/// `watch_dir`. The port is probed then released, so another process can
/// take it first; the daemon then exits on bind, and this retries on a new
/// port rather than flaking.
pub fn start(make: impl Fn() -> std::process::Command, watch_dir: &Path) -> Daemon {
    for _ in 0..3 {
        let port = free_port();
        if let Some(daemon) = try_start(make(), watch_dir, port) {
            return daemon;
        }
    }
    panic!("daemon did not start on any of three ports");
}

/// `quorum review --daemon <args>` (client `HOME` at `home`) against a
/// daemon of its own that reviews off `cassette`. Returns the client's
/// output and every request the daemon sent the model.
pub fn review_on_cassette(
    home: &Path,
    cassette: &str,
    args: &[&std::ffi::OsStr],
) -> (std::process::Output, Vec<serde_json::Value>) {
    review_on_cassette_with_daemon_env(home, cassette, &[], args)
}

/// [`review_on_cassette`] with `daemon_env` set on the daemon process only
/// (not the client), applied after the sanitised env and the cassette's.
pub fn review_on_cassette_with_daemon_env(
    home: &Path,
    cassette: &str,
    daemon_env: &[(&str, &str)],
    args: &[&std::ffi::OsStr],
) -> (std::process::Output, Vec<serde_json::Value>) {
    let daemon_home = tempfile::tempdir().unwrap();
    super::with_cassette_env(200, cassette, |env| {
        let daemon = start(
            || {
                let mut cmd = super::quorum_std_with_quorum_home(daemon_home.path());
                cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
                cmd.envs(daemon_env.iter().copied());
                cmd
            },
            daemon_home.path(),
        );
        super::quorum(home)
            .arg("review")
            .arg("--daemon")
            .arg("--json")
            .arg("--daemon-port")
            .arg(daemon.port.to_string())
            .args(args)
            .output()
            .unwrap()
    })
}

fn try_start(mut cmd: std::process::Command, watch_dir: &Path, port: u16) -> Option<Daemon> {
    let mut child = cmd
        .args(["daemon", "--port", &port.to_string(), "--watch-dir"])
        .arg(watch_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut daemon = Daemon { child, port };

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
                let status = daemon.child.wait().unwrap();
                eprintln!("daemon exited before listening on {port} ({status}); retrying");
                return None;
            }
        }
        assert!(Instant::now() < deadline, "daemon never listened on {port}");
    }
    while !is_quorum_daemon(port) {
        if let Some(status) = daemon.child.try_wait().unwrap() {
            eprintln!("daemon exited before listening on {port} ({status}); retrying");
            return None;
        }
        assert!(Instant::now() < deadline, "daemon never answered on {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(daemon)
}
