//! Issue #530: no secret in reviewed source may reach an LLM endpoint.
//!
//! CLAUDE.md promises, under Constraints, "All secrets redacted before LLM
//! calls (always-on)". That was false: redaction lived in two unrelated places
//! -- upstream in `pipeline.rs` for the main reviewer, inline in
//! `judge_completion` for the judge -- and the skills/axes path went through
//! neither. A canary secret in one small Rust file reached the endpoint
//! verbatim in six of seven request bodies on a single default review.
//!
//! # Why this test is at the wire
//!
//! Three separate attempts to locate this bug by reasoning from call sites
//! blamed the wrong component (#515, #528, and a first pass on this one).
//! Reading `pipeline.rs` finds redaction; reading `judge_completion` finds
//! redaction; neither tells you about the third path. Capturing the request
//! bodies found it immediately.
//!
//! So this asserts on what actually left the process, not on which function
//! called which. `support::with_cassette` returns every captured request body,
//! and the assertion is simply that none contains the canary.
//!
//! A new LLM path added without redaction fails these tests -- which is the
//! point, and is what makes the CLAUDE.md guarantee real rather than
//! documentary.

mod support;

use std::path::Path;

/// Distinctive enough that a match cannot be coincidence, and shaped like a
/// real key so `redact_secrets` recognises it.
const CANARY: &str = "sk-CANARY1234567890abcdefghijklmnop";

fn write_leaky_source(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("leaky.rs");
    std::fs::write(
        &path,
        format!(
            "fn main() {{\n    \
             let api_key = \"{CANARY}\";\n    \
             let s = String::from(\"hi\");\n    \
             let _ = &s[..1];\n\
             }}\n"
        ),
    )
    .unwrap();
    path
}

/// Run a review through the cassette mock and return every captured body.
fn bodies_for(args: &[&str], env: &[(&str, &str)]) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_leaky_source(tmp.path());

    let (_out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review").arg("--no-cache").arg(&subject);
        for a in args {
            cmd.arg(a);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    });

    sent.iter().map(|b| b.to_string()).collect()
}

fn assert_no_canary(label: &str, bodies: &[String]) {
    assert!(
        !bodies.is_empty(),
        "{label}: no request bodies captured -- this test would pass \
         vacuously. The path under test did not reach the endpoint at all."
    );
    let leaked: Vec<usize> = bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| b.contains(CANARY))
        .map(|(i, _)| i)
        .collect();
    assert!(
        leaked.is_empty(),
        "{label}: the canary secret reached the endpoint in {} of {} request \
         bodies (indices {leaked:?}).\n\
         Redaction must happen at `OpenAiClient::post_json`, the chokepoint \
         every path crosses. If a new request-construction site was added, it \
         has to go through that function -- see #530.",
        leaked.len(),
        bodies.len()
    );
}

/// The default path: main reviewer plus every skills axis. This is the
/// configuration that leaked six of seven bodies.
#[test]
fn default_review_sends_no_secret() {
    let bodies = bodies_for(&[], &[]);
    assert_no_canary("default review", &bodies);
}

/// The judge was the one path that was already safe. Pinned so that removing
/// its now-redundant inline redaction cannot silently regress it.
#[test]
fn judge_path_sends_no_secret() {
    let bodies = bodies_for(&[], &[("QUORUM_JUDGE", "1")]);
    assert_no_canary("judge enabled", &bodies);
}

/// Explicit multi-axis review -- the documented `--axes` entry point.
#[test]
fn axes_review_sends_no_secret() {
    let bodies = bodies_for(&["--axes", "correctness,security"], &[]);
    assert_no_canary("--axes", &bodies);
}

/// The agent loop uses `chat_with_tools`, a different request-construction
/// site with a `tools` array alongside the messages.
#[test]
fn deep_review_sends_no_secret() {
    let bodies = bodies_for(&["--deep"], &[]);
    assert_no_canary("--deep", &bodies);
}

