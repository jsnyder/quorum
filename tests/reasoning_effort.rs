//! The reasoning effort quorum sends, on every path that builds a client.
//!
//! - `--reasoning-effort` accepts `max` and `ultra` (the top of the gpt-6.x
//!   ladder) and sends them; it used to refuse both with exit 2.
//! - `QUORUM_REASONING_EFFORT` is checked at startup: an unknown value is
//!   exit 3 naming the variable before any request. It used to go to the
//!   provider verbatim on every call.
//! - The daemon and the MCP server honour `QUORUM_REASONING_EFFORT`, else
//!   send the model's default. Both used to send no effort at all.

mod support;

use std::path::{Path, PathBuf};

const SUBJECT: &str = "fn parse(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";

fn write_subject(dir: &Path) -> PathBuf {
    let path = dir.join("subject.rs");
    std::fs::write(&path, SUBJECT).unwrap();
    path
}

/// Every request carries `reasoning_effort == want`; there is at least one.
fn assert_every_request_sends(sent: &[serde_json::Value], want: &str, stderr: &str) {
    assert!(
        !sent.is_empty(),
        "no request reached the mock; stderr:\n{stderr}"
    );
    let efforts: Vec<Option<&str>> = sent
        .iter()
        .map(|b| b.get("reasoning_effort").and_then(|v| v.as_str()))
        .collect();
    assert!(
        efforts.iter().all(|e| *e == Some(want)),
        "every request must send reasoning_effort {want:?}; sent {efforts:?}"
    );
}

/// Run `cmd` (stdin closed) and return its output, killing it and failing
/// if it is still running after 30s: a server that should have refused to
/// start would otherwise hang the test instead of failing it.
fn output_within_30s(mut cmd: std::process::Command) -> std::process::Output {
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!(
                "still running after 30s: it should have refused to start; stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn flag_max_is_accepted_and_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args(["review", "--json", "--reasoning-effort", "max"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Exit 2 is also "critical findings", so the parse is checked by its
    // message, and by a request having been sent at all.
    assert!(
        !stderr.contains("must be one of"),
        "max must parse; stderr:\n{stderr}"
    );
    assert_every_request_sends(&sent, "max", &stderr);
}

#[test]
fn invalid_env_effort_is_exit_3_before_any_request() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_REASONING_EFFORT", "turbo")
            .args(["review", "--json"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("QUORUM_REASONING_EFFORT"), "{stderr}");
    assert!(stderr.contains("'turbo'"), "{stderr}");
    assert!(
        stderr.contains("max, ultra"),
        "valid values listed: {stderr}"
    );
    assert!(sent.is_empty(), "no request may be sent: {sent:?}");
}

#[test]
fn valid_env_effort_is_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_REASONING_EFFORT", "high")
            .args(["review", "--json"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_every_request_sends(&sent, "high", &stderr);
}

#[test]
fn flag_outranks_env_effort() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.env("QUORUM_REASONING_EFFORT", "high")
            .args(["review", "--json", "--reasoning-effort", "ultra"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_every_request_sends(&sent, "ultra", &stderr);
}

/// `none` is the default model's default only: OpenAI refuses it for others
/// (gpt-6.1-sol: HTTP 400), so naming one of those must not send it.
#[test]
fn the_default_effort_depends_on_the_model() {
    for (model, want) in [("gpt-6.1-terra", "none"), ("gpt-6.1-sol", "low")] {
        let tmp = tempfile::tempdir().unwrap();
        let subject = write_subject(tmp.path());
        let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
            cmd.args(["review", "--json", "--model", model])
                .arg(&subject)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_every_request_sends(&sent, want, &stderr);
    }
}

#[test]
fn daemon_sends_env_effort() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::daemon::review_on_cassette_with_daemon_env(
        tmp.path(),
        "rust_unwrap_finding",
        &[("QUORUM_REASONING_EFFORT", "high")],
        &[subject.as_os_str()],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_every_request_sends(&sent, "high", &stderr);
}

#[test]
fn daemon_sends_default_effort_when_env_unset() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_subject(tmp.path());
    let (out, sent) = support::daemon::review_on_cassette(
        tmp.path(),
        "rust_unwrap_finding",
        &[subject.as_os_str()],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_every_request_sends(&sent, "none", &stderr);
}

/// The daemon checks the variable at start and exits 3 (a tool error, as
/// for `review`), naming it, rather than listening and sending the value on
/// every request. Startup errors here used to exit 1, the warnings code.
#[test]
fn daemon_refuses_to_start_on_invalid_env_effort() {
    let home = tempfile::tempdir().unwrap();
    let port = support::daemon::free_port().to_string();
    let mut cmd = support::quorum_std_with_quorum_home(home.path());
    cmd.env("QUORUM_REASONING_EFFORT", "turbo")
        .args(["daemon", "--port", &port, "--watch-dir"])
        .arg(home.path());
    let out = output_within_30s(cmd);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("QUORUM_REASONING_EFFORT"), "{stderr}");
    assert!(!stderr.contains("Listening on"), "{stderr}");
}

#[test]
fn mcp_server_sends_env_effort() {
    let home = tempfile::tempdir().unwrap();
    let ((response, stderr), sent) = support::mcp::review_on_cassette(
        home.path(),
        "rust_unwrap_finding",
        &[("QUORUM_REASONING_EFFORT", "high")],
        SUBJECT,
    );
    assert!(response.get("result").is_some(), "{response}");
    assert_every_request_sends(&sent, "high", &stderr);
}

#[test]
fn mcp_server_sends_default_effort_when_env_unset() {
    let home = tempfile::tempdir().unwrap();
    let ((response, stderr), sent) =
        support::mcp::review_on_cassette(home.path(), "rust_unwrap_finding", &[], SUBJECT);
    assert!(response.get("result").is_some(), "{response}");
    assert_every_request_sends(&sent, "none", &stderr);
}

/// The MCP server reads the same variable through the same check, at start.
#[test]
fn mcp_server_refuses_to_start_on_invalid_env_effort() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = support::quorum_std_with_quorum_home(home.path());
    cmd.env("QUORUM_REASONING_EFFORT", "turbo")
        .current_dir(home.path())
        .arg("serve");
    let out = output_within_30s(cmd);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("QUORUM_REASONING_EFFORT"), "{stderr}");
}
