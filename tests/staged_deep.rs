//! `QUORUM_STAGED=1` (#936): `--deep` runs as stages in place of the tool
//! loop. One request lists candidates and the lookups that would settle
//! them, quorum runs the lookups, and one request in a fresh conversation
//! verifies. Off by default: unset, empty or `0` is the loop. These pin the
//! wiring through the binary; the stages are tested in
//! `src/agent/stages.rs`.
//!
//! `staged_deep` is hand-written, like the other deep cassettes: one object
//! with `candidates` and `verdicts`, so it answers both requests, and every
//! turn of the loop too. Its two candidates ask for a definition (both), a
//! search that matches nothing, a line of `src/b.rs`, `fixtures/planted.rs`,
//! and something that is not a lookup.
mod support;

use std::path::Path;

const SETTING: &str = "QUORUM_STAGED";
const CASSETTE: &str = "staged_deep";

/// A repository whose change adds `src/a.rs` and `src/c.rs`; `src/a.rs`
/// calls `checked_total`, which `src/b.rs` defines.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for sub in [".git", "src", "fixtures"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    let write = |path: &str, text: &str| std::fs::write(dir.path().join(path), text).unwrap();
    write("Cargo.toml", "[package]\nname = \"p\"\n");
    write(
        "src/b.rs",
        "pub fn checked_total(xs: &[u32]) -> u32 {\n    xs.iter().sum()\n}\n",
    );
    write("fixtures/planted.rs", "pub fn planted_helper() {}\n");
    let mut patch = String::new();
    for (path, text) in [
        (
            "src/a.rs",
            "fn report() -> u32 {\n    checked_total(&[1, 2])\n}\n",
        ),
        ("src/c.rs", "pub fn elsewhere_in_the_change() {}\n"),
    ] {
        write(path, text);
        patch.push_str(&format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
            text.lines().count()
        ));
        for line in text.lines() {
            patch.push_str(&format!("+{line}\n"));
        }
    }
    write("change.patch", &patch);
    dir
}

/// A `--deep` review of `files` in `dir` under its change.
fn deep_review(
    dir: &Path,
    env: &[(&str, &str)],
    files: &[&str],
    extra: &[&str],
) -> (std::process::Output, Vec<serde_json::Value>) {
    let home = tempfile::tempdir().unwrap();
    support::with_cassette(home.path(), CASSETTE, |mut cmd| {
        cmd.envs(env.iter().copied())
            .args(["review", "--json", "--skip-context7", "--deep"])
            .arg("--diff-file")
            .arg(dir.join("change.patch"))
            .args(extra)
            .args(files.iter().map(|f| dir.join(f)))
            .output()
            .unwrap()
    })
}