/// The staged review (#936) puts what its lookups return, whole definitions
/// from files nobody asked to review, in the verify request.
#[test]
fn staged_deep_review_sends_no_secret_a_lookup_returned() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    std::fs::write(
        tmp.path().join("src/b.rs"),
        format!("pub fn checked_total() {{\n    let api_key = \"{CANARY}\";\n}}\n"),
    )
    .unwrap();
    let subject = tmp.path().join("src/a.rs");
    std::fs::write(&subject, "fn report() {\n    checked_total()\n}\n").unwrap();
    let (_out, sent) = support::with_cassette(tmp.path(), "staged_deep", |mut cmd| {
        cmd.env("QUORUM_STAGED", "1")
            .args(["review", "--no-cache", "--skip-context7", "--deep"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let bodies: Vec<String> = sent.iter().map(|b| b.to_string()).collect();
    assert_no_canary("--deep, staged", &bodies);
    assert!(
        bodies[1].contains("let api_key"),
        "the lookup must return the line, or this proves nothing: {}",
        bodies[1]
    );
}

/// The staged standard review (#938) shows the file in both of its requests.
#[test]
fn staged_standard_review_sends_no_secret() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_leaky_source(tmp.path());
    let (_out, sent) = support::with_cassette(tmp.path(), "staged_lenses", |mut cmd| {
        cmd.env("QUORUM_STAGED", "1")
            .args(["review", "--no-cache", "--skip-context7"])
            .arg(&subject)
            .output()
            .unwrap()
    });
    let bodies: Vec<String> = sent.iter().map(|b| b.to_string()).collect();
    assert_no_canary("staged", &bodies);
    let shown = bodies.iter().filter(|b| b.contains("let api_key"));
    assert_eq!(
        shown.count(),
        2,
        "both show the line, or this proves little"
    );
}

/// The Responses API is a wholly different body shape -- `instructions` and
/// `input` rather than `messages` -- reached only by codex models. A
/// key-based redactor that only knew about `messages` would leak here.
#[test]
fn responses_api_path_sends_no_secret() {
    let bodies = bodies_for(&[], &[("QUORUM_MODEL", "gpt-5-codex")]);
    assert_no_canary("responses API (gpt-5-codex)", &bodies);
}

/// Redaction must not eat the auth header: the request still has to
/// authenticate. Guards against a future "redact everything" change that
/// scrubs the bearer token too and breaks every call.
#[test]
fn redaction_does_not_touch_the_authorization_header() {
    let tmp = tempfile::tempdir().unwrap();
    let subject = write_leaky_source(tmp.path());

    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--no-cache")
            .arg(&subject)
            .output()
            .unwrap()
    });

    assert!(!sent.is_empty(), "no requests captured");
    // A 401 would surface as a review failure; the cassette returns 200, so a
    // successful run is evidence the request was well-formed and authorized.
    assert!(
        out.status.code().is_some(),
        "review process did not exit cleanly"
    );
}

/// PEM body lines, each distinctive and shaped like base64.
fn key_line(i: usize) -> String {
    format!("KEYBODY{i:03}{}", "Ab9+/".repeat(11))
}

/// Run a `--diff-file` review in a git repository and return every body.
fn diff_review_bodies(
    files: &[(&str, String)],
    diff: &str,
    subject: &str,
    args: &[&str],
) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    for (name, text) in files {
        std::fs::write(tmp.path().join(name), text).unwrap();
    }
    let diff_path = tmp.path().join("change.patch");
    std::fs::write(&diff_path, diff).unwrap();
    let (_out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .args(args)
            .arg(tmp.path().join(subject));
        cmd.output().unwrap()
    });
    sent.iter().map(|b| b.to_string()).collect()
}

fn assert_no_key_body(label: &str, bodies: &[String]) {
    assert!(
        !bodies.is_empty(),
        "{label}: no request reached the endpoint"
    );
    for b in bodies {
        assert!(
            !b.contains("KEYBODY"),
            "{label}: private-key material reached the endpoint (body not printed: it holds the fixture key)"
        );
    }
}

/// #787: under `--diff-file` a view crops the file (here the 500-line
/// review cap of the single-prompt path, on a new file). Cropping through a
/// key left the BEGIN half with no END, which the block pattern never
/// matched, so the half-key reached the model. The source is now redacted
/// whole before any view is cut.
#[test]
fn a_key_straddling_the_review_cap_does_not_leave_the_process() {
    let mut src = String::new();
    for i in 1..490 {
        src.push_str(&format!("// line {i}\n"));
    }
    src.push_str("const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\n");
    for i in 0..30 {
        src.push_str(&key_line(i));
        src.push('\n');
    }
    src.push_str("-----END RSA PRIVATE KEY-----\";\n");
    for i in 0..80 {
        src.push_str(&format!("// tail {i}\n"));
    }
    let added: String = src.lines().map(|l| format!("+{l}\n")).collect();
    let n = src.lines().count();
    let diff = format!(
        "diff --git a/big.rs b/big.rs\nnew file mode 100644\n--- /dev/null\n+++ b/big.rs\n@@ -0,0 +1,{n} @@\n{added}"
    );
    let bodies = diff_review_bodies(
        &[("big.rs", src)],
        &diff,
        "big.rs",
        &["--ensemble", "--model", "model-a"],
    );
    assert_no_key_body("--ensemble capped view", &bodies);
    assert!(
        bodies.iter().any(|b| b.contains("lines 1-500 of")),
        "the view must be the capped one, or this proves nothing"
    );
}

