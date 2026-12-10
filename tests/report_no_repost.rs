//! #775: the CI review re-posted the same findings on every push of PR #764,
//! each anchored to the new head. Two consecutive `quorum report` runs on one
//! PR against a mock GitHub, with the report workflow's `feedback --pull` in
//! between: the second run posts only the finding that is new.
mod support;

use quorum::category::Category;
use quorum::finding::{Finding, FindingBuilder, Source};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BOT: &str = "github-actions[bot]";

fn finding(title: &str, line: u32) -> Finding {
    let mut f = FindingBuilder::new()
        .title(title)
        .category(Category::Correctness)
        .source(Source::Llm("gpt-6.1-terra".into()))
        .lines(line, line)
        .build();
    f.in_diff = Some(true);
    f
}

/// What `quorum review --json` writes: findings grouped by file.
fn findings_json(dir: &std::path::Path, name: &str, findings: &[Finding]) -> std::path::PathBuf {
    let p = dir.join(name);
    let payload = serde_json::json!([{ "file": "src/lib.rs", "findings": findings }]);
    std::fs::write(&p, payload.to_string()).unwrap();
    p
}

/// The PR adds `src/lib.rs` lines 1..=20, so every finding is anchorable.
fn diff_file(dir: &std::path::Path) -> std::path::PathBuf {
    let p = dir.join("pr.diff");
    let body: String = (1..=20).map(|_| "+x\n").collect();
    std::fs::write(
        &p,
        format!("--- /dev/null\n+++ b/src/lib.rs\n@@ -0,0 +1,20 @@\n{body}"),
    )
    .unwrap();
    p
}

