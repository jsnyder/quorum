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

use std::path::{Path, PathBuf};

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

#[test]
fn mcp_server_honours_env_bypass() {
    let home = tempfile::tempdir().unwrap();
    let ((response, stderr), sent) = support::mcp::review_on_cassette(
        home.path(),
        "rust_unwrap_finding",
        &[("QUORUM_BYPASS_PROXY_CACHE", "1")],
        SUBJECT,
    );
    assert!(response.get("result").is_some(), "{response}");
    assert_every_request_bypasses(&sent, true, &stderr);
}

/// The negative control for the test above: without the variable the MCP
/// server sends no hint, so the hint is the variable's doing.
#[test]
fn mcp_server_sends_no_bypass_without_env() {
    let home = tempfile::tempdir().unwrap();
    let ((response, stderr), sent) =
        support::mcp::review_on_cassette(home.path(), "rust_unwrap_finding", &[], SUBJECT);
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
