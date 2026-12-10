//! `quorum feedback --pull` (#734): turn replies to quorum's inline PR
//! comments into feedback rows, so CI findings on any repository feed the
//! calibrator without a local triage session.
//!
//! Pure parsing and planning live here; fetching is in `github_report`, and
//! recording reuses `run_feedback_inner` on the Human path.

use crate::feedback::FpKind;
use std::collections::HashSet;

/// One review comment as GitHub returns it, reduced to what pulling needs.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewComment {
    pub id: u64,
    pub in_reply_to_id: Option<u64>,
    pub path: String,
    pub body: String,
    pub author_login: String,
    /// `OWNER`, `MEMBER`, `COLLABORATOR`, `CONTRIBUTOR`, `NONE`, ...
    pub author_association: String,
}

/// What quorum's inline comment says about the finding it was posted for.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineFinding {
    pub title: String,
    pub category: String,
    /// The reviewer model, when the finding came from one (`None` for
    /// rule findings, whose footer names the scanner instead).
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplyVerdict {
    /// `tp`, `fp`, `partial` or `wontfix`, as `cli::parse_verdict` takes it.
    pub verdict: &'static str,
    pub fp_kind: Option<FpKind>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedVerdict {
    pub parent_comment_id: u64,
    pub reply_id: u64,
    pub file: String,
    pub finding: InlineFinding,
    pub verdict: ReplyVerdict,
}

/// Parse quorum's inline comment body (`github_report::render_inline_comment`).
/// `None` for any comment that is not ours.
pub fn parse_inline(body: &str) -> Option<InlineFinding> {
    crate::github_report::parse_inline_fingerprint(body)?;
    let mut title_cat = None;
    let mut source = None;
    for line in body.lines().map(str::trim) {
        if title_cat.is_none()
            && let Some(rest) = ["**!** ", "**~** ", "**-** "]
                .iter()
                .find_map(|p| line.strip_prefix(p))
            && let Some((title, cat)) = rest.rsplit_once(" — `")
        {
            title_cat = Some((title.to_string(), cat.trim_end_matches('`').to_string()));
        }
        if let Some(inner) = line
            .strip_prefix("*quorum ")
            .and_then(|l| l.strip_suffix('*'))
            && let Some((_version, src)) = inner.split_once(" | ")
        {
            source = Some(src.trim().to_string());
        }
    }
    let (title, category) = title_cat?;
    let model = source.filter(|s| !matches!(s.as_str(), "local-ast" | "ast-grep" | ""));
    Some(InlineFinding {
        title,
        category,
        model,
    })
}

/// Parse a reply's first non-empty line:
/// `tp`, `tp: <reason>`, `fp: <reason>`, `fp <kind>: <reason>`,
/// `fp compensating-control <ref>: <reason>`, `partial: <reason>`,
/// `wontfix: <reason>`. Anything else is not a verdict (ordinary discussion).
pub fn parse_reply(body: &str) -> Option<ReplyVerdict> {
    let line = body.lines().map(str::trim).find(|l| !l.is_empty())?;
    // `: ` (colon-space), so a `file:line` reference stays whole.
    let (head, reason) = match line.split_once(": ") {
        Some((h, r)) => (h.trim(), r.trim().to_string()),
        None => (line.trim_end_matches(':'), String::new()),
    };
    let mut words = head.split_whitespace();
    let verdict = match words.next()?.to_ascii_lowercase().as_str() {
        "tp" => "tp",
        "fp" => "fp",
        "partial" => "partial",
        "wontfix" => "wontfix",
        _ => return None,
    };
    let kind = words.next().map(str::to_ascii_lowercase);
    let extra = words.next().map(str::to_string);
    if words.next().is_some() {
        return None;
    }
    let fp_kind = match (verdict, kind.as_deref()) {
        (_, None) => None,
        ("fp", Some("hallucination")) => Some(FpKind::Hallucination),
        ("fp", Some("trust-model")) => Some(FpKind::TrustModelAssumption),
        ("fp", Some("pattern-overgeneralization")) => Some(FpKind::PatternOvergeneralization {
            discriminator_hint: None,
        }),
        ("fp", Some("out-of-scope")) => Some(FpKind::OutOfScope {
            tracked_in: extra.clone(),
        }),
        ("fp", Some("compensating-control")) => Some(FpKind::CompensatingControl {
            reference: extra.clone()?,
        }),
        _ => return None,
    };
    if extra.is_some()
        && !matches!(
            fp_kind,
            Some(FpKind::OutOfScope { .. } | FpKind::CompensatingControl { .. })
        )
    {
        return None;
    }
    // The project rule: every verdict carries a reason. A bare `tp` is the
    // one exception -- agreeing with the finding needs no argument.
    if reason.is_empty() && verdict != "tp" {
        return None;
    }
    Some(ReplyVerdict {
        verdict,
        fp_kind,
        reason: if reason.is_empty() {
            "confirmed in a PR reply".into()
        } else {
            reason
        },
    })
}

/// The comment ids the pull ledger (`feedback_pulled.jsonl`) records for
/// `repo_key` (lowercase `owner/repo`): comments a verdict was pulled from.
/// `feedback --pull` skips them; posting (#775) treats them as answered.
pub fn pulled_comment_ids(ledger_text: &str, repo_key: &str) -> HashSet<u64> {
    ledger_text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["repo"] == repo_key)
        .filter_map(|v| v["comment_id"].as_u64())
        .collect()
}

