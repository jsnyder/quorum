//! #916: `report` put 107 findings in one create-review request as inline
//! comments. GitHub answered 403 (secondary rate limit), the command exited
//! 3 and the review was lost. Two halves, each against a mock GitHub:
//!
//! - at most `--max-inline` findings get an inline comment per review; the
//!   rest are listed in the review body, and compete again on the next push;
//! - a rate-limited post is retried once, then posted without inline
//!   comments, and each step is said on stderr.
//!
//! Every rate-limit answer here carries `Retry-After: 0`, so no test waits.
//! The mock listens on plain http at 127.0.0.1, so every run opts into
//! private addresses (`QUORUM_ALLOW_PRIVATE_BASE_URL`); none builds an LLM
//! client.
mod support;

use quorum::category::Category;
use quorum::finding::{Finding, FindingBuilder, Severity, Source};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const BOT: &str = "github-actions[bot]";
const REVIEWS: &str = "/repos/acme/widget/pulls/7/reviews";
/// What GitHub answered on home_assistant PR 218.
const SECONDARY_LIMIT: &str = "You have exceeded a secondary rate limit and have been temporarily blocked from content creation. Please retry your request again later.";

fn finding(title: &str, line: u32, severity: Severity) -> Finding {
    let mut f = FindingBuilder::new()
        .title(title)
        .category(Category::Correctness)
        .severity(severity)
        .source(Source::Llm("gpt-6.1-terra".into()))
        .lines(line, line)
        .build();
    f.in_diff = Some(true);
    f
}

/// `n` medium findings, `Finding 1` on line 1 and so on.
fn mediums(n: u32) -> Vec<Finding> {
    (1..=n)
        .map(|i| finding(&format!("Finding {i}"), i, Severity::Medium))
        .collect()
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

fn ok(body: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

/// Everything `report` and `review --github-pr` read, with `comments` as
/// the PR's review-comment listing. The create-review POST is mounted by
/// each test.
async fn mount_reads(server: &MockServer, comments: serde_json::Value) {
    for (p, body) in [
        (
            "/repos/acme/widget/pulls/7",
            serde_json::json!({"head": {"sha": "a".repeat(40)}}),
        ),
        ("/user", serde_json::json!({"login": BOT})),
        ("/repos/acme/widget/pulls/7/comments", comments),
        (REVIEWS, serde_json::json!([])),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ok(body))
            .mount(server)
            .await;
    }
}

async fn mount_post_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(REVIEWS))
        .respond_with(ok(serde_json::json!({"id": 900})))
        .mount(server)
        .await;
}

/// GitHub's secondary-limit answer, asking for no wait.
fn rate_limited() -> ResponseTemplate {
    ResponseTemplate::new(403)
        .insert_header("Retry-After", "0")
        .set_body_json(serde_json::json!({ "message": SECONDARY_LIMIT }))
}

fn has_inline_comments(req: &Request) -> bool {
    serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()
        .and_then(|b| b["comments"].as_array().map(|c| !c.is_empty()))
        .unwrap_or(false)
}

/// The create-review POSTs the server received, in order.
async fn posts(server: &MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

/// The one create-review POST the server received.
async fn the_post(server: &MockServer) -> serde_json::Value {
    let mut posts = posts(server).await;
    assert_eq!(posts.len(), 1, "expected one create-review POST");
    posts.remove(0)
}

/// The title line of each inline comment of a create-review POST.
fn inline_titles(review: &serde_json::Value) -> Vec<String> {
    review["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let line = c["body"].as_str().unwrap().lines().nth(1).unwrap_or("");
            line.split(" — ").next().unwrap_or("").to_string()
        })
        .collect()
}

