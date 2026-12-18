//! `quorum serve` (the MCP server) for integration tests, driven over stdio
//! and killed when the call returns.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

/// One MCP `review` tool call on `code` (as `subject.rs`) against a `quorum
/// serve` of its own (`QUORUM_HOME` and working directory at `home`) that
/// reviews off `cassette`, with `env` set on the server after the cassette's.
/// Returns the tool call's response and the server's stderr, and every
/// request the server sent the model.
pub fn review_on_cassette(
    home: &Path,
    cassette: &str,
    env: &[(&str, &str)],
    code: &str,
) -> ((serde_json::Value, String), Vec<serde_json::Value>) {
    super::with_cassette_env(200, cassette, |cassette_env| {
        let mut cmd = super::quorum_std_with_quorum_home(home);
        cmd.envs(cassette_env.iter().map(|(k, v)| (*k, v.as_str())))
            .envs(env.iter().copied())
            .current_dir(home);
        review(cmd, code)
    })
}

/// Drive `quorum serve` over stdio: initialize, then one `review` tool call
/// on `code`. Returns the tool call's response and the server's stderr. The
/// server is killed afterwards, pass or fail.
fn review(mut cmd: std::process::Command, code: &str) -> (serde_json::Value, String) {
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
            "clientInfo": {"name": "quorum-test", "version": "0"}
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
