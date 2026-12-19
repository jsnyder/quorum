//! #775: the CI review re-posted the same findings on every push of PR #764,
//! each anchored to the new head. Consecutive posts to one PR against a mock
//! GitHub: the second posts only the finding that is new.
//!
//! The mock listens on plain http at 127.0.0.1, so every run that talks to
//! it opts into private addresses (`QUORUM_ALLOW_PRIVATE_BASE_URL`). None of
//! these runs builds an LLM client, so the tripwire base URL stays unused.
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

/// Everything `report`, `review --github-pr` and `feedback --pull` call,
/// with `comments` as the PR's review-comment listing.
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

/// Listing entries for comments the bot posted earlier, from the bodies of
/// a captured POST. `lines[i]` is what GitHub reports now (`None`: outdated).
fn as_listing(posted: &[serde_json::Value], lines: &[Option<u64>]) -> serde_json::Value {
    posted
        .iter()
        .zip(lines)
        .enumerate()
        .map(|(i, (c, line))| {
            serde_json::json!({
                "id": 100 + i, "in_reply_to_id": null, "path": c["path"], "line": line,
                "side": "RIGHT", "body": c["body"], "user": {"login": BOT},
                "author_association": "NONE",
            })
        })
        .collect()
}

fn titles(comments: &[serde_json::Value]) -> Vec<String> {
    comments
        .iter()
        .map(|c| {
            c["body"]
                .as_str()
                .unwrap()
                .lines()
                .nth(1)
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

fn quorum_at(home: &std::path::Path, base: &str) -> assert_cmd::Command {
    let mut cmd = support::quorum(home);
    cmd.env("GITHUB_TOKEN", "ghp-not-a-real-token")
        .env("QUORUM_GITHUB_API_BASE", base)
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1");
    cmd
}

fn report_args<'a>(findings: &'a std::path::Path, diff: &'a std::path::Path) -> Vec<&'a str> {
    vec![
        "report",
        findings.to_str().unwrap(),
        "--pr",
        "7",
        "--github-repo",
        "acme/widget",
        "--diff-file",
        diff.to_str().unwrap(),
    ]
}

fn report(home: &std::path::Path, base: &str, findings: &std::path::Path, diff: &std::path::Path) {
    let out = quorum_at(home, base)
        .args(report_args(findings, diff))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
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
    let fixed = finding("Compares != NotFound", 5);

    // Push 1: nothing on the PR yet, both findings post.
    rt.block_on(mount_github(&server, serde_json::json!([])));
    report(
        home.path(),
        &server.uri(),
        &findings_json(work.path(), "run1.json", &[moved, fixed.clone()]),
        &diff,
    );
    let first = rt.block_on(posted_comments(&server));
    assert_eq!(first.len(), 2, "{first:#?}");

    // Between pushes: a line was inserted above the first finding, so GitHub
    // moved its comment to line 4. The second was fixed, which outdated its
    // comment (`line: null`); nobody replied to either.
    rt.block_on(async {
        server.reset().await;
        mount_github(&server, as_listing(&first, &[Some(4), None])).await;
    });

    // Push 2: the model re-raises both (one re-cased and anchored two lines
    // off its comment, the other on the fixed code) and finds one new one.
    report(
        home.path(),
        &server.uri(),
        &findings_json(
            work.path(),
            "run2.json",
            &[
                finding("chained  ENV::VAR lookups", 6),
                fixed,
                finding("Unchecked index into argv", 9),
            ],
        ),
        &diff,
    );

    let second = titles(&rt.block_on(posted_comments(&server)));
    assert_eq!(second.len(), 1, "re-posted on the second push: {second:#?}");
    assert!(
        second[0].contains("Unchecked index into argv"),
        "{second:#?}"
    );
}

/// `review --github-pr` posts through the same client, base and dedupe as
/// `report`: an AST-only review of an unchanged file, posted twice, puts
/// nothing new on the PR the second time.
#[test]
fn review_github_pr_does_not_repost_either() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let src = "fn main() {\n    let x: Option<u32> = None;\n    let y = x.unwrap();\n    println!(\"{}\", y);\n}\n";
    std::fs::write(work.path().join("lib.rs"), src).unwrap();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        work.path().join("pr.diff"),
        format!("--- /dev/null\n+++ b/lib.rs\n@@ -0,0 +1,5 @@\n{added}"),
    )
    .unwrap();
    let review = || {
        let out = quorum_at(home.path(), &server.uri())
            .current_dir(work.path())
            .args([
                "review",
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
        assert_ne!(
            out.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    rt.block_on(mount_github(&server, serde_json::json!([])));
    review();
    let first = rt.block_on(posted_comments(&server));
    assert!(!first.is_empty(), "the AST review posted nothing inline");

    rt.block_on(async {
        server.reset().await;
        let lines: Vec<Option<u64>> = first.iter().map(|c| c["line"].as_u64()).collect();
        mount_github(&server, as_listing(&first, &lines)).await;
    });
    review();
    let second = titles(&rt.block_on(posted_comments(&server)));
    assert!(second.is_empty(), "re-posted: {second:#?}");
}

/// #911: what a developer needs to act on a finding reaches the PR. The
/// inline comment carries the suggested fix and the evidence, neutralised
/// like the description; a finding outside the changed lines names its
/// file in the review body.
#[test]
fn the_posted_review_carries_the_fix_the_evidence_and_the_body_findings_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let diff = diff_file(work.path());

    let mut inline = finding("Unchecked index into argv", 3);
    inline.suggested_fix = Some("Use `args.get(1)` and thank @octocat, see #12".into());
    inline.evidence = vec!["let a = &args[1]; // @octocat".into()];
    let mut outside = finding("Stale cache key", 40);
    outside.in_diff = Some(false);

    rt.block_on(mount_github(&server, serde_json::json!([])));
    report(
        home.path(),
        &server.uri(),
        &findings_json(work.path(), "f.json", &[inline, outside]),
        &diff,
    );

    let posts: Vec<_> = rt
        .block_on(server.received_requests())
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .collect();
    let review: serde_json::Value = serde_json::from_slice(&posts[0].body).unwrap();
    let comments = review["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1, "{review:#}");
    let comment = comments[0]["body"].as_str().unwrap();
    assert!(
        comment.contains("**Suggested fix:** Use `args.get(1)` and thank `@octocat`, see `#12`"),
        "{comment}"
    );
    assert!(
        comment.contains("**Evidence:** `let a = &args[1]; // @octocat`"),
        "{comment}"
    );
    let body = review["body"].as_str().unwrap();
    assert!(
        body.contains("**-** Stale cache key — `correctness` `src/lib.rs:40`"),
        "{body}"
    );
}

/// How many create-review POSTs the server received.
async fn post_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count()
}

/// #910: the findings say which commit they are for. `mount_github` answers
/// that the PR's head is `aaaa...`: findings for that commit post, findings
/// for another post nothing, say why, and do not fail the job (the analyze
/// run of the newer head posts its own review).
#[test]
fn report_posts_only_when_the_pr_head_is_the_analysed_commit() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let diff = diff_file(work.path());
    let findings = findings_json(work.path(), "f.json", &[finding("Unchecked index", 3)]);
    rt.block_on(mount_github(&server, serde_json::json!([])));
    let run = |head: &str| {
        let mut args = report_args(&findings, &diff);
        args.extend(["--head-sha", head]);
        quorum_at(home.path(), &server.uri())
            .args(args)
            .output()
            .unwrap()
    };

    let stale = "b".repeat(40);
    let out = run(&stale);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(rt.block_on(post_count(&server)), 0, "{err}");
    assert!(
        err.contains(&format!(
            "Not posting: PR #7's head is now {}, and these findings are for {stale}. A review of the new head has to come from its own run.",
            "a".repeat(40)
        )),
        "{err}"
    );

    // Hex case is not a different commit.
    let out = run(&"A".repeat(40));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(rt.block_on(post_count(&server)), 1, "{err}");
    assert!(!err.contains("Not posting"), "{err}");
}

/// #910: `review --github-pr` posts against the PR's head when the review
/// ends, so it takes the same `--head-sha`. A stale one posts nothing and
/// keeps the review's own exit code.
#[test]
fn review_github_pr_skips_the_post_when_the_head_moved() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let src = "import os\n\ndef run(user):\n    return eval(user)\n";
    std::fs::write(work.path().join("lib.py"), src).unwrap();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        work.path().join("pr.diff"),
        format!("--- /dev/null\n+++ b/lib.py\n@@ -0,0 +1,4 @@\n{added}"),
    )
    .unwrap();
    rt.block_on(mount_github(&server, serde_json::json!([])));
    let review = |extra: &[&str]| {
        quorum_at(home.path(), &server.uri())
            .current_dir(work.path())
            .args(["review", "lib.py", "--diff-file", "pr.diff"])
            .args(extra)
            .output()
            .unwrap()
    };
    let alone = review(&[]);
    assert_eq!(alone.status.code(), Some(2), "eval() is a critical finding");

    let posting = |head: &str| {
        review(&[
            "--github-pr",
            "7",
            "--github-repo",
            "acme/widget",
            "--head-sha",
            head,
        ])
    };
    let out = posting(&"b".repeat(40));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), alone.status.code(), "{err}");
    assert_eq!(rt.block_on(post_count(&server)), 0, "{err}");
    assert!(err.contains("Not posting: PR #7's head is now"), "{err}");

    let out = posting(&"a".repeat(40));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), alone.status.code(), "{err}");
    assert_eq!(rt.block_on(post_count(&server)), 1, "{err}");
}

