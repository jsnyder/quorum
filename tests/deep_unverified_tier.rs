//! #896: what `--deep`'s verify turn could not confirm is a lower tier.
//! Through the binary: the verdict is a field of `--json`, an unconfirmed
//! finding is capped at medium, and the PR review lists it in a collapsed
//! section of the body instead of posting an inline comment. Findings from
//! any other route have no verdict and are posted as before.
//!
//! The human (TTY) tier is pinned in `src/output/mod.rs`: the binary only
//! writes human output to a terminal, which no test here has.
//!
//! `deep_mixed_verdicts` is synthetic (hand-written, like
//! `deep_unwrap_candidates`; recording one would cost a paid call): one
//! object carrying `findings`, `candidates` and `verdicts`, so the same
//! answer completes every turn. Two candidates: line 2 confirmed at high,
//! line 3 unconfirmed at high.
//!
//! The GitHub mock listens on plain http at 127.0.0.1, so runs that talk to
//! it opt into private addresses (`QUORUM_ALLOW_PRIVATE_BASE_URL`).
mod support;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// No rule fires on this file, so every finding is the model's.
const SUBJECT: &str = "fn ratio(total: u32, parts: &[u32]) -> u32 {\n    let first = parts[0];\n    total / first\n}\n";

/// `a.rs` and a diff that adds all of it, in `dir`.
fn subject_and_diff(dir: &std::path::Path) {
    std::fs::write(dir.join("a.rs"), SUBJECT).unwrap();
    let added: String = SUBJECT.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        dir.join("pr.diff"),
        format!("--- /dev/null\n+++ b/a.rs\n@@ -0,0 +1,4 @@\n{added}"),
    )
    .unwrap();
}

/// Everything `report` and `review --github-pr` call, on an empty PR.
async fn mount_github(server: &MockServer) {
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    for (verb, at, body) in [
        (
            "GET",
            "/repos/acme/widget/pulls/7",
            serde_json::json!({"head": {"sha": "a".repeat(40)}, "title": "Add ratio", "body": ""}),
        ),
        (
            "GET",
            "/user",
            serde_json::json!({"login": "github-actions[bot]"}),
        ),
        (
            "GET",
            "/repos/acme/widget/pulls/7/comments",
            serde_json::json!([]),
        ),
        (
            "POST",
            "/repos/acme/widget/pulls/7/reviews",
            serde_json::json!({"id": 900}),
        ),
        (
            "GET",
            "/repos/acme/widget/pulls/7/reviews",
            serde_json::json!([]),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ok(body))
            .mount(server)
            .await;
    }
}

