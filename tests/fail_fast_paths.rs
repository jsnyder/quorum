//! Fail fast on the paths #761 did not reach (#759): a model call that
//! fails or does not parse on the single-prompt path (#809), a failed
//! `--deep` review (#810), and a failed `--github-pr` post (#811). Each used
//! to print a warning and let the run exit by its findings, so a run whose
//! requested work did not happen could exit 0.
mod support;

use std::path::{Path, PathBuf};

fn subject(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
    )
    .unwrap();
    path
}

/// The `files_failed` list of the `_meta.incomplete` entry.
fn files_failed(stdout: &str) -> Vec<String> {
    let v: serde_json::Value =
        serde_json::from_str(stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {stdout}"));
    v.as_array()
        .into_iter()
        .flatten()
        .find_map(|e| e["_meta"]["incomplete"]["files_failed"].as_array().cloned())
        .unwrap_or_else(|| panic!("no _meta.incomplete.files_failed: {stdout}"))
        .iter()
        .map(|f| f.as_str().unwrap_or_default().to_owned())
        .collect()
}

/// #809: `--ensemble` whose model calls are refused by the provider (a
/// spent budget). The run is exit 3, each failed call is named with its
/// model and kind, and the provider's message is printed once per call.
#[test]
fn a_failed_ensemble_model_call_is_exit_3_and_named() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path(), "subject.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::with_cassette_status(home.path(), 400, "litellm_budget_exceeded", |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--ensemble",
                "--model",
                "m-one,m-two",
            ])
            .arg(&file)
            .output()
            .unwrap()
        });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 2, "one call per model:\n{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let failed = files_failed(&stdout);
    for model in ["m-one", "m-two"] {
        assert!(
            failed.iter().any(|f| f.contains("subject.rs")
                && f.contains(model)
                && f.contains("provider_budget")),
            "{model} must be named with its kind: {failed:?}"
        );
    }
    assert_eq!(
        stderr.matches("Budget has been exceeded").count(),
        2,
        "the provider's message, once per failed call:\n{stderr}"
    );
}

/// #809: `--ensemble` where one model is refused and the other answers. The
/// run is exit 3 and names only the failed model; the finding the other
/// model reported is still in the output, so a partial failure does not
/// throw away the work that completed.
#[test]
fn one_failed_ensemble_model_keeps_the_other_models_findings() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("subject.rs");
    std::fs::write(
        &file,
        "fn parse(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette_model_status(
        home.path(),
        "rust_unwrap_finding",
        "m-two",
        400,
        "litellm_budget_exceeded",
        |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--ensemble",
                "--model",
                "m-one,m-two",
            ])
            .arg(&file)
            .output()
            .unwrap()
        },
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 2, "one call per model:\n{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let failed = files_failed(&stdout);
    assert_eq!(failed.len(), 1, "only the refused model: {failed:?}");
    assert!(
        failed[0].contains("subject.rs")
            && failed[0].contains("m-two")
            && failed[0].contains("provider_budget"),
        "{failed:?}"
    );
    assert!(!failed[0].contains("m-one"), "{failed:?}");
    assert!(
        stdout.contains("unwrap() on a fallible parse can panic"),
        "m-one's finding must be kept:\n{stdout}"
    );
    assert_eq!(
        stderr.matches("Budget has been exceeded").count(),
        1,
        "the provider's message, once:\n{stderr}"
    );
}

/// #809 on the parallel path (`--parallel` > 1 with more than one file), a
/// second copy of the per-file loop: each file names only the refused model
/// and keeps the other model's finding.
#[test]
fn one_failed_ensemble_model_keeps_the_rest_on_the_parallel_path() {
    let tmp = tempfile::tempdir().unwrap();
    let src = "fn parse(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";
    let a = tmp.path().join("a.rs");
    let b = tmp.path().join("b.rs");
    std::fs::write(&a, src).unwrap();
    std::fs::write(&b, src).unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette_model_status(
        home.path(),
        "rust_unwrap_finding",
        "m-two",
        400,
        "litellm_budget_exceeded",
        |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--ensemble",
                "--model",
                "m-one,m-two",
                "--parallel",
                "2",
            ])
            .arg(&a)
            .arg(&b)
            .output()
            .unwrap()
        },
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 4, "one call per model per file:\n{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let failed = files_failed(&stdout);
    assert_eq!(failed.len(), 2, "one entry per file: {failed:?}");
    for name in ["a.rs", "b.rs"] {
        assert!(
            failed
                .iter()
                .any(|f| f.contains(name) && f.contains("m-two") && !f.contains("m-one")),
            "{failed:?}"
        );
    }
    // Per file, not a total over stdout: two copies under one file would
    // match a total of two while the other file lost its finding.
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    for name in ["a.rs", "b.rs"] {
        let titles: Vec<&str> = v
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["file"].as_str().is_some_and(|f| f.ends_with(name)))
            .flat_map(|e| e["findings"].as_array().into_iter().flatten())
            .filter_map(|f| f["title"].as_str())
            .filter(|t| t.contains("unwrap() on a fallible parse can panic"))
            .collect();
        assert_eq!(
            titles.len(),
            1,
            "m-one's finding must be kept once for {name}:\n{stdout}"
        );
    }
}

/// The summary line of a run whose every model call failed says so. It
/// used to say "AST-only", which reads as a run configured without a model.
fn assert_summary_says_all_calls_failed(stderr: &str) {
    let summary = stderr
        .lines()
        .find(|l| l.starts_with("Reviewed "))
        .unwrap_or_else(|| panic!("no summary line:\n{stderr}"));
    assert!(
        summary.contains("with all model calls failed") && !summary.contains("AST-only"),
        "{summary}"
    );
}

