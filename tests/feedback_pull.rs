//! `quorum feedback --pull` (#734) against a mock GitHub: replies to
//! quorum's inline comments become feedback rows, once.
mod support;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn inline(fp: &str, title: &str) -> String {
    format!(
        "<!-- quorum-inline:v1 fp={fp} -->\n**~** {title} — `correctness`\n\ndetails\n\n*quorum 0.34.0 | gpt-6.1-terra*"
    )
}

fn comment(
    id: u64,
    reply_to: Option<u64>,
    body: &str,
    login: &str,
    assoc: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "in_reply_to_id": reply_to, "path": "src/lib.rs", "body": body,
        "user": {"login": login}, "author_association": assoc,
    })
}

fn rows(home: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(home.join(".quorum/feedback.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn replies_become_verdicts_once() {
    let comments = serde_json::json!([
        comment(
            1,
            None,
            &inline("0000000000000001", "Off-by-one in window"),
            "github-actions[bot]",
            "NONE"
        ),
        comment(2, Some(1), "tp: fixed in abc123", "maintainer", "OWNER"),
        comment(
            3,
            None,
            &inline("0000000000000002", "Unchecked index"),
            "github-actions[bot]",
            "NONE"
        ),
        comment(
            4,
            Some(3),
            "fp hallucination: no such call",
            "maintainer",
            "MEMBER"
        ),
        comment(
            5,
            None,
            &inline("0000000000000003", "Unanswered finding"),
            "github-actions[bot]",
            "NONE"
        ),
        // Drive-by reply from someone without push access: discussion, not a label.
        comment(6, Some(5), "fp: nah", "stranger", "NONE"),
        // An org member with read-only access: association alone is not enough.
        comment(7, Some(5), "fp: read-only says no", "reader", "MEMBER"),
    ]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        // GitHub names are case-insensitive: the same PR under two spellings.
        for repo in ["acme/widget", "ACME/Widget"] {
            Mock::given(method("GET"))
                .and(path(format!("/repos/{repo}/pulls/7/comments")))
                .respond_with(ResponseTemplate::new(200).set_body_json(comments.clone()))
                .mount(&server)
                .await;
        }
        for (login, perm) in [("maintainer", "admin"), ("reader", "read")] {
            Mock::given(method("GET"))
                .and(wiremock::matchers::path_regex(format!(
                    "(?i)^/repos/acme/widget/collaborators/{login}/permission$"
                )))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"permission": perm})),
                )
                .mount(&server)
                .await;
        }
        server
    });
    let home = tempfile::tempdir().unwrap();
    let pull_as = |spec: &str| {
        support::quorum(home.path())
            .env("GITHUB_TOKEN", "ghp-not-a-real-token")
            .env("QUORUM_GITHUB_API_BASE", server.uri())
            .args(["feedback", "--pull", spec])
            .output()
            .unwrap()
    };
    let pull = || pull_as("acme/widget#7");

    let out = pull();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = rows(home.path());
    assert_eq!(got.len(), 2, "{got:#?}");
    let by = |t: &str| {
        got.iter()
            .find(|r| r["finding_title"] == t)
            .unwrap_or_else(|| panic!("no row for {t}"))
    };
    let tp = by("Off-by-one in window");
    assert_eq!(tp["verdict"], "tp");
    assert_eq!(tp["model"], "gpt-6.1-terra");
    assert_eq!(tp["finding_category"], "correctness");
    let fp = by("Unchecked index");
    assert_eq!(fp["verdict"], "fp");
    assert_eq!(fp["reason"], "no such call");
    assert!(
        fp["fp_kind"].to_string().contains("hallucination"),
        "{}",
        fp["fp_kind"]
    );

    // A second pull records nothing: rows cannot be retracted (#514).
    let out = pull();
    assert!(out.status.success());
    assert_eq!(rows(home.path()).len(), 2);
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("Pulled 0 verdict(s) from acme/widget#7 (2 already pulled)"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // ...nor does the same repository spelled differently.
    let out = pull_as("ACME/Widget#7");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(rows(home.path()).len(), 2);
}