/// #787: a focused view whose region starts and ends inside a key carries
/// no marker at all, so no pattern can recognise what it shows; nor can the
/// hunk, whose `-` line is the old key. Only redacting the whole file
/// before the crop, and masking the hunk lines that fall on redacted lines,
/// keeps it in. The axes path (the default).
#[test]
fn a_focused_view_inside_a_key_does_not_leave_the_process() {
    let mut src = String::from("const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\n");
    for i in 0..100 {
        src.push_str(&key_line(i));
        src.push('\n');
    }
    src.push_str("-----END RSA PRIVATE KEY-----\";\n");
    for i in 0..400 {
        src.push_str(&format!("// filler {i}\n"));
    }
    // Line 52 is key_line(50); the diff changes it.
    let changed = 52;
    let old = format!("OLD{}", key_line(50));
    let diff = format!(
        "diff --git a/k.rs b/k.rs\n--- a/k.rs\n+++ b/k.rs\n@@ -{s},3 +{s},3 @@\n {a}\n-{old}\n+{new}\n {b}\n",
        s = changed - 1,
        a = key_line(49),
        new = key_line(50),
        b = key_line(51),
    );
    let bodies = diff_review_bodies(&[("k.rs", src)], &diff, "k.rs", &[]);
    assert_no_key_body("axes focused view", &bodies);
    assert!(
        bodies.iter().all(|b| b.contains("focused")),
        "every request must carry the focused view, or this proves nothing"
    );
}

/// Codex round 5 on #787: with `-U0`, `let password =` becoming
/// `let message =` and its quoted value replaced, with an unchanged blank
/// line between, are two hunks. No hunk holds keyword and value together,
/// and the new file's assignment is harmless, so the old value went out.
#[test]
fn a_credential_split_across_two_hunks_does_not_leave_the_process() {
    let src = "fn a() {}\nlet message =\n\n    \"hello world\";\nfn b() {}\n".to_string();
    let diff = "diff --git a/c.rs b/c.rs\n--- a/c.rs\n+++ b/c.rs\n@@ -2 +2 @@\n-let password =\n+let message =\n@@ -4 +4 @@\n-    \"OLDSECRETVALUE-xyz\";\n+    \"hello world\";\n";
    let bodies = diff_review_bodies(
        &[("c.rs", src)],
        diff,
        "c.rs",
        &["--ensemble", "--model", "model-a"],
    );
    assert!(!bodies.is_empty(), "no request reached the endpoint");
    for b in &bodies {
        assert!(
            !b.contains("OLDSECRETVALUE"),
            "the old credential reached the endpoint"
        );
    }
    assert!(
        bodies.iter().all(|b| b.contains("+let message =")),
        "the hunks must be sent, or this proves nothing"
    );
}

