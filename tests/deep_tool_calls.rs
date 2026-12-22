//! `--deep-tool-calls N` and `QUORUM_DEEP_TOOL_CALLS` set how many tool
//! calls the `--deep` loop runs per file (1 to 50, default 10; the flag
//! outranks the variable). These pin the wiring through the binary on both
//! the sequential and the `--parallel` path; the loop itself is tested
//! against a fake in `src/agent.rs`.
//!
//! `deep_tool_calls_repo_paths` (hand-written, see `deep_tool_paths.rs`) is
//! one assistant message asking for three tool calls. The paths it names do
//! not exist here, so each call that runs answers with an error, which is
//! still a call that ran: one `tool` message in the next request. Once a
//! tool result is in the request the mock answers `[]`
//! (`judge_empty_verdicts`), which ends the loop and lists no candidates.
mod support;

const CANDIDATES_MARKER: &str = "list every suspected defect";

fn limit_line(n: usize) -> String {
    format!("Agent: tool call limit ({n}) reached")
}

fn subject(dir: &std::path::Path) -> std::path::PathBuf {
    let p = dir.join("a.rs");
    std::fs::write(
        &p,
        "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    p
}

/// A `--deep` review of `files` fresh files in which the model's first
/// answer asks for three tool calls: the output and every request sent.
fn deep_review_of(
    files: usize,
    env: &[(&str, &str)],
    extra: &[&str],
) -> (std::process::Output, Vec<serde_json::Value>) {
    let tmp = tempfile::tempdir().unwrap();
    let paths: Vec<std::path::PathBuf> = (0..files)
        .map(|i| {
            let dir = tmp.path().join(format!("d{i}"));
            std::fs::create_dir(&dir).unwrap();
            subject(&dir)
        })
        .collect();
    let home = tempfile::tempdir().unwrap();
    support::with_cassette_after_tool_calls(
        home.path(),
        "deep_tool_calls_repo_paths",
        "judge_empty_verdicts",
        |mut cmd| {
            for (k, v) in env {
                cmd.env(k, v);
            }
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .args(extra)
                .args(&paths)
                .output()
                .unwrap()
        },
    )
}

fn deep_review(
    env: &[(&str, &str)],
    extra: &[&str],
) -> (std::process::Output, Vec<serde_json::Value>) {
    deep_review_of(1, env, extra)
}

/// How many tool calls ran before `req` was sent.
fn tool_results(req: &serde_json::Value) -> usize {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .count()
}

fn last_user_text(req: &serde_json::Value) -> &str {
    req["messages"]
        .as_array()
        .and_then(|m| m.last())
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
}

/// The runs below mean something only against this: with nothing set, all
/// three calls run and the loop takes one more tool-enabled turn.
#[test]
fn with_nothing_set_all_three_calls_run() {
    let (out, sent) = deep_review(&[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        sent.len(),
        3,
        "tool turn, the turn answering it, candidates"
    );
    assert_eq!(tool_results(&sent[1]), 3);
    assert!(!stderr.contains("tool call limit"), "{stderr}");
}

#[test]
fn the_flag_sets_the_limit() {
    let (out, sent) = deep_review(&[], &["--deep-tool-calls", "2"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr.matches(&limit_line(2)).count(), 1, "{stderr}");
    assert_eq!(sent.len(), 2, "tool turn, then candidates: {stderr}");
    assert_eq!(tool_results(&sent[1]), 2, "the third call did not run");
    assert!(last_user_text(&sent[1]).contains(CANDIDATES_MARKER));
}

#[test]
fn the_variable_sets_the_limit() {
    let (out, sent) = deep_review(&[("QUORUM_DEEP_TOOL_CALLS", "1")], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr.matches(&limit_line(1)).count(), 1, "{stderr}");
    assert_eq!(sent.len(), 2, "tool turn, then candidates: {stderr}");
    assert_eq!(tool_results(&sent[1]), 1);
    assert!(last_user_text(&sent[1]).contains(CANDIDATES_MARKER));
}

#[test]
fn the_flag_outranks_the_variable() {
    let (out, sent) = deep_review(
        &[("QUORUM_DEEP_TOOL_CALLS", "1")],
        &["--deep-tool-calls", "2"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(tool_results(&sent[1]), 2, "{stderr}");
    assert!(stderr.contains(&limit_line(2)), "{stderr}");
}

/// N means N: the model made exactly the three calls allowed, so the next
/// request is the candidates turn, not one more turn offering tools.
#[test]
fn after_exactly_n_calls_the_next_request_is_the_candidates_turn() {
    let (out, sent) = deep_review(&[], &["--deep-tool-calls", "3"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(sent.len(), 2, "tool turn, then candidates: {stderr}");
    assert_eq!(tool_results(&sent[1]), 3, "all three ran");
    assert!(last_user_text(&sent[1]).contains(CANDIDATES_MARKER));
    assert!(stderr.contains(&limit_line(3)), "{stderr}");
}

/// Two files with `--parallel` above 1 take the parallel path, which builds
/// its own agent configuration.
#[test]
fn the_limit_reaches_the_parallel_path() {
    for (env, extra) in [
        (&[][..], &["--parallel", "4", "--deep-tool-calls", "2"][..]),
        (
            &[("QUORUM_DEEP_TOOL_CALLS", "2")][..],
            &["--parallel", "4"][..],
        ),
    ] {
        let (out, sent) = deep_review_of(2, env, extra);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert_eq!(sent.len(), 4, "per file: tool turn, candidates: {stderr}");
        let after_tools: Vec<usize> = sent.iter().map(tool_results).filter(|n| *n > 0).collect();
        assert_eq!(after_tools, vec![2, 2], "{stderr}");
        assert_eq!(stderr.matches(&limit_line(2)).count(), 2, "{stderr}");
    }
}

/// GitHub Actions passes an unset repository variable as an empty string.
#[test]
fn an_empty_variable_is_unset() {
    let (out, sent) = deep_review(&[("QUORUM_DEEP_TOOL_CALLS", "")], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(sent.len(), 3, "the default, 10: {stderr}");
    assert_eq!(tool_results(&sent[1]), 3);
    assert!(!stderr.contains("tool call limit"), "{stderr}");
}

#[test]
fn an_invalid_variable_is_exit_3_naming_the_value_before_any_call() {
    for bad in ["ten", "0", "51", " 4 ", "-1", "4.0"] {
        // Checked even when the flag would outrank it: a typo in the
        // environment is reported, not ignored.
        for extra in [&[][..], &["--deep-tool-calls", "4"][..]] {
            let (out, sent) = deep_review(&[("QUORUM_DEEP_TOOL_CALLS", bad)], extra);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "{bad:?} {extra:?}: {stderr}");
            assert!(
                stderr.contains(&format!("QUORUM_DEEP_TOOL_CALLS={bad:?}"))
                    && stderr.contains("1 to 50"),
                "{bad:?}: {stderr}"
            );
            assert!(sent.is_empty(), "{bad:?}: no model call: {sent:?}");
        }
    }
}

/// A value that is not Unicode is invalid, not unset.
#[cfg(unix)]
#[test]
fn a_non_unicode_variable_is_exit_3_before_any_call() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "judge_empty_verdicts", |mut cmd| {
        cmd.env(
            "QUORUM_DEEP_TOOL_CALLS",
            std::ffi::OsStr::from_bytes(b"4\xff"),
        )
        .args(["review", "--json", "--skip-context7", "--deep"])
        .arg(&file)
        .output()
        .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_DEEP_TOOL_CALLS"), "{stderr}");
    assert!(sent.is_empty(), "no model call: {sent:?}");
}

/// A flag value clap refuses is a usage error (exit 2), as for `--parallel`:
/// the message names the flag, the value and the range, and nothing is sent.
#[test]
fn an_invalid_flag_value_is_a_usage_error_naming_the_value() {
    for bad in ["ten", "0", "51"] {
        let (out, sent) = deep_review(&[], &["--deep-tool-calls", bad]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {stderr}");
        assert!(
            stderr.contains("--deep-tool-calls")
                && stderr.contains(&format!("{bad:?}"))
                && stderr.contains("1 to 50"),
            "{bad:?}: {stderr}"
        );
        assert!(sent.is_empty(), "{bad:?}: no model call: {sent:?}");
    }
}

#[test]
fn the_flag_without_deep_is_a_usage_error() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path());
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--json", "--deep-tool-calls", "4"])
        .arg(&file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--deep"), "{stderr}");
}

/// The deep settings are checked before anything is fetched: with
/// `--github-pr`, an invalid value is reported before the PR's description
/// is asked for (quorum on #924: a failed or stalled fetch used to come
/// first, and the run ended without naming the setting). The GitHub mock
/// here answers 404 to everything and must see no request.
#[test]
fn an_invalid_deep_setting_is_reported_before_the_pr_is_fetched() {
    for (var, bad) in [
        ("QUORUM_DEEP_TOOL_CALLS", "ten"),
        ("QUORUM_DEEP_CANDIDATES", "yes"),
        ("QUORUM_STAGED", "yes"),
    ] {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let github = rt.block_on(wiremock::MockServer::start());
        let tmp = tempfile::tempdir().unwrap();
        let file = subject(tmp.path());
        let home = tempfile::tempdir().unwrap();
        let (out, sent) = support::with_cassette(home.path(), "judge_empty_verdicts", |mut cmd| {
            cmd.env("GITHUB_TOKEN", "ghp-not-a-real-token")
                .env("QUORUM_GITHUB_API_BASE", github.uri())
                .env(var, bad)
                .args(["review", "--json", "--skip-context7", "--deep"])
                .args(["--github-pr", "7", "--github-repo", "acme/widget"])
                .arg(&file)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{var}: {stderr}");
        assert!(
            stderr.contains(&format!("{var}={bad:?}")),
            "{var}: {stderr}"
        );
        let fetched = rt.block_on(github.received_requests()).unwrap();
        assert!(fetched.is_empty(), "{var}: GitHub was asked: {fetched:?}");
        assert!(sent.is_empty(), "{var}: no model call: {sent:?}");
    }
}