/// Listing entries for the comments of an earlier create-review POST.
fn as_listing(review: &serde_json::Value) -> serde_json::Value {
    review["comments"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, c)| {
            serde_json::json!({
                "id": 100 + i, "in_reply_to_id": null, "path": c["path"], "line": c["line"],
                "side": "RIGHT", "body": c["body"], "user": {"login": BOT},
                "author_association": "NONE",
            })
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

/// `quorum report` of `findings` with `extra` flags: exit code and stderr.
fn report(
    home: &std::path::Path,
    base: &str,
    work: &std::path::Path,
    findings: &[Finding],
    extra: &[&str],
) -> (Option<i32>, String) {
    let file = findings_json(work, "findings.json", findings);
    let diff = diff_file(work);
    let out = quorum_at(home, base)
        .args([
            "report",
            file.to_str().unwrap(),
            "--pr",
            "7",
            "--github-repo",
            "acme/widget",
            "--diff-file",
            diff.to_str().unwrap(),
        ])
        .args(extra)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

struct Fixture {
    rt: tokio::runtime::Runtime,
    server: MockServer,
    home: tempfile::TempDir,
    work: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockServer::start());
    Fixture {
        rt,
        server,
        home: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
    }
}

impl Fixture {
    fn report(&self, findings: &[Finding], extra: &[&str]) -> (Option<i32>, String) {
        report(
            self.home.path(),
            &self.server.uri(),
            self.work.path(),
            findings,
            extra,
        )
    }
}

/// The cap takes the highest severities, and the reviewer's order within
/// one. What it holds back is listed in the review body with its file and
/// line, and gets its turn on the next push: the two already on the PR are
/// carried and take no slot.
#[test]
fn max_inline_posts_the_most_severe_and_the_rest_take_their_turn_on_the_next_push() {
    let fx = fixture();
    let findings = [
        finding("Low one", 1, Severity::Low),
        finding("High first", 2, Severity::High),
        finding("Medium one", 3, Severity::Medium),
        finding("High second", 4, Severity::High),
        finding("Critical one", 5, Severity::Critical),
    ];

    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        mount_post_ok(&fx.server).await;
    });
    let (code, err) = fx.report(&findings, &["--max-inline", "2"]);
    assert_eq!(code, Some(0), "{err}");
    let first = fx.rt.block_on(the_post(&fx.server));
    assert_eq!(
        inline_titles(&first),
        ["**!** Critical one", "**!** High first"],
        "{first:#}"
    );
    let body = first["body"].as_str().unwrap();
    assert!(
        body.contains(
            "<summary>3 more findings on changed lines, not posted inline (--max-inline 2)</summary>"
        ),
        "{body}"
    );
    for held in [
        "**!** High second — `correctness` `src/lib.rs:4`",
        "**~** Medium one — `correctness` `src/lib.rs:3`",
        "**-** Low one — `correctness` `src/lib.rs:1`",
    ] {
        assert!(body.contains(held), "missing {held:?} in:\n{body}");
    }
    assert!(body.contains("| 2 inline, 3 in summary"), "{body}");
    assert!(
        err.contains("3 of them over --max-inline 2"),
        "stderr does not say what was held back: {err}"
    );

    // Push 2: the same five findings; the first two are on the PR.
    fx.rt.block_on(async {
        fx.server.reset().await;
        mount_reads(&fx.server, as_listing(&first)).await;
        mount_post_ok(&fx.server).await;
    });
    let (code, err) = fx.report(&findings, &["--max-inline", "2"]);
    assert_eq!(code, Some(0), "{err}");
    let second = fx.rt.block_on(the_post(&fx.server));
    assert_eq!(
        inline_titles(&second),
        ["**!** High second", "**~** Medium one"],
        "{second:#}"
    );
    let body = second["body"].as_str().unwrap();
    assert!(
        body.contains(
            "<summary>1 more finding on changed lines, not posted inline (--max-inline 2)</summary>"
        ),
        "{body}"
    );
    assert!(
        body.contains("2 findings already posted inline on an earlier push"),
        "{body}"
    );
}