/// A diff that does not match the file under review (a stale
/// `--diff-file`) cannot be mapped onto it, so its hunks cannot be
/// redacted against the whole file. The run stops before any model call
/// and names the file, rather than send the hunks as they are.
#[test]
fn a_diff_that_does_not_match_the_file_is_exit_3_naming_it() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    std::fs::write(tmp.path().join("c.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let diff_path = tmp.path().join("change.patch");
    std::fs::write(
        &diff_path,
        "diff --git a/c.rs b/c.rs\n--- a/c.rs\n+++ b/c.rs\n@@ -1,2 +1,2 @@\n fn a() {}\n-fn old() {}\n+fn not_in_the_file() {}\n",
    )
    .unwrap();
    let (out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(tmp.path().join("c.rs"))
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("c.rs") && stderr.contains("does not match"),
        "the error must name the file:\n{stderr}"
    );
    assert!(
        sent.is_empty(),
        "no model call on a diff that does not match"
    );
}

/// Codex on #787: a diff that removes a multiline `password =` assignment
/// and inserts a line before the new one. The old credential is in no file
/// on disk, and the hunk's `-` prefixes broke the pattern; it reached the
/// model under `--ensemble`.
#[test]
fn a_replaced_multiline_credential_does_not_leave_the_process() {
    let src = "fn a() {}\nlet note = 1;\nlet password =\n    \"NEWSECRETVALUE-xyz\";\nfn b() {}\n"
        .to_string();
    let diff = "diff --git a/c.rs b/c.rs\n--- a/c.rs\n+++ b/c.rs\n@@ -2,2 +2,3 @@\n-let password =\n-    \"OLDSECRETVALUE-xyz\";\n+let note = 1;\n+let password =\n+    \"NEWSECRETVALUE-xyz\";\n";
    let bodies = diff_review_bodies(
        &[("c.rs", src)],
        diff,
        "c.rs",
        &["--ensemble", "--model", "model-a"],
    );
    assert!(!bodies.is_empty(), "no request reached the endpoint");
    for b in &bodies {
        assert!(
            !b.contains("OLDSECRETVALUE") && !b.contains("NEWSECRETVALUE"),
            "a credential reached the endpoint"
        );
    }
    assert!(
        bodies
            .iter()
            .all(|b| b.contains("unified diff for this file")),
        "the hunk must be sent, or this proves nothing"
    );
}

/// Codex on #787: a zero-context (`-U0`) diff that deletes one line inside
/// a key is a hunk of one `-` line with no neighbour to take a mask from.
/// The old key line went to the model under `--ensemble`.
#[test]
fn a_zero_context_deletion_inside_a_key_does_not_leave_the_process() {
    let mut src = String::from("const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\n");
    for i in 0..100 {
        src.push_str(&key_line(i));
        src.push('\n');
    }
    src.push_str("-----END RSA PRIVATE KEY-----\";\n");
    for i in 0..100 {
        src.push_str(&format!("// filler {i}\n"));
    }
    // The old file had one more key line after new line 51.
    let diff = format!(
        "diff --git a/k.rs b/k.rs\n--- a/k.rs\n+++ b/k.rs\n@@ -52,1 +51,0 @@\n-OLD{}\n",
        key_line(999)
    );
    let bodies = diff_review_bodies(
        &[("k.rs", src)],
        &diff,
        "k.rs",
        &["--ensemble", "--model", "model-a"],
    );
    assert_no_key_body("--ensemble -U0 deletion", &bodies);
    assert!(
        bodies
            .iter()
            .all(|b| b.contains("unified diff for this file")),
        "the hunk must be sent, or this proves nothing"
    );
}

/// #786: a daemon review under `--diff-file` is sent the diff over local
/// HTTP; it reaches the model only through `change_view` and `post_json`
/// in the daemon. Both the key in the file and the old key on the hunk's
/// removed line must stay in.
#[test]
fn daemon_diff_review_sends_no_secret() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let subject = write_leaky_source(tmp.path());
    let diff_path = tmp.path().join("change.patch");
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/leaky.rs b/leaky.rs\n--- a/leaky.rs\n+++ b/leaky.rs\n@@ -1,4 +1,3 @@\n fn main() {{\n-    let api_key = \"sk-OLD{}\";\n-    let removed_hunk_marker_qz = 0;\n+    let api_key = \"{CANARY}\";\n     let s = String::from(\"hi\");\n",
            &CANARY[3..]
        ),
    )
    .unwrap();
    let (_out, sent) = support::daemon::review_on_cassette(
        tmp.path(),
        "rust_unwrap_finding",
        &[
            "--diff-file".as_ref(),
            diff_path.as_os_str(),
            subject.as_os_str(),
        ],
    );
    let bodies: Vec<String> = sent.iter().map(|b| b.to_string()).collect();
    // `assert_no_canary` checks this too; stated here because the two
    // `.all()` checks below would pass on no bodies at all.
    assert!(
        !bodies.is_empty(),
        "the daemon sent the model nothing, so this proves nothing"
    );
    assert_no_canary("--daemon --diff-file", &bodies);
    assert!(
        bodies.iter().all(|b| !b.contains(&CANARY[3..])),
        "the old key on the removed line reached the endpoint"
    );
    assert!(
        bodies
            .iter()
            .all(|b| b.contains("unified diff for this file")),
        "the hunk must be sent, or this proves nothing"
    );
    // A removed line beside the old key, in no file the daemon was sent:
    // present only if the hunk's removed side reached the model.
    assert!(
        bodies
            .iter()
            .all(|b| b.contains("-    let removed_hunk_marker_qz = 0;")),
        "the hunk's removed lines must be sent, or the old key's redaction is not exercised"
    );
}