/// The one create-review POST the server received: its body from the
/// heading on (the marker above it carries the run id), and its inline
/// comments as (line, title line).
async fn posted_review(server: &MockServer) -> (String, Vec<(u64, String)>) {
    let posts: Vec<_> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .collect();
    assert_eq!(posts.len(), 1, "expected one create-review POST");
    let review: serde_json::Value = serde_json::from_slice(&posts[0].body).unwrap();
    let body = review["body"].as_str().unwrap();
    let from_heading = body[body.find("## Quorum Review").expect("heading")..].to_string();
    let comments = review["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            (
                c["line"].as_u64().unwrap(),
                c["body"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .nth(1)
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    (from_heading, comments)
}

fn github_env(cmd: &mut assert_cmd::Command, base: &str) {
    cmd.env("GITHUB_TOKEN", "ghp-not-a-real-token")
        .env("QUORUM_GITHUB_API_BASE", base)
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1");
}

/// The model findings of a `--json` review, in order.
fn llm_findings(stdout: &[u8]) -> Vec<serde_json::Value> {
    let files: serde_json::Value = serde_json::from_slice(stdout).expect("--json output is JSON");
    files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["source"].get("llm").is_some())
        .cloned()
        .collect()
}

#[test]
fn json_carries_the_verdict_and_an_unconfirmed_finding_is_capped_at_medium() {
    let work = tempfile::tempdir().unwrap();
    subject_and_diff(work.path());
    let home = tempfile::tempdir().unwrap();
    let (out, _) = support::with_cassette(home.path(), "deep_mixed_verdicts", |mut cmd| {
        cmd.current_dir(work.path())
            .args(["review", "--json", "--skip-context7", "--deep", "a.rs"])
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The confirmed finding is still high: exit 2, as before.
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    let got: Vec<_> = llm_findings(&out.stdout)
        .iter()
        .map(|f| {
            serde_json::json!([
                f["title"],
                f["verify_verdict"],
                f["severity"],
                f["clamped_from_severity"]
            ])
        })
        .collect();
    assert_eq!(
        got,
        vec![
            serde_json::json!([
                "parts[0] panics on an empty slice",
                "confirmed",
                "high",
                null
            ]),
            serde_json::json!([
                "Unconfirmed: Division by zero when the first part is 0",
                "unconfirmed",
                "medium",
                "high"
            ]),
        ],
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn the_pr_review_lists_an_unverified_finding_in_the_body_and_posts_no_comment_for_it() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    rt.block_on(mount_github(&server));
    let work = tempfile::tempdir().unwrap();
    subject_and_diff(work.path());
    let home = tempfile::tempdir().unwrap();
    let (out, _) = support::with_cassette(home.path(), "deep_mixed_verdicts", |mut cmd| {
        github_env(&mut cmd, &server.uri());
        cmd.current_dir(work.path())
            .args([
                "review",
                "a.rs",
                "--deep",
                "--skip-context7",
                "--json",
                "--diff-file",
                "pr.diff",
                "--github-pr",
                "7",
                "--github-repo",
                "acme/widget",
            ])
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("done (1 inline, 0 in summary, 0 already posted, 1 unverified)"),
        "{stderr}"
    );
    let (body, comments) = rt.block_on(posted_review(&server));
    assert_eq!(
        comments,
        vec![(
            2,
            "**!** parts[0] panics on an empty slice — `correctness`".to_string()
        )]
    );
    assert_eq!(
        body,
        "## Quorum Review\n\n\
         1 findings (1 critical)\n\n\
         <details>\n\
         <summary>Unverified findings (1)</summary>\n\n\
         The reviewer could not confirm these. They have no inline comment, and their severity is capped at medium.\n\n\
         - `a.rs:3` **Unconfirmed: Division by zero when the first part is 0** — `total / first` panics when `parts[0]` is 0. Nothing in this function rules that out.\n\n\
         </details>\n\n"
    );
}

/// A finding with no verdict is posted inline whatever its title says, and
/// the body has no unverified section: `report` on the JSON of a review
/// that was not `--deep`.
#[test]
fn a_finding_without_a_verdict_is_posted_inline_as_before() {
    use quorum::finding::{FindingBuilder, Severity, Source};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    rt.block_on(mount_github(&server));
    let work = tempfile::tempdir().unwrap();
    subject_and_diff(work.path());
    let mut f = FindingBuilder::new()
        .title("Unconfirmed: a label in a title is not a verdict")
        .severity(Severity::High)
        .source(Source::Llm("gpt-6.1-terra".into()))
        .lines(3, 3)
        .build();
    f.in_diff = Some(true);
    assert_eq!(f.verify_verdict, None);
    std::fs::write(
        work.path().join("findings.json"),
        serde_json::json!([{ "file": "a.rs", "findings": [f] }]).to_string(),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut cmd = support::quorum(home.path());
    github_env(&mut cmd, &server.uri());
    let out = cmd
        .current_dir(work.path())
        .args([
            "report",
            "findings.json",
            "--pr",
            "7",
            "--github-repo",
            "acme/widget",
            "--diff-file",
            "pr.diff",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("done (1 inline, 0 in summary, 0 already posted)"),
        "{stderr}"
    );
    let (body, comments) = rt.block_on(posted_review(&server));
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert_eq!(comments[0].0, 3);
    assert_eq!(body, "## Quorum Review\n\n1 findings (1 critical)\n\n");
}

/// A review that is not `--deep` puts no verdict in its JSON.
#[test]
fn a_standard_review_has_no_verdict_field() {
    let work = tempfile::tempdir().unwrap();
    subject_and_diff(work.path());
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.current_dir(work.path())
            .args(["review", "--json", "--skip-context7", "a.rs"])
            .output()
            .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!sent.is_empty(), "the model was asked");
    assert!(!llm_findings(&out.stdout).is_empty(), "{stdout}");
    assert!(!stdout.contains("verify_verdict"), "{stdout}");
}