/// Without the flag the cap is 5; `--max-inline 0` lifts it. Findings of
/// one severity keep the order the reviewer emitted them in.
#[test]
fn the_default_cap_is_five_and_zero_means_no_limit() {
    let fx = fixture();
    let seven = mediums(7);
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        mount_post_ok(&fx.server).await;
    });

    let (code, err) = fx.report(&seven, &[]);
    assert_eq!(code, Some(0), "{err}");
    let capped = fx.rt.block_on(the_post(&fx.server));
    assert_eq!(
        inline_titles(&capped),
        (1..=5)
            .map(|i| format!("**~** Finding {i}"))
            .collect::<Vec<_>>(),
        "{capped:#}"
    );
    let body = capped["body"].as_str().unwrap();
    assert!(
        body.contains("<summary>2 more findings on changed lines, not posted inline (--max-inline 5)</summary>"),
        "{body}"
    );
    assert!(body.contains("`src/lib.rs:6`"), "{body}");
    assert!(body.contains("`src/lib.rs:7`"), "{body}");

    fx.rt.block_on(async {
        fx.server.reset().await;
        mount_reads(&fx.server, serde_json::json!([])).await;
        mount_post_ok(&fx.server).await;
    });
    let (code, err) = fx.report(&seven, &["--max-inline", "0"]);
    assert_eq!(code, Some(0), "{err}");
    let all = fx.rt.block_on(the_post(&fx.server));
    assert_eq!(inline_titles(&all).len(), 7, "{all:#}");
    let body = all["body"].as_str().unwrap();
    assert!(!body.contains("not posted inline"), "{body}");
    assert!(!err.contains("--max-inline"), "{err}");
}

/// `review --github-pr` posts through the same cap: an AST-only review
/// with three findings on changed lines (low, medium and info, in that
/// order) and `--max-inline 1` posts the medium one inline and lists the
/// other two in the body.
#[test]
fn review_github_pr_takes_max_inline() {
    let fx = fixture();
    let src = "use std::time::SystemTime;\nfn main() {\n    let x: Option<u32> = None;\n    let a = x.unwrap();\n    let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();\n    let p = unsafe { *(&a as *const u32) };\n    println!(\"{} {:?} {}\", a, t, p);\n}\n";
    std::fs::write(fx.work.path().join("lib.rs"), src).unwrap();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        fx.work.path().join("pr.diff"),
        format!("--- /dev/null\n+++ b/lib.rs\n@@ -0,0 +1,8 @@\n{added}"),
    )
    .unwrap();
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        mount_post_ok(&fx.server).await;
    });

    let out = quorum_at(fx.home.path(), &fx.server.uri())
        .current_dir(fx.work.path())
        .args([
            "review",
            "lib.rs",
            "--diff-file",
            "pr.diff",
            "--github-pr",
            "7",
            "--github-repo",
            "acme/widget",
            "--max-inline",
            "1",
        ])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    // The review's own code: 1, for the medium finding.
    assert_eq!(out.status.code(), Some(1), "{err}");
    let review = fx.rt.block_on(the_post(&fx.server));
    let inline = inline_titles(&review);
    assert_eq!(inline.len(), 1, "{review:#}");
    assert!(inline[0].contains("unwrap-on-duration-since"), "{inline:?}");
    let body = review["body"].as_str().unwrap();
    assert!(
        body.contains("<summary>2 more findings on changed lines, not posted inline (--max-inline 1)</summary>"),
        "{body}"
    );
}

/// `--max-inline` shapes the post, so without `--github-pr` it would do
/// nothing: refused, not ignored.
#[test]
fn review_max_inline_without_github_pr_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("lib.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let out = support::quorum(home.path())
        .args(["review", file.to_str().unwrap(), "--max-inline", "3"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("--github-pr"), "{err}");
}

/// One rate-limited answer: the post is retried once, as it was, and the
/// run says it waited. GitHub signals the limit with 403 or 429.
#[test]
fn a_rate_limited_post_is_retried_once_and_then_posts_inline() {
    for status in [403u16, 429] {
        let fx = fixture();
        fx.rt.block_on(async {
            mount_reads(&fx.server, serde_json::json!([])).await;
            Mock::given(method("POST"))
                .and(path(REVIEWS))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "0")
                        .set_body_json(serde_json::json!({ "message": SECONDARY_LIMIT })),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&fx.server)
                .await;
            mount_post_ok(&fx.server).await;
        });

        let (code, err) = fx.report(&mediums(2), &[]);
        assert_eq!(code, Some(0), "{err}");
        let posts = fx.rt.block_on(posts(&fx.server));
        assert_eq!(posts.len(), 2, "{err}");
        assert_eq!(posts[0], posts[1], "the retry is the same request");
        assert_eq!(inline_titles(&posts[1]).len(), 2);
        assert!(
            err.contains(&format!(
                "GitHub rate-limited the review post ({status}); waiting 0s, then retrying once."
            )),
            "{err}"
        );
        assert!(err.contains("done (2 inline"), "{err}");
    }
}