fn message(req: &serde_json::Value, role: &str) -> String {
    let messages = req["messages"].as_array().unwrap();
    let of_role: Vec<&str> = messages
        .iter()
        .filter(|m| m["role"] == role)
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(of_role.len(), 1, "one {role} message: {messages:?}");
    of_role[0].to_string()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Two requests per file on both deep paths: neither offers a tool, and the
/// second is a conversation of its own with the same view of the file, what
/// the lookups returned, and nothing else of the first.
#[test]
fn on_a_file_costs_two_requests_and_the_second_starts_fresh() {
    for (files, parallel) in [(&["src/a.rs"][..], "1"), (&["src/a.rs", "src/c.rs"], "4")] {
        let dir = project();
        let (out, sent) = deep_review(
            dir.path(),
            &[(SETTING, "1")],
            files,
            &["--parallel", parallel],
        );
        let stderr = stderr(&out);
        assert!(matches!(out.status.code(), Some(1..=2)), "{stderr}");
        assert_eq!(sent.len(), 2 * files.len(), "{stderr}");
        for req in &sent {
            assert_eq!(req["messages"].as_array().map(Vec::len), Some(2));
            assert!(
                req["tools"].as_array().is_none_or(Vec::is_empty),
                "{:?}",
                req["tools"]
            );
        }
        let (verify, first): (Vec<_>, Vec<_>) = sent
            .iter()
            .filter(|r| message(r, "system").contains("a.rs`"))
            .partition(|r| message(r, "user").contains("Now verify each numbered candidate"));
        assert_eq!((first.len(), verify.len()), (1, 1), "{stderr}");
        let (first, verify) = (first[0], verify[0]);

        assert!(message(first, "user").contains("+pub fn elsewhere_in_the_change()"));
        let user = message(verify, "user");
        assert_eq!(message(verify, "system"), message(first, "system"));
        assert!(message(verify, "system").contains("2|     checked_total("));
        assert!(user.contains("xs.iter().sum()"), "the definition: {user}");
        assert!(
            user.contains("\n1. src/a.rs:2: checked_total() may not check anything\n"),
            "{user}"
        );
        let whole = format!("{}{user}", message(verify, "system"));
        for from_the_first in ["elsewhere_in_the_change", "seen-in-the-first-pass"] {
            assert!(!whole.contains(from_the_first), "{from_the_first}: {whole}");
        }
    }
}

/// The findings and the per-file line, as the loop reports them, with what
/// became of the lookups. Asked: the definition (once for both candidates),
/// the search, the two reads and the unreadable one.
#[test]
fn on_the_findings_and_the_line_report_the_verdicts_and_the_lookups() {
    let dir = project();
    let (out, _) = deep_review(dir.path(), &[(SETTING, "1")], &["src/a.rs"], &[]);
    let stderr = stderr(&out);
    assert!(
        stderr.contains(
            "src/a.rs: candidates 2; confirmed 1, unconfirmed 1, refuted 0; \
             lookups asked 5, run 4, empty 1, failed 0, dropped 1"
        ),
        "{stderr}"
    );
    let files: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    let found: Vec<(&str, &str, &str)> = files
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["source"].get("llm").is_some())
        .map(|f| {
            let text = |k: &str| f[k].as_str().unwrap_or_default();
            (text("title"), text("verify_verdict"), text("severity"))
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                "checked_total() does not check for overflow",
                "confirmed",
                "high"
            ),
            (
                "Unconfirmed: report() may depend on the planted helper",
                "unconfirmed",
                "medium"
            ),
        ],
        "{files:#}"
    );
}

/// `--deep-tool-calls` is the lookups a file may run. With one, the shared
/// definition runs and the verifier is told the others did not.
#[test]
fn the_tool_call_limit_is_the_lookup_limit() {
    for (env, extra) in [
        (vec![(SETTING, "1")], &["--deep-tool-calls", "1"][..]),
        (vec![(SETTING, "1"), ("QUORUM_DEEP_TOOL_CALLS", "1")], &[]),
    ] {
        let dir = project();
        let (out, sent) = deep_review(dir.path(), &env, &["src/a.rs"], extra);
        let stderr = stderr(&out);
        assert!(
            stderr.contains("lookups asked 5, run 1, empty 0, failed 0, dropped 4"),
            "{stderr}"
        );
        let user = message(&sent[1], "user");
        assert!(user.contains("xs.iter().sum()"), "{user}");
        assert_eq!(user.matches("not run, over the limit of 1").count(), 3);
    }
}

/// The trust boundary: a file `.quorum/review.toml` keeps from the model is
/// refused, the verifier is told so, and the run says it once.
#[test]
fn a_lookup_of_a_file_review_toml_excludes_is_refused() {
    let review = |config: &str| {
        let dir = project();
        std::fs::create_dir_all(dir.path().join(".quorum")).unwrap();
        std::fs::write(dir.path().join(".quorum/review.toml"), config).unwrap();
        let (out, sent) = deep_review(dir.path(), &[(SETTING, "1")], &["src/a.rs"], &[]);
        (stderr(&out), message(&sent[1], "user"), sent)
    };
    let (stderr, user, sent) = review("[[scope]]\npaths = [\"fixtures/**\"]\naxes = []\n");
    assert!(
        !serde_json::to_string(&sent)
            .unwrap()
            .contains("planted_helper")
    );
    assert!(
        user.contains(
            "'fixtures/planted.rs' is kept from the model by the repository's review config"
        ),
        "{user}"
    );
    assert!(
        stderr.contains("run 4, empty 1, failed 1, dropped 1"),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("1 read_file call(s) refused").count(),
        1,
        "{stderr}"
    );

    // Without the scope the same lookup returns the file.
    let (_, user, _) = review("");
    assert!(user.contains("pub fn planted_helper()"), "{user}");
}