/// #910: the diff is fetched before the head, on purpose. A push between
/// the two requests then shows up in the head and the post is skipped; the
/// other order would pass the check and place comments by the newer diff.
/// Here the PR's head is the analysed commit until its diff has been
/// served, and another commit after.
#[test]
fn a_push_between_the_diff_fetch_and_the_head_fetch_skips_the_post() {
    struct MovesAfterTheDiff(std::sync::atomic::AtomicBool);
    impl wiremock::Respond for MovesAfterTheDiff {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            use std::sync::atomic::Ordering::SeqCst;
            let wants_diff = req
                .headers
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("diff"));
            if wants_diff {
                self.0.store(true, SeqCst);
                let body: String = (1..=20).map(|_| "+x\n").collect();
                return ResponseTemplate::new(200).set_body_string(format!(
                    "--- /dev/null\n+++ b/src/lib.rs\n@@ -0,0 +1,20 @@\n{body}"
                ));
            }
            let head = if self.0.load(SeqCst) { "b" } else { "a" };
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"title": "t", "head": {"sha": head.repeat(40)}}))
        }
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("lib.py"),
        "def run(user):\n    return eval(user)\n",
    )
    .unwrap();
    let findings = findings_json(work.path(), "f.json", &[finding("Unchecked index", 3)]);
    let analysed = "a".repeat(40);
    let repo = ["--github-repo", "acme/widget", "--head-sha", &analysed];

    for args in [
        vec!["report", findings.to_str().unwrap(), "--pr", "7"],
        vec!["review", "lib.py", "--github-pr", "7"],
    ] {
        let server = rt.block_on(async {
            let s = MockServer::start().await;
            // Mounted first, so the PR itself is answered here and
            // `mount_github` serves the rest.
            Mock::given(method("GET"))
                .and(path("/repos/acme/widget/pulls/7"))
                .respond_with(MovesAfterTheDiff(false.into()))
                .mount(&s)
                .await;
            mount_github(&s, serde_json::json!([])).await;
            s
        });
        let out = quorum_at(home.path(), &server.uri())
            .current_dir(work.path())
            .args(&args)
            .args(repo)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_ne!(out.status.code(), Some(3), "{args:?}: {err}");
        assert_eq!(rt.block_on(post_count(&server)), 0, "{args:?}: {err}");
        assert!(
            err.contains(&format!(
                "Not posting: PR #7's head is now {}",
                "b".repeat(40)
            )),
            "{args:?}: {err}"
        );
    }
}