/// GitHub keeps refusing the inline comments: the review is posted without
/// them, every finding is in its body, stderr says so, and the exit code is
/// the review's own.
#[test]
fn a_post_refused_twice_goes_up_without_inline_comments() {
    let fx = fixture();
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .and(has_inline_comments)
            .respond_with(rate_limited())
            .with_priority(1)
            .mount(&fx.server)
            .await;
        mount_post_ok(&fx.server).await;
    });

    // Seven findings under the default cap: five would go inline, two are
    // held back. The body-only review lists all seven.
    let (code, err) = fx.report(&mediums(7), &[]);
    assert_eq!(code, Some(0), "{err}");
    let posts = fx.rt.block_on(posts(&fx.server));
    assert_eq!(posts.len(), 3, "{err}");
    assert_eq!(inline_titles(&posts[0]).len(), 5);
    assert_eq!(posts[0], posts[1]);
    let last = &posts[2];
    assert!(last["comments"].as_array().unwrap().is_empty(), "{last:#}");
    let body = last["body"].as_str().unwrap();
    assert!(
        body.contains("<summary>7 findings on changed lines, not posted inline: GitHub rate-limited the inline comments</summary>"),
        "{body}"
    );
    for i in 1..=7 {
        let entry = format!("**~** Finding {i} — `correctness` `src/lib.rs:{i}`");
        assert!(body.contains(&entry), "missing {entry:?} in:\n{body}");
    }
    assert!(body.contains("| 0 inline, 7 in summary"), "{body}");
    assert!(
        err.contains("GitHub refused the retry (403); waiting 0s, then posting the review without inline comments: all 7 findings are listed in the review body."),
        "{err}"
    );
    assert!(err.contains("done (0 inline, 7 in summary"), "{err}");
}

/// The body-only post fails too: exit 3, having tried three times.
#[test]
fn exit_3_only_when_the_body_only_post_fails_too() {
    let fx = fixture();
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .respond_with(rate_limited())
            .mount(&fx.server)
            .await;
    });

    let (code, err) = fx.report(&mediums(2), &[]);
    assert_eq!(code, Some(3), "{err}");
    assert_eq!(fx.rt.block_on(posts(&fx.server)).len(), 3, "{err}");
    assert!(err.contains("GitHub post failed"), "{err}");
    assert!(err.contains("secondary rate limit"), "{err}");
}

/// A 403 that is not a rate limit (the token may not write reviews) is not
/// retried and not downgraded: one request, exit 3, as before.
#[test]
fn a_403_that_is_not_a_rate_limit_is_not_retried() {
    let fx = fixture();
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .respond_with(ResponseTemplate::new(403).set_body_json(
                serde_json::json!({ "message": "Resource not accessible by integration" }),
            ))
            .mount(&fx.server)
            .await;
    });

    let (code, err) = fx.report(&mediums(2), &[]);
    assert_eq!(code, Some(3), "{err}");
    assert_eq!(fx.rt.block_on(posts(&fx.server)).len(), 1, "{err}");
    assert!(err.contains("Resource not accessible"), "{err}");
    assert!(!err.contains("rate-limited"), "{err}");
}

/// What the PR's review listing says after a create-review request whose
/// connection was dropped before any answer.
#[derive(Clone, Copy, PartialEq)]
enum AfterDrop {
    /// GitHub created the review all the same: the listing has it.
    Created,
    /// It did not: the listing is empty.
    NotCreated,
    /// The listing answers 500, so nobody can tell.
    Unreadable,
    /// It did not, and a push moved the PR's head in the meantime.
    HeadMoved,
}