/// A first filter on who may decide verdicts: on a public repository anyone
/// can reply to a review comment. The association alone does not prove push
/// access (a MEMBER can be read-only), so `plan` also requires the login to
/// be in the caller's set of confirmed writers.
fn trusted(association: &str) -> bool {
    matches!(association, "OWNER" | "MEMBER" | "COLLABORATOR")
}

/// Whether `QUORUM_GITHUB_API_BASE` may receive the GitHub token: https to
/// any host, or plain http only to a loopback host, and never with
/// credentials in the URL. Parsed, not prefix-matched:
/// `http://localhost:80@evil.example` has host `evil.example`.
pub fn api_base_allowed(base: &str) -> bool {
    let Ok(u) = url::Url::parse(base) else {
        return false;
    };
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    match u.scheme() {
        "https" => u.host().is_some(),
        "http" => {
            matches!(
                u.host(),
                Some(url::Host::Domain("localhost"))
                    | Some(url::Host::Ipv4(_))
                    | Some(url::Host::Ipv6(_))
            ) && match u.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => true,
            }
        }
        _ => false,
    }
}

/// The inline marker is public, so a lookalike comment proves nothing. A
/// finding comment counts only when CI's bot posted it, or someone who can
/// push did (`quorum review --github-pr` run locally).
fn posted_by_quorum(c: &ReviewComment, writers: &HashSet<String>) -> bool {
    c.author_login == "github-actions[bot]"
        || (trusted(&c.author_association) && writers.contains(&c.author_login))
}

/// Logins whose push access must be confirmed before `plan` can use them:
/// trusted-association authors of comments that look like ours (other than
/// the bot) and of replies to them. The association alone does not prove
/// write access, for parents or replies (CodeRabbit on #744).
pub fn candidate_repliers(comments: &[ReviewComment]) -> HashSet<String> {
    let ours = |id: u64| {
        comments
            .iter()
            .any(|q| q.id == id && parse_inline(&q.body).is_some())
    };
    comments
        .iter()
        .filter(|c| trusted(&c.author_association) && c.author_login != "github-actions[bot]")
        .filter(|c| match c.in_reply_to_id {
            Some(p) => ours(p),
            None => parse_inline(&c.body).is_some(),
        })
        .map(|c| c.author_login.clone())
        .collect()
}