/// #910: `--head-sha` is a full commit SHA. An abbreviation could never
/// equal the PR's head, so every run would skip its post; it is refused.
#[test]
fn a_head_sha_that_is_not_a_full_commit_sha_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let diff = diff_file(work.path());
    let findings = findings_json(work.path(), "f.json", &[finding("x", 3)]);
    for bad in [
        "abc1234",
        "",
        &"g".repeat(40),
        &"a".repeat(41),
        &"a".repeat(64),
    ] {
        let mut args = report_args(&findings, &diff);
        args.extend(["--head-sha", bad]);
        // A closed local port: were the value accepted, the run would fail
        // there and not reach a real host.
        let out = quorum_at(home.path(), "http://127.0.0.1:9")
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        // clap's usage-error code, as for every other rejected flag value.
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {err}");
        assert!(err.contains("full commit SHA"), "{bad:?}: {err}");
    }
    // Without `--github-pr` there is no PR head to compare with.
    let out = support::quorum(home.path())
        .current_dir(work.path())
        .args(["review", "f.json", "--head-sha", &"a".repeat(40)])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("--github-pr"), "{err}");
}

/// `QUORUM_GITHUB_API_BASE` receives the GitHub token (in CI, one that can
/// write to pull requests). An arbitrary host, a private address without
/// the opt-in, or a mock without it is refused before any request, exit 3,
/// naming the variable.
#[test]
fn a_github_api_base_off_the_allowlist_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let findings = findings_json(work.path(), "f.json", &[finding("x", 3)]);
    let diff = diff_file(work.path());
    for base in [
        "https://evil.example",
        "https://169.254.169.254",
        "http://127.0.0.1:9",
    ] {
        for args in [
            report_args(&findings, &diff),
            vec!["feedback", "--pull", "acme/widget#7"],
        ] {
            let out = support::quorum(home.path())
                .env("GITHUB_TOKEN", "ghp-not-a-real-token")
                .env("QUORUM_GITHUB_API_BASE", base)
                .args(&args)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "{base} {args:?}: {err}");
            assert!(
                err.contains("QUORUM_GITHUB_API_BASE rejected"),
                "{base} {args:?}: {err}"
            );
        }
    }
}