type Posts = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

/// A GitHub that reads the first create-review POST and closes the
/// connection without answering (wiremock always answers), then behaves.
/// Returns its base URL and the create-review bodies it received.
fn github_dropping_the_first_post(after: AfterDrop) -> (String, Posts) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let posts = Posts::default();
    let seen = posts.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let mut parts = request_line.split_whitespace();
            let verb = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            let route = target.split('?').next().unwrap_or("");

            let (status, answer) = match (verb, route) {
                ("GET", "/repos/acme/widget/pulls/7") => {
                    let moved = after == AfterDrop::HeadMoved && !seen.lock().unwrap().is_empty();
                    let sha = if moved { "b" } else { "a" }.repeat(40);
                    (200, serde_json::json!({"head": {"sha": sha}}))
                }
                ("GET", "/user") => (200, serde_json::json!({"login": BOT})),
                ("GET", "/repos/acme/widget/pulls/7/comments") => (200, serde_json::json!([])),
                ("GET", REVIEWS) => {
                    let first = seen.lock().unwrap().first().cloned();
                    match (after, first) {
                        (AfterDrop::Unreadable, _) => (500, serde_json::json!({})),
                        (AfterDrop::Created, Some(sent)) => (
                            200,
                            serde_json::json!([{
                                "id": 901, "body": sent["body"], "user": {"login": BOT}
                            }]),
                        ),
                        _ => (200, serde_json::json!([])),
                    }
                }
                ("POST", REVIEWS) => {
                    let mut seen = seen.lock().unwrap();
                    seen.push(serde_json::from_slice(&body).unwrap());
                    if seen.len() == 1 {
                        // Dropped unanswered.
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        continue;
                    }
                    (200, serde_json::json!({"id": 900}))
                }
                _ => (404, serde_json::json!({"message": "Not Found"})),
            };
            let answer = answer.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (base, posts)
}

fn report_after_a_dropped_post(after: AfterDrop) -> (Option<i32>, String, usize) {
    let (base, posts) = github_dropping_the_first_post(after);
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (code, err) = report(home.path(), &base, work.path(), &mediums(2), &[]);
    let sent = posts.lock().unwrap().len();
    (code, err, sent)
}

/// The connection died after the request went out, and GitHub had created
/// the review: it is found by this run's marker and not posted again.
#[test]
fn a_post_lost_in_transit_that_created_the_review_is_not_posted_twice() {
    let (code, err, sent) = report_after_a_dropped_post(AfterDrop::Created);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(sent, 1, "posted again: {err}");
    assert!(
        err.contains("but review 901 from this run is on the PR; not posting it again."),
        "{err}"
    );
}

/// The connection died and the PR has no review from this run: one retry.
#[test]
fn a_post_lost_in_transit_that_created_nothing_is_retried_once() {
    let (code, err, sent) = report_after_a_dropped_post(AfterDrop::NotCreated);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(sent, 2, "{err}");
    assert!(
        err.contains("no review from this run is on the PR, so retrying once."),
        "{err}"
    );
    assert!(err.contains("done (2 inline"), "{err}");
}

/// The connection died, nothing was created, and a push moved the head
/// while the request hung: the retry would put the old commit's findings on
/// the new head, so nothing more is posted.
#[test]
fn a_post_lost_in_transit_is_not_retried_after_the_head_moved() {
    let (code, err, sent) = report_after_a_dropped_post(AfterDrop::HeadMoved);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(sent, 1, "retried on a moved head: {err}");
    assert!(err.contains(&"b".repeat(40)), "{err}");
}

/// The connection died and the PR's reviews cannot be read: no retry, since
/// it could post the review twice. Exit 3, saying so.
#[test]
fn a_post_lost_in_transit_is_not_retried_when_its_outcome_cannot_be_checked() {
    let (code, err, sent) = report_after_a_dropped_post(AfterDrop::Unreadable);
    assert_eq!(code, Some(3), "{err}");
    assert_eq!(sent, 1, "{err}");
    assert!(
        err.contains("whether GitHub created it could not be checked"),
        "{err}"
    );
    assert!(err.contains("a retry could post the review twice"), "{err}");
}