/// Everything `report` and `feedback --pull` call, with `comments` as the
/// PR's review-comment listing.
async fn mount_github(server: &MockServer, comments: serde_json::Value) {
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7"))
        .respond_with(ok(serde_json::json!({"head": {"sha": "a".repeat(40)}})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ok(serde_json::json!({"login": BOT})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7/comments"))
        .respond_with(ok(comments))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .respond_with(ok(serde_json::json!({"id": 900})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .respond_with(ok(serde_json::json!([])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/repos/acme/widget/collaborators/maintainer/permission",
        ))
        .respond_with(ok(serde_json::json!({"permission": "admin"})))
        .mount(server)
        .await;
}

/// The comments of the one create-review POST the server received.
async fn posted_comments(server: &MockServer) -> Vec<serde_json::Value> {
    let posts: Vec<_> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .collect();
    assert_eq!(posts.len(), 1, "expected one create-review POST");
    let body: serde_json::Value = serde_json::from_slice(&posts[0].body).unwrap();
    body["comments"].as_array().cloned().unwrap_or_default()
}

fn run(home: &std::path::Path, base: &str, args: &[&str]) -> std::process::Output {
    let out = support::quorum(home)
        .env("GITHUB_TOKEN", "ghp-not-a-real-token")
        .env("QUORUM_GITHUB_API_BASE", base)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn report(home: &std::path::Path, base: &str, findings: &std::path::Path, diff: &std::path::Path) {
    run(
        home,
        base,
        &[
            "report",
            findings.to_str().unwrap(),
            "--pr",
            "7",
            "--github-repo",
            "acme/widget",
            "--diff-file",
            diff.to_str().unwrap(),
        ],
    );
}

#[test]
fn a_second_run_on_the_same_pr_posts_only_the_new_finding() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let diff = diff_file(work.path());

    let moved = finding("Chained env::var lookups", 3);
    let fixed = finding("Socket send ignores short writes", 5);

    // Push 1: nothing on the PR yet, both findings post.
    rt.block_on(mount_github(&server, serde_json::json!([])));
    report(
        home.path(),
        &server.uri(),
        &findings_json(work.path(), "run1.json", &[moved.clone(), fixed.clone()]),
        &diff,
    );
    let first = rt.block_on(posted_comments(&server));
    assert_eq!(first.len(), 2, "{first:#?}");
    let body_of = |title: &str| {
        first
            .iter()
            .find(|c| c["body"].as_str().unwrap().contains(title))
            .unwrap_or_else(|| panic!("no comment for {title}"))["body"]
            .clone()
    };

    // Between pushes: a line was inserted above the first finding, so GitHub
    // moved its live comment to line 4. The second finding was fixed, so its
    // comment is outdated (`line: null`), and the maintainer said so.
    let comments = serde_json::json!([
        {"id": 101, "in_reply_to_id": null, "path": "src/lib.rs", "line": 4, "side": "RIGHT",
         "body": body_of("Chained env::var lookups"), "user": {"login": BOT},
         "author_association": "NONE"},
        {"id": 102, "in_reply_to_id": null, "path": "src/lib.rs", "line": null, "side": "RIGHT",
         "body": body_of("Socket send ignores short writes"), "user": {"login": BOT},
         "author_association": "NONE"},
        {"id": 103, "in_reply_to_id": 102, "path": "src/lib.rs", "line": null, "side": "RIGHT",
         "body": "tp: fixed in 9f8ab66", "user": {"login": "maintainer"},
         "author_association": "OWNER"},
    ]);
    rt.block_on(async {
        server.reset().await;
        mount_github(&server, comments).await;
    });

    // Push 2, as the report workflow runs it: pull verdicts, then report.
    // The model re-raises both old findings (one re-worded and anchored two
    // lines off the comment) and finds one new one.
    run(
        home.path(),
        &server.uri(),
        &["feedback", "--pull", "acme/widget#7"],
    );
    let new = finding("Unchecked index into argv", 9);
    report(
        home.path(),
        &server.uri(),
        &findings_json(
            work.path(),
            "run2.json",
            &[finding("chained `env::var` lookups.", 6), fixed, new],
        ),
        &diff,
    );

    let second = rt.block_on(posted_comments(&server));
    let titles: Vec<&str> = second
        .iter()
        .map(|c| c["body"].as_str().unwrap().lines().nth(1).unwrap_or(""))
        .collect();
    assert_eq!(second.len(), 1, "re-posted on the second push: {titles:#?}");
    assert!(
        titles[0].contains("Unchecked index into argv"),
        "{titles:#?}"
    );
}

/// The ledger tells `report` which findings were answered. If it cannot be
/// read, posting would re-post them; the run says so and posts nothing.
#[test]
fn an_unreadable_pull_ledger_posts_nothing() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        mount_github(&s, serde_json::json!([])).await;
        s
    });
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".quorum/feedback_pulled.jsonl")).unwrap();

    let out = support::quorum(home.path())
        .env("GITHUB_TOKEN", "ghp-not-a-real-token")
        .env("QUORUM_GITHUB_API_BASE", server.uri())
        .args([
            "report",
            findings_json(work.path(), "f.json", &[finding("x", 3)])
                .to_str()
                .unwrap(),
            "--pr",
            "7",
            "--github-repo",
            "acme/widget",
            "--diff-file",
            diff_file(work.path()).to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("feedback_pulled.jsonl"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let posts = rt
        .block_on(server.received_requests())
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count();
    assert_eq!(posts, 0);
}

/// The CI half of #775: the report workflow pulls verdicts before it posts,
/// or `report` has no ledger to read and answered findings come back.
#[test]
fn the_report_workflow_pulls_verdicts_before_posting() {
    let wf = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".github/workflows/quorum-review-report.yml"),
    )
    .unwrap();
    let pull = wf
        .find("quorum feedback --pull \"${GITHUB_REPOSITORY}#${PR_NUMBER}\"")
        .expect("the report workflow does not run feedback --pull");
    let post = wf
        .find("quorum report findings.json")
        .expect("the report workflow does not post");
    assert!(pull < post, "feedback --pull runs after report");
}