/// What the verifier refuted is in the trace with its reason, since no output
/// shows it. The loop and the stages both.
#[test]
fn a_refuted_candidate_is_in_the_trace() {
    for staged in ["0", "1"] {
        let dir = project();
        let home = tempfile::tempdir().unwrap();
        let (out, _) = support::with_cassette(home.path(), "staged_deep_refuted", |mut cmd| {
            cmd.env(SETTING, staged)
                .args(["review", "--json", "--skip-context7", "--deep", "--trace"])
                .arg("--diff-file")
                .arg(dir.path().join("change.patch"))
                .arg(dir.path().join("src/a.rs"))
                .output()
                .unwrap()
        });
        assert!(stderr(&out).contains("refuted 1;"), "{}", stderr(&out));
        let trace = std::fs::read_to_string(home.path().join(".quorum/trace.jsonl")).unwrap();
        let line = trace
            .lines()
            .find(|l| l.contains("candidate refuted"))
            .unwrap_or_else(|| panic!("{staged}: {trace}"));
        let fields = &serde_json::from_str::<serde_json::Value>(line).unwrap()["fields"];
        assert_eq!(fields["line"], 2);
        for (field, says) in [
            ("file", "src/a.rs"),
            ("candidate_file", "src/b.rs"),
            ("candidate", "checked_total() may not check anything"),
            ("reason", "src/b.rs:2 sums every element"),
        ] {
            assert!(fields[field].as_str().unwrap().contains(says), "{line}");
        }
    }
}

/// Off, it is the loop: tools offered, and three requests on one history.
#[test]
fn unset_empty_or_0_is_the_loop() {
    for env in [vec![], vec![(SETTING, "")], vec![(SETTING, "0")]] {
        let dir = project();
        let (out, sent) = deep_review(dir.path(), &env, &["src/a.rs"], &[]);
        let stderr = stderr(&out);
        assert_eq!(sent.len(), 3, "{env:?}: {stderr}");
        assert_eq!(sent[0]["tools"].as_array().map(Vec::len), Some(3));
        assert!(!stderr.contains("lookups"), "{env:?}: {stderr}");
    }
}

/// A typo, and the two settings that end the loop with one findings turn,
/// are exit 3 naming what to change, before any request.
#[test]
fn an_invalid_or_contradicted_setting_is_exit_3_before_any_request() {
    for (env, extra, named) in [
        (
            vec![(SETTING, "yes")],
            &[][..],
            &["QUORUM_STAGED=\"yes\""][..],
        ),
        (
            vec![(SETTING, "1")],
            &["--deep-single-pass"],
            &["QUORUM_STAGED=1", "--deep-single-pass"],
        ),
        (
            vec![(SETTING, "1"), ("QUORUM_DEEP_CANDIDATES", "0")],
            &[],
            &["QUORUM_STAGED=1", "QUORUM_DEEP_CANDIDATES=0"],
        ),
    ] {
        let dir = project();
        let (out, sent) = deep_review(dir.path(), &env, &["src/a.rs"], extra);
        let stderr = stderr(&out);
        assert_eq!(out.status.code(), Some(3), "{env:?}: {stderr}");
        for name in named {
            assert!(stderr.contains(name), "{env:?}: {stderr}");
        }
        assert!(sent.is_empty(), "{env:?}: {sent:?}");
    }
}