/// The body-only fallback through `review --github-pr`: the run keeps the
/// review's own exit code (1 here, for a medium finding), not 3 and not 0.
#[test]
fn review_github_pr_keeps_the_reviews_exit_code_after_the_body_only_fallback() {
    let fx = fixture();
    let src = "use std::time::SystemTime;\nfn main() {\n    let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();\n    println!(\"{:?}\", t);\n}\n";
    std::fs::write(fx.work.path().join("lib.rs"), src).unwrap();
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    std::fs::write(
        fx.work.path().join("pr.diff"),
        format!("--- /dev/null\n+++ b/lib.rs\n@@ -0,0 +1,5 @@\n{added}"),
    )
    .unwrap();
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .and(has_inline_comments)
            .respond_with(rate_limited())
            .with_priority(1)
            .mount(&fx.server)
            .await;
        mount_post_ok(&fx.server).await;
    });
    let review = |extra: &[&str]| {
        let out = quorum_at(fx.home.path(), &fx.server.uri())
            .current_dir(fx.work.path())
            .args(["review", "lib.rs", "--diff-file", "pr.diff"])
            .args(extra)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (alone, err) = review(&[]);
    assert_eq!(alone, Some(1), "the review alone: {err}");
    let (posted, err) = review(&["--github-pr", "7", "--github-repo", "acme/widget"]);
    assert_eq!(posted, Some(1), "{err}");
    let posts = fx.rt.block_on(posts(&fx.server));
    assert_eq!(posts.len(), 3, "{err}");
    assert!(posts[2]["comments"].as_array().unwrap().is_empty());
    assert!(
        err.contains("posting the review without inline comments"),
        "{err}"
    );
}

/// Rate-limited, then refused for another reason (the head moved during
/// the wait, say): that is not the inline comments' doing, so the review is
/// not downgraded to body-only. Exit 3 with GitHub's reason.
#[test]
fn a_retry_refused_for_another_reason_is_exit_3_not_a_body_only_review() {
    let fx = fixture();
    fx.rt.block_on(async {
        mount_reads(&fx.server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .respond_with(rate_limited())
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&fx.server)
            .await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .respond_with(
                ResponseTemplate::new(422)
                    .set_body_json(serde_json::json!({ "message": "Unprocessable Entity" })),
            )
            .mount(&fx.server)
            .await;
    });

    let (code, err) = fx.report(&mediums(2), &[]);
    assert_eq!(code, Some(3), "{err}");
    assert_eq!(fx.rt.block_on(posts(&fx.server)).len(), 2, "{err}");
    assert!(err.contains("GitHub API error (422)"), "{err}");
    assert!(!err.contains("without inline comments"), "{err}");
}

/// A push lands while the post waits on the rate limit: the retry would put
/// the old commit's findings on the new head and dismiss its review, so
/// nothing more is posted. As with a stale `--head-sha`, that is exit 0.
#[test]
fn a_push_during_the_rate_limit_wait_stops_the_retry() {
    let fx = fixture();
    let head = |sha: &str| ok(serde_json::json!({"head": {"sha": sha.repeat(40)}}));
    fx.rt.block_on(async {
        // The head is `aaaa...` when the run starts and `bbbb...` after.
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7"))
            .respond_with(head("a"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&fx.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7"))
            .respond_with(head("b"))
            .with_priority(2)
            .mount(&fx.server)
            .await;
        mount_reads(&fx.server, serde_json::json!([])).await;
        Mock::given(method("POST"))
            .and(path(REVIEWS))
            .respond_with(rate_limited())
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&fx.server)
            .await;
        mount_post_ok(&fx.server).await;
    });

    let (code, err) = fx.report(&mediums(2), &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(fx.rt.block_on(posts(&fx.server)).len(), 1, "{err}");
    assert!(
        err.contains(&format!(
            "Not posting: PR #7's head moved to {} while waiting on GitHub's rate limit, and these findings are for {}.",
            "b".repeat(40),
            "a".repeat(40)
        )),
        "{err}"
    );
}