/// The verdicts to record: for each quorum comment not yet ingested, the
/// earliest trusted reply that parses. One verdict per finding comment, ever
/// -- feedback rows cannot be retracted (#514).
pub fn plan(
    comments: &[ReviewComment],
    ingested: &HashSet<u64>,
    writers: &HashSet<String>,
) -> Vec<PlannedVerdict> {
    let mut out = Vec::new();
    for parent in comments {
        if parent.in_reply_to_id.is_some()
            || ingested.contains(&parent.id)
            || !posted_by_quorum(parent, writers)
        {
            continue;
        }
        let Some(finding) = parse_inline(&parent.body) else {
            continue;
        };
        let mut replies: Vec<&ReviewComment> = comments
            .iter()
            .filter(|c| {
                c.in_reply_to_id == Some(parent.id)
                    && trusted(&c.author_association)
                    && writers.contains(&c.author_login)
            })
            .collect();
        replies.sort_by_key(|c| c.id);
        if let Some((reply, verdict)) = replies
            .into_iter()
            .find_map(|r| parse_reply(&r.body).map(|v| (r, v)))
        {
            out.push(PlannedVerdict {
                parent_comment_id: parent.id,
                reply_id: reply.id,
                file: parent.path.clone(),
                finding: finding.clone(),
                verdict,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const INLINE: &str = "<!-- quorum-inline:v1 fp=0123456789abcdef -->\n**~** Expression operands can be mistaken for hardcoded secrets — `correctness`\n\nA valid reference such as ...\n\n*quorum 0.34.0 | gpt-6.1-terra*";
    const RULE_INLINE: &str = "<!-- quorum-inline:v1 fp=fedcba9876543210 -->\n**-** string-byte-slice: Byte-index slicing — `correctness`\n\nbody\n\n*quorum 0.34.0 | ast-grep*";

    fn c(id: u64, parent: Option<u64>, body: &str, assoc: &str) -> ReviewComment {
        ReviewComment {
            id,
            in_reply_to_id: parent,
            path: "src/analysis.rs".into(),
            body: body.into(),
            author_login: if parent.is_none() && assoc == "NONE" {
                "github-actions[bot]".into()
            } else {
                "someone".into()
            },
            author_association: assoc.into(),
        }
    }

    #[test]
    fn parses_our_inline_comment_and_ignores_others() {
        let f = parse_inline(INLINE).unwrap();
        assert_eq!(
            f.title,
            "Expression operands can be mistaken for hardcoded secrets"
        );
        assert_eq!(f.category, "correctness");
        assert_eq!(f.model.as_deref(), Some("gpt-6.1-terra"));
        assert_eq!(parse_inline(RULE_INLINE).unwrap().model, None);
        assert_eq!(parse_inline("**Major** CodeRabbit says hi"), None);
    }

    #[test]
    fn api_base_must_be_https_or_loopback_http() {
        for ok in [
            "https://api.github.com",
            "https://ghe.example/api/v3",
            "http://127.0.0.1:8080",
            "http://localhost:9000",
            "http://[::1]:80",
        ] {
            assert!(api_base_allowed(ok), "{ok}");
        }
        for no in [
            "http://localhost:80@evil.example",
            "http://127.0.0.1:1@evil.example/",
            "http://evil.example",
            "http://10.0.0.5:80",
            "https://user:pw@api.github.com",
            "ftp://127.0.0.1",
            "not a url",
        ] {
            assert!(!api_base_allowed(no), "{no}");
        }
    }

    #[test]
    fn reply_grammar() {
        let v = parse_reply("tp").unwrap();
        assert_eq!((v.verdict, v.fp_kind), ("tp", None));
        let v = parse_reply("FP hallucination: no such function\nmore text").unwrap();
        assert_eq!(v.verdict, "fp");
        assert_eq!(v.fp_kind, Some(FpKind::Hallucination));
        assert_eq!(v.reason, "no such function");
        let v = parse_reply("fp out-of-scope #661: pre-existing").unwrap();
        assert_eq!(
            v.fp_kind,
            Some(FpKind::OutOfScope {
                tracked_in: Some("#661".into())
            })
        );
        let v = parse_reply("fp compensating-control src/x.rs:10: validated upstream").unwrap();
        assert_eq!(
            v.fp_kind,
            Some(FpKind::CompensatingControl {
                reference: "src/x.rs:10".into()
            })
        );
        assert_eq!(parse_reply("wontfix: accepted").unwrap().verdict, "wontfix");
        // Not verdicts: no reason, unknown kind, compensating-control without a reference, prose.
        for no in [
            "fp",
            "partial",
            "fp sloppy: x",
            "fp compensating-control: x",
            "Good catch, fixed in abc123",
            "",
        ] {
            assert_eq!(parse_reply(no), None, "{no:?}");
        }
    }

    #[test]
    fn plan_takes_the_first_trusted_parseable_reply_once() {
        let comments = vec![
            c(1, None, INLINE, "NONE"),
            c(2, Some(1), "fp: drive-by says no", "NONE"),
            c(3, Some(1), "Thanks, looking", "OWNER"),
            c(4, Some(1), "tp: fixed in abc", "OWNER"),
            c(5, Some(1), "fp: changed my mind", "OWNER"),
            c(6, None, RULE_INLINE, "NONE"),
            c(7, None, "**Major** not ours", "NONE"),
            c(8, Some(7), "tp", "OWNER"),
            c(9, None, INLINE, "NONE"),
            // A lookalike posted by a drive-by contributor, "confirmed" by the owner.
            ReviewComment {
                author_login: "mallory".into(),
                ..c(10, None, INLINE, "CONTRIBUTOR")
            },
            c(11, Some(10), "fp: planted", "OWNER"),
            // A read-only MEMBER posting a lookalike: association is not push access.
            ReviewComment {
                author_login: "reader".into(),
                ..c(12, None, INLINE, "MEMBER")
            },
            c(13, Some(12), "fp: planted too", "OWNER"),
        ];
        let writers = HashSet::from(["someone".to_string()]);
        let planned = plan(&comments, &HashSet::new(), &writers);
        assert_eq!(planned.len(), 1, "{planned:?}");
        assert_eq!((planned[0].parent_comment_id, planned[0].reply_id), (1, 4));
        assert_eq!(planned[0].verdict.verdict, "tp");
        // Already ingested: nothing.
        assert!(plan(&comments, &HashSet::from([1]), &writers).is_empty());
        // The read-only member is a candidate to check, and stays out unless confirmed.
        assert!(candidate_repliers(&comments).contains("reader"));
        // A MEMBER without confirmed push access is not a writer.
        assert!(plan(&comments, &HashSet::new(), &HashSet::new()).is_empty());
    }
}