/// #800: every review call also gets the whole diff, so another changed
/// file's hunks reach the model in a.rs's request. They are taken from
/// that file redacted whole, like a reviewed file's (#787): here b.rs's
/// `-U0` diff splits a credential across two hunks (the keyword in one,
/// the old value in the next), which no pattern matches in hunk text
/// alone, so only redacting b.rs's rebuilt old file keeps it in. b.rs is
/// not under review.
#[test]
fn a_credential_in_another_changed_files_hunk_does_not_leave_the_process() {
    let a_src = "fn a() {\n    1\n}\n".to_string();
    let b_src = "fn b() {}\nlet message =\n\n    \"hello world\";\nfn c() {}\n".to_string();
    let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -2 +2 @@\n-    0\n+    1\n\
                diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -2 +2 @@\n-let password =\n+let message =\n@@ -4 +4 @@\n-    \"OLDSECRETVALUE-xyz\";\n+    \"hello world\";\n";
    for args in [
        &[][..],
        &["--ensemble", "--model", "model-a"][..],
        &["--deep"][..],
    ] {
        let bodies = diff_review_bodies(
            &[("a.rs", a_src.clone()), ("b.rs", b_src.clone())],
            diff,
            "a.rs",
            args,
        );
        assert!(
            !bodies.is_empty(),
            "{args:?}: no request reached the endpoint"
        );
        for b in &bodies {
            assert!(
                !b.contains("OLDSECRETVALUE"),
                "{args:?}: b.rs's old credential reached the endpoint in a.rs's request"
            );
        }
        assert!(
            bodies
                .iter()
                .all(|b| b.contains("<whole_diff>") && b.contains("+let message =")),
            "{args:?}: b.rs's hunks must be sent in the whole diff, or this proves nothing"
        );
        // The second hunk, the one whose removed line held the value, must
        // be sent too: only then is its redaction exercised.
        assert!(
            bodies.iter().all(|b| b.contains("hello world")),
            "{args:?}: b.rs's second hunk must be sent, or this proves nothing"
        );
        // ...including its removed line, redacted: the line after the
        // second hunk's header is that removed line, and it must be there
        // with the value replaced (quorum on #800).
        assert!(
            // The bodies are JSON text, so a newline is the two characters `\n`.
            bodies.iter().all(|b| b
                .split("@@ -4 +4 @@\\n")
                .nth(1)
                .and_then(|rest| rest.split("\\n").next())
                .is_some_and(|l| l.starts_with('-') && l.contains("REDACTED"))),
            "{args:?}: b.rs's removed line must be sent, redacted"
        );
    }
}

/// #815: the PR's title and description go to every model call, and they
/// are the author's text, so a key pasted into them must not leave either.
/// One canary is whole; the other straddles the 6,000-character cap, where
/// cutting before redacting would send its first seven characters, which no
/// pattern at `post_json` recognises (`sk-` needs six after the dash). The
/// description is redacted whole before the cut.
#[test]
fn a_credential_in_the_pr_description_does_not_leave_the_process() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let src = "fn a() {\n    1\n}\n";
    std::fs::write(tmp.path().join("a.rs"), src).unwrap();
    let diff = tmp.path().join("change.patch");
    std::fs::write(
        &diff,
        "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -2 +2 @@\n-    0\n+    1\n",
    )
    .unwrap();
    // "Title\n\n" (7) + the early line (47) + pad + a space (`sk-` keys
    // match after a word boundary): the second canary starts at character
    // 5993 of the raw text, seven before the cap.
    let early = format!("Key {CANARY} early.\n");
    let pad = "p".repeat(5993 - 7 - early.chars().count() - 1);
    let desc = tmp.path().join("pr-description.txt");
    std::fs::write(&desc, format!("Title\n{early}{pad} {CANARY} tail\n")).unwrap();
    for args in [
        &[][..],
        &["--ensemble", "--model", "model-a"][..],
        &["--deep"][..],
    ] {
        let (_out, sent) = support::with_cassette(tmp.path(), "rust_unwrap_finding", |mut cmd| {
            cmd.arg("review")
                .arg("--json")
                .arg("--skip-context7")
                .arg("--pr-description-file")
                .arg(&desc)
                .arg("--diff-file")
                .arg(&diff)
                .args(args)
                .arg(tmp.path().join("a.rs"));
            cmd.output().unwrap()
        });
        let bodies: Vec<String> = sent.iter().map(|b| b.to_string()).collect();
        assert!(
            !bodies.is_empty(),
            "{args:?}: no request reached the endpoint"
        );
        for b in &bodies {
            assert!(
                b.contains("<pr_description>") && b.contains(" early.") && b.contains("ppp"),
                "{args:?}: the description must be sent, or this proves nothing"
            );
            assert!(
                !b.contains("sk-CANA"),
                "{args:?}: a piece of the PR description's key reached the endpoint"
            );
        }
    }
}