/// #809: the run's only model call is refused (single-prompt path).
#[test]
fn a_review_whose_only_model_call_failed_is_not_labelled_ast_only() {
    let tmp = tempfile::tempdir().unwrap();
    let doc = tmp.path().join("notes.md");
    std::fs::write(&doc, "# Notes\n\nRun `make` before you commit.\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::with_cassette_status(home.path(), 400, "litellm_budget_exceeded", |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--mode",
                "docs",
                "--model",
                "m-one",
            ])
            .arg(&doc)
            .output()
            .unwrap()
        });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 1, "{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert_summary_says_all_calls_failed(&stderr);
}

/// #809: an answer that does not parse is a failed call too (`--mode docs`
/// takes the single-prompt path).
#[test]
fn an_unparseable_single_prompt_answer_is_exit_3() {
    let tmp = tempfile::tempdir().unwrap();
    let doc = tmp.path().join("notes.md");
    std::fs::write(&doc, "# Notes\n\nRun `make` before you commit.\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "malformed_response", |mut cmd| {
        cmd.args([
            "review",
            "--json",
            "--skip-context7",
            "--mode",
            "docs",
            "--model",
            "m-one",
        ])
        .arg(&doc)
        .output()
        .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let failed = files_failed(&stdout);
    assert!(
        failed
            .iter()
            .any(|f| f.contains("notes.md") && f.contains("m-one") && f.contains("unparseable")),
        "{failed:?}"
    );
}

/// #809, HTTP: the daemon's `/review` answers an error status with the
/// reason instead of a 200 with fewer findings, so `review --daemon` is
/// exit 3 and says why.
#[test]
fn a_failed_model_call_under_the_daemon_is_an_error_status() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path(), "subject.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::daemon::review_on_cassette(home.path(), "malformed_response", &[file.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 1, "{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("Daemon returned 502"), "{stderr}");
    assert!(stderr.contains("unparseable"), "{stderr}");
}

/// #810: a `--deep` review that fails is a failed file. No standard review
/// is substituted for the one asked for (one call, the agent's), and the
/// run is exit 3 with the file named.
#[test]
fn a_failed_deep_review_is_a_failed_file_not_a_standard_review() {
    let tmp = tempfile::tempdir().unwrap();
    let file = subject(tmp.path(), "subject.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::with_cassette_status(home.path(), 400, "litellm_budget_exceeded", |mut cmd| {
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .arg(&file)
                .output()
                .unwrap()
        });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 1, "no fallback review may be sent:\n{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(!stderr.contains("Falling back"), "{stderr}");
    assert_summary_says_all_calls_failed(&stderr);
    let failed = files_failed(&stdout);
    assert!(
        failed
            .iter()
            .any(|f| f.contains("subject.rs") && f.contains("--deep")),
        "{failed:?}"
    );
}

/// #810 on the parallel path, a second copy of the deep loop.
#[test]
fn a_failed_parallel_deep_review_is_a_failed_file() {
    let tmp = tempfile::tempdir().unwrap();
    let a = subject(tmp.path(), "a.rs");
    let b = subject(tmp.path(), "b.rs");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) =
        support::with_cassette_status(home.path(), 400, "litellm_budget_exceeded", |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--deep",
                "--parallel",
                "2",
            ])
            .arg(&a)
            .arg(&b)
            .output()
            .unwrap()
        });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(sent.len(), 2, "no fallback review may be sent:\n{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    let failed = files_failed(&stdout);
    for name in ["a.rs", "b.rs"] {
        assert!(
            failed
                .iter()
                .any(|f| f.contains(name) && f.contains("--deep")),
            "{failed:?}"
        );
    }
}

/// #811: a clean review whose requested `--github-pr` post fails is exit 3
/// with the reason, and the review's output is still written.
#[test]
fn a_failed_github_post_is_exit_3_even_for_a_clean_review() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7"))
            .respond_with(ok(serde_json::json!({"head": {"sha": "a".repeat(40)}})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ok(serde_json::json!({"login": "github-actions[bot]"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/comments"))
            .respond_with(ok(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ok(serde_json::json!([])))
            .mount(&server)
            .await;
        // The create-review POST is refused.
        Mock::given(method("POST"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        server
    });

    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let src = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
    std::fs::write(work.path().join("lib.rs"), src).unwrap();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        work.path().join("pr.diff"),
        format!("--- /dev/null\n+++ b/lib.rs\n@@ -0,0 +1,3 @@\n{added}"),
    )
    .unwrap();

    // AST-only (no model configured), so the review itself is clean.
    let out = support::quorum(home.path())
        .env("GITHUB_TOKEN", "ghp-not-a-real-token")
        .env("QUORUM_GITHUB_API_BASE", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .current_dir(work.path())
        .args([
            "review",
            "--json",
            "lib.rs",
            "--diff-file",
            "pr.diff",
            "--github-pr",
            "7",
            "--github-repo",
            "acme/widget",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let posts = rt
        .block_on(server.received_requests())
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count();
    assert_eq!(posts, 1, "the post was attempted:\n{stderr}");
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("GitHub post failed"), "{stderr}");
    // The review's own output, not just any JSON: the grouped findings
    // array (empty for this clean file) must still be written (quorum CI
    // on #823: `null` or an unrelated object passed the old check).
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("review output is JSON ({e}): {stdout}"));
    assert!(
        parsed.is_array(),
        "the grouped review output is still written: {stdout}"
    );
}