/// A GitHub Enterprise host is admitted by naming it in
/// `QUORUM_GITHUB_API_HOSTS`. `.invalid` never resolves, so the run gets
/// past validation and fails on the connection instead.
#[test]
fn quorum_github_api_hosts_admits_an_enterprise_host() {
    let home = tempfile::tempdir().unwrap();
    let pull = |hosts: Option<&str>| {
        let mut cmd = support::quorum(home.path());
        cmd.env("GITHUB_TOKEN", "ghp-not-a-real-token")
            .env("QUORUM_GITHUB_API_BASE", "https://ghes.invalid/api/v3")
            .args(["feedback", "--pull", "acme/widget#7"]);
        if let Some(h) = hosts {
            cmd.env("QUORUM_GITHUB_API_HOSTS", h);
        }
        String::from_utf8_lossy(&cmd.output().unwrap().stderr).into_owned()
    };
    let refused = pull(None);
    assert!(refused.contains("QUORUM_GITHUB_API_HOSTS"), "{refused}");
    let admitted = pull(Some("ghes.invalid"));
    assert!(
        !admitted.contains("QUORUM_GITHUB_API_BASE rejected"),
        "{admitted}"
    );
    assert!(
        admitted.contains("failed to list review comments"),
        "{admitted}"
    );
}

/// One replier whose push access cannot be checked costs that replier's
/// verdicts this run, not everyone's: the others are recorded, the failure
/// is named, and the pull exits 3.
#[test]
fn a_failed_access_check_for_one_replier_does_not_block_the_others() {
    let inline = |title: &str| {
        format!(
            "<!-- quorum-inline:v1 fp=0000000000000001 -->\n**~** {title} — `correctness`\n\nd\n\n*quorum 0.34.0 | gpt-6.1-terra*"
        )
    };
    let c = |id: u64, to: Option<u64>, body: String, who: &str, assoc: &str| {
        serde_json::json!({"id": id, "in_reply_to_id": to, "path": "src/lib.rs",
            "body": body, "user": {"login": who}, "author_association": assoc})
    };
    let comments = serde_json::json!([
        c(1, None, inline("Off-by-one in window"), BOT, "NONE"),
        c(2, Some(1), "tp: fixed".into(), "maintainer", "OWNER"),
        c(3, None, inline("Unchecked index"), BOT, "NONE"),
        c(4, Some(3), "fp: not reachable".into(), "flaky", "MEMBER"),
    ]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        mount_github(&s, comments).await;
        Mock::given(method("GET"))
            .and(path(
                "/repos/acme/widget/collaborators/maintainer/permission",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"permission": "admin"})),
            )
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/collaborators/flaky/permission"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&s)
            .await;
        s
    });
    let home = tempfile::tempdir().unwrap();

    let out = quorum_at(home.path(), &server.uri())
        .args(["feedback", "--pull", "acme/widget#7"])
        .output()
        .unwrap();

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("push access for flaky"), "{err}");
    let rows = std::fs::read_to_string(home.path().join(".quorum/feedback.jsonl")).unwrap();
    assert_eq!(rows.lines().count(), 1, "{rows}");
    assert!(rows.contains("Off-by-one in window"), "{rows}");
    // The deferred comment is not in the ledger, so the next pull retries it.
    let ledger =
        std::fs::read_to_string(home.path().join(".quorum/feedback_pulled.jsonl")).unwrap();
    assert!(!ledger.contains("\"comment_id\":3"), "{ledger}");
}

/// A `QUORUM_GITHUB_API_BASE` that is not valid Unicode is a configuration
/// error, not "unset": treating it as unset would send the token to the
/// default host while the user believes it goes elsewhere.
#[cfg(unix)]
#[test]
fn a_non_unicode_github_api_base_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .env("GITHUB_TOKEN", "ghp-not-a-real-token")
        .env(
            "QUORUM_GITHUB_API_BASE",
            std::ffi::OsStr::from_bytes(b"https://ghes.\xff/api/v3"),
        )
        .args(["feedback", "--pull", "acme/widget#7"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("QUORUM_GITHUB_API_BASE"), "{err}");
}
