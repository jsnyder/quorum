//! `QUORUM_BYPASS_PROXY_CACHE` (and `--no-cache`) on every path that builds a
//! reviewer client.
//!
//! - The MCP server honours the variable, as the CLI and the daemon do. It
//!   used to build its client without ever reading it, so an A/B run through
//!   `quorum serve` replayed the proxy's cached answers (#873).
//! - An unrecognised value is exit 3 naming the variable before any request.
//!   It used to be read as "off", silently: `QUORUM_BYPASS_PROXY_CACHE=TRUE`
//!   left the cache on.
//!
//! The bypass is visible on the wire as `"cache": {"no-cache": true}` in the
//! request body (`OpenAiClient::with_bypass_proxy_cache`).

mod support;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

const SUBJECT: &str = "fn parse(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";

fn write_subject(dir: &Path) -> PathBuf {
    let path = dir.join("subject.rs");
    std::fs::write(&path, SUBJECT).unwrap();
    path
}

/// Every request carries the no-cache hint iff `want`; there is at least one.
fn assert_every_request_bypasses(sent: &[serde_json::Value], want: bool, stderr: &str) {
    assert!(
        !sent.is_empty(),
        "no request reached the mock; stderr:\n{stderr}"
    );
    let hints: Vec<Option<&serde_json::Value>> = sent.iter().map(|b| b.get("cache")).collect();
    let expected = want.then(|| serde_json::json!({"no-cache": true}));
    assert!(
        hints.iter().all(|h| h.cloned() == expected),
        "every request must carry cache {expected:?}; sent {hints:?}"
    );
}

/// Drive `quorum serve` over stdio: initialize, then one `review` tool call
/// on `code`. Returns the tool call's response and the server's stderr. The
/// server is killed afterwards, pass or fail.
fn mcp_review(mut cmd: std::process::Command, code: &str) -> (serde_json::Value, String) {
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Kill(
        cmd.arg("serve")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = child.0.stderr.take().unwrap();
    let stderr_log = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut s);
        s
    });
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str(&line) {
                let _ = tx.send(v);
            }
        }
    });
    let mut stdin = child.0.stdin.take().unwrap();
    let mut send = |v: serde_json::Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let wait_for = |id: u64| -> Option<serde_json::Value> {
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) if v.get("id").and_then(|i| i.as_u64()) == Some(id) => return Some(v),
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
            if Instant::now() > deadline {
                return None;
            }
        }
    };

    send(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "bypass-test", "version": "0"}
        }
    }));
    let init = wait_for(1);
    let response = init.and_then(|_| {
        send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        send(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "review", "arguments": {"code": code, "filePath": "subject.rs"}}
        }));
        wait_for(2)
    });
    drop(child);
    let stderr = stderr_log.join().unwrap();
    let response =
        response.unwrap_or_else(|| panic!("no answer to the review call; stderr:\n{stderr}"));
    (response, stderr)
}

#[test]
fn mcp_server_honours_env_bypass() {
    let home = tempfile::tempdir().unwrap();
    let ((response, stderr), sent) =
        support::with_cassette_env(200, "rust_unwrap_finding", |env| {
            let mut cmd = support::quorum_std_with_quorum_home(home.path());
            cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())))
                .env("QUORUM_BYPASS_PROXY_CACHE", "1")
                .current_dir(home.path());
            mcp_review(cmd, SUBJECT)
        });
    assert!(response.get("result").is_some(), "{response}");
    assert_every_request_bypasses(&sent, true, &stderr);
}

/// The negative control for the test above: without the variable the MCP
/// server sends no hint, so the hint is the variable's doing.
#[test]
fn mcp_server_sends_no_bypass_without_env() {
    let home = tempfile::tempdir().unwrap();
    let ((response, stderr), sent) =
        support::with_cassette_env(200, "rust_unwrap_finding", |env| {
            let mut cmd = support::quorum_std_with_quorum_home(home.path());
            cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())))
                .current_dir(home.path());
            mcp_review(cmd, SUBJECT)
        });
    assert!(response.get("result").is_some(), "{response}");
    assert_every_request_bypasses(&sent, false, &stderr);
}

#[test]
fn daemon_honours_env_bypass() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::daemon::review_on_cassette_with_daemon_env(
        tmp.path(),
        "rust_unwrap_finding",
        &[("QUORUM_BYPASS_PROXY_CACHE", "1")],
        &[subject.as_os_str()],
    );
    assert_every_request_bypasses(&sent, true, &String::from_utf8_lossy(&out.stderr));
}

#[test]
fn cli_honours_env_bypass_and_no_cache_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_BYPASS_PROXY_CACHE", "on")
            .args(["review", "--json"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    assert_every_request_bypasses(&sent, true, &String::from_utf8_lossy(&out.stderr));

    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args(["review", "--json", "--no-cache"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    assert_every_request_bypasses(&sent, true, &String::from_utf8_lossy(&out.stderr));
}

#[test]
fn invalid_env_bypass_is_exit_3_before_any_request() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_BYPASS_PROXY_CACHE", "please")
            .args(["review", "--json"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("QUORUM_BYPASS_PROXY_CACHE"), "{stderr}");
    assert!(stderr.contains("'please'"), "{stderr}");
    assert!(sent.is_empty(), "no request may be sent: {sent:?}");
}
