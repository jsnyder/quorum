//! With `--diff-file`, the axes receive a focused view of each file (the
//! enclosing function of every changed range, numbered absolutely, plus the
//! file's hunks) instead of the whole file. Pinned at the wire: the request
//! body the binary sends must carry the changed function and the hunks, and
//! must not carry an untouched function far from the change. Without a
//! diff, the whole file still goes.

mod support;

use std::path::Path;

/// A changed function at the top and an untouched one ~150 lines below,
/// with filler between so the focused view is well under the whole-file
/// fallback fraction.
fn subject() -> String {
    let mut s =
        String::from("fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n\n");
    for i in 0..40 {
        s.push_str(&format!("fn filler_{i}() -> u32 {{\n    {i}\n}}\n\n"));
    }
    s.push_str("fn far_away_untouched() -> &'static str {\n    \"SENTINEL_FAR_AWAY_BODY\"\n}\n");
    s
}

fn write_fixture(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let subject_path = dir.join("src").join("subject.rs");
    std::fs::write(&subject_path, subject()).unwrap();
    let diff_path = dir.join("change.patch");
    std::fs::write(
        &diff_path,
        "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -1,3 +1,3 @@\n fn changed(text: &str) -> i32 {\n-    text.parse::<i32>().unwrap_or(0)\n+    text.parse::<i32>().unwrap()\n }\n",
    )
    .unwrap();
    (subject_path, diff_path)
}

/// The user message of each request the binary sent, one string per request.
/// The whole prompt per request, system then user: the file-stable part
/// (context, code) is the system message and the axis is the user message.
/// Fails when no request was sent or one carried no prompt text, so a
/// caller's `for body in ...` loop cannot pass by running zero times or
/// over an empty body.
fn user_message_per_request(sent: &[serde_json::Value]) -> Vec<String> {
    let bodies: Vec<String> = sent
        .iter()
        .map(|req| {
            req["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["role"] == "system" || m["role"] == "user")
                .map(|m| m["content"].as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    assert!(!bodies.is_empty(), "the binary sent no LLM request");
    assert!(
        bodies.iter().all(|b| !b.trim().is_empty()),
        "a request carried no system or user text: {sent:?}"
    );
    bodies
}

/// The `<code_to_review>` metadata line, parsed; `Null` when absent.
fn metadata_of(body: &str) -> serde_json::Value {
    let start = body
        .find("<code_to_review>\n")
        .map(|i| i + "<code_to_review>\n".len());
    let line = start.and_then(|i| body[i..].lines().next()).unwrap_or("");
    serde_json::from_str(line).unwrap_or(serde_json::Value::Null)
}

/// The `filename` the `<code_to_review>` metadata line names, per request.
fn filename_of(body: &str) -> String {
    metadata_of(body)["filename"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The metadata's `view` as (`kind`, `diff_follows`, `new_file`), read from
/// the parsed JSON so the assertion does not depend on key order.
/// `None` when the metadata has no `view`; a `view` missing a field, or
/// holding one of the wrong type, fails the test rather than reading as
/// `false`.
fn view_of(body: &str) -> Option<(String, bool, bool)> {
    let meta = metadata_of(body);
    let v = meta.get("view")?;
    let field = |k: &str| {
        v.get(k)
            .unwrap_or_else(|| panic!("view metadata lacks {k:?}: {v}"))
    };
    let flag = |k: &str| {
        field(k)
            .as_bool()
            .unwrap_or_else(|| panic!("view {k:?} is not a bool: {v}"))
    };
    let kind = field("kind")
        .as_str()
        .unwrap_or_else(|| panic!("view \"kind\" is not a string: {v}"))
        .to_string();
    Some((kind, flag("diff_follows"), flag("new_file")))
}

/// What `view_of` returns for a view of `kind` with these flags.
fn view(kind: &str, diff_follows: bool, new_file: bool) -> Option<(String, bool, bool)> {
    Some((kind.to_string(), diff_follows, new_file))
}

#[test]
fn diff_file_sends_the_focused_view_not_the_whole_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (subject_path, diff_path) = write_fixture(tmp.path());
    let home = tempfile::tempdir().unwrap();

    let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&subject_path)
            .output()
            .unwrap()
    });
    assert!(!sent.is_empty(), "the binary must have called the LLM");
    // Every axis is a separate request; each one must carry the complete
    // focused payload, not just the union of them.
    for body in user_message_per_request(&sent) {
        assert_eq!(
            view_of(&body),
            view("focused", true, false),
            "the metadata must state the focused view:\n{body}"
        );
        assert!(
            body.contains("2|     text.parse::<i32>().unwrap()"),
            "the changed function must be present with its absolute line number:\n{body}"
        );
        assert!(
            body.contains("===== unified diff for this file")
                && body.contains("-    text.parse::<i32>().unwrap_or(0)"),
            "the hunks, deleted line included, must follow the code:\n{body}"
        );
        assert!(
            !body.contains("SENTINEL_FAR_AWAY_BODY"),
            "an untouched function far from the change must be omitted:\n{body}"
        );
    }
}

#[test]
fn without_a_diff_the_whole_file_still_goes() {
    let tmp = tempfile::tempdir().unwrap();
    let (subject_path, _diff_path) = write_fixture(tmp.path());
    let home = tempfile::tempdir().unwrap();

    let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg(&subject_path)
            .output()
            .unwrap()
    });
    // Per request: every axis must get the whole file, not just one of them.
    for body in user_message_per_request(&sent) {
        assert!(
            body.contains("SENTINEL_FAR_AWAY_BODY"),
            "whole file expected:\n{body}"
        );
        assert_eq!(view_of(&body), None, "no view without a diff:\n{body}");
    }
}

/// A deletion-only hunk (`+N,0`) leaves no new-side lines to focus on; the
/// whole file goes, as it does when the diff names some other file entirely.
#[test]
fn deletion_only_and_unmentioned_files_fall_back_to_the_whole_file() {
    for (name, diff) in [
        (
            "deletion-only",
            "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -10,3 +9,0 @@\n-gone\n-gone\n-gone\n",
        ),
        (
            "unmentioned",
            "diff --git a/src/other.rs b/src/other.rs\n--- a/src/other.rs\n+++ b/src/other.rs\n@@ -1,1 +1,2 @@\n fn x() {}\n+fn y() {}\n",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (subject_path, diff_path) = write_fixture(tmp.path());
        std::fs::write(&diff_path, diff).unwrap();
        let home = tempfile::tempdir().unwrap();
        let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
            cmd.arg("review")
                .arg("--json")
                .arg("--skip-context7")
                .arg("--diff-file")
                .arg(&diff_path)
                .arg(&subject_path)
                .output()
                .unwrap()
        });
        let expected = if name == "deletion-only" {
            view("whole", true, false)
        } else {
            None
        };
        // Per request, so one axis carrying the hunk cannot stand in for
        // the others (quorum review of #773).
        for body in user_message_per_request(&sent) {
            assert!(
                body.contains("SENTINEL_FAR_AWAY_BODY"),
                "{name}: whole file expected:\n{body}"
            );
            // The deletion is the change, so its hunk goes with the file
            // (#762); a file the diff never names has nothing to show.
            let shows_diff = body.contains("===== unified diff for this file")
                && body.contains("\n-gone\n-gone\n-gone\n");
            assert_eq!(
                shows_diff,
                name == "deletion-only",
                "{name}: diff section presence:\n{body}"
            );
            assert_eq!(
                view_of(&body),
                expected,
                "{name}: a deletion-only change is a whole view under the diff; an unmentioned file is plain:\n{body}"
            );
        }
    }
}

/// Run a `--diff-file` review of `file` and return each request's prompt.
fn review_with_diff(file: &Path, diff: &Path) -> Vec<String> {
    let home = tempfile::tempdir().unwrap();
    let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(diff)
            .arg(file)
            .output()
            .unwrap()
    });
    assert!(!sent.is_empty(), "the binary must have called the LLM");
    user_message_per_request(&sent)
}

/// #631's `test_files_only` gate on the diff path. `--diff-file` builds the
/// file with `ReviewFile::focused`, which the wire test in `tests/cli.rs`
/// (whole files only) never reached: a plain file gets the two default axes,
/// and the same file with a test module outside the focused view gets
/// `testing-antipatterns` as well, since `is_test` is decided from the whole
/// source, not the view.
#[test]
fn diff_review_gates_the_test_only_axis_on_the_whole_source() {
    for (tests_module, calls) in [(false, 2), (true, 3)] {
        let tmp = tempfile::tempdir().unwrap();
        let (subject_path, diff_path) = write_fixture(tmp.path());
        if tests_module {
            let mut src = subject();
            src.push_str("\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n");
            std::fs::write(&subject_path, src).unwrap();
        }
        let bodies = review_with_diff(&subject_path, &diff_path);
        assert_eq!(
            bodies.len(),
            calls,
            "test module present: {tests_module}; one call per applicable axis"
        );
        for body in &bodies {
            assert_eq!(view_of(body), view("focused", true, false), "{body}");
            assert!(
                !body.contains("mod tests"),
                "the test module is outside the view"
            );
        }
    }
}

/// #762: a small file whose change keeps most of it takes the whole-file
/// fallback. The model must still be told what changed: the whole file,
/// numbered, then the same diff section the focused view carries.
#[test]
fn whole_file_fallback_still_sends_the_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let (_subject, diff_path) = write_fixture(tmp.path());
    let small = tmp.path().join("src").join("small.rs");
    std::fs::write(
        &small,
        "fn small(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    std::fs::write(
        &diff_path,
        "diff --git a/src/small.rs b/src/small.rs\n--- a/src/small.rs\n+++ b/src/small.rs\n@@ -1,3 +1,3 @@\n fn small(text: &str) -> i32 {\n-    text.parse::<i32>().unwrap_or(0)\n+    text.parse::<i32>().unwrap()\n }\n",
    )
    .unwrap();
    for body in review_with_diff(&small, &diff_path) {
        assert_eq!(
            view_of(&body),
            view("whole", true, false),
            "the metadata must state a whole view with a diff:\n{body}"
        );
        let code = body
            .find("2|     text.parse::<i32>().unwrap()")
            .unwrap_or_else(|| panic!("the whole file, numbered:\n{body}"));
        let diff = body
            .find("===== unified diff for this file (- removed, + added) =====")
            .unwrap_or_else(|| panic!("the diff section must be sent:\n{body}"));
        assert!(diff > code, "the diff follows the code:\n{body}");
        assert!(
            body[diff..].contains("-    text.parse::<i32>().unwrap_or(0)"),
            "the removed line must reach the model:\n{body}"
        );
    }
}

/// A new file is all `+` lines: the request says the file is new instead of
/// sending every line twice.
#[test]
fn new_file_is_announced_not_repeated_as_a_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let (_subject, diff_path) = write_fixture(tmp.path());
    let fresh = tmp.path().join("src").join("fresh.rs");
    std::fs::write(
        &fresh,
        "fn fresh(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    std::fs::write(
        &diff_path,
        "diff --git a/src/fresh.rs b/src/fresh.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/fresh.rs\n@@ -0,0 +1,3 @@\n+fn fresh(text: &str) -> i32 {\n+    text.parse::<i32>().unwrap()\n+}\n",
    )
    .unwrap();
    for body in review_with_diff(&fresh, &diff_path) {
        assert_eq!(
            view_of(&body),
            view("whole", false, true),
            "the metadata must state a new file:\n{body}"
        );
        assert!(
            body.contains("2|     text.parse::<i32>().unwrap()"),
            "{body}"
        );
        assert!(
            body.contains("===== new file: every line above is added ====="),
            "the new-file note must be sent:\n{body}"
        );
        assert!(
            !body.contains("+    text.parse::<i32>().unwrap()"),
            "the file must not be repeated as a diff:\n{body}"
        );
    }
}

/// #769: an added line whose content is `++ b/src/other.rs` renders as
/// `+++ b/src/other.rs`. The range parser used to take it for a file header
/// and the hunk reader (which counts hunk lengths) did not, so subject.rs's
/// second hunk became other.rs's changed lines: other.rs was announced as
/// having changed lines, and subject.rs's focused view
/// left out the function its own diff changed. One parser now feeds both.
#[test]
fn a_body_line_that_looks_like_a_header_is_not_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (subject_path, diff_path) = write_fixture(tmp.path());
    // subject() with a raw string whose second line is `++ b/src/other.rs`,
    // so the source matches the diff's post-image.
    let source = subject().replacen(
        "fn changed(text: &str) -> i32 {\n",
        "fn changed(text: &str) -> i32 {\n    let _doc = r\"\n++ b/src/other.rs\n\";\n",
        1,
    );
    std::fs::write(&subject_path, &source).unwrap();
    let other = tmp.path().join("src").join("other.rs");
    std::fs::write(&other, "fn other() -> u8 {\n    1\n}\n").unwrap();
    let far = source
        .lines()
        .position(|l| l.starts_with("fn far_away_untouched"))
        .unwrap()
        + 1;
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n\
             @@ -1,5 +1,6 @@\n fn changed(text: &str) -> i32 {{\n     let _doc = r\"\n+++ b/src/other.rs\n \";\n\
             -    text.parse::<i32>().unwrap_or(0)\n+    text.parse::<i32>().unwrap()\n }}\n\
             @@ -{far},3 +{far},3 @@\n fn far_away_untouched() -> &'static str {{\n\
             -    \"OLD_BODY\"\n+    \"SENTINEL_FAR_AWAY_BODY\"\n }}\n"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&subject_path)
            .arg(&other)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    let bodies = user_message_per_request(&sent);
    // other.rs is not in the diff: it must go plain, with no view claiming
    // changed lines (it used to be handed subject.rs's second hunk).
    let other_bodies: Vec<&String> = bodies
        .iter()
        .filter(|b| filename_of(b).ends_with("other.rs"))
        .collect();
    assert!(
        !other_bodies.is_empty(),
        "other.rs was never sent:\n{stderr}"
    );
    for body in other_bodies {
        assert_eq!(
            view_of(body),
            None,
            "other.rs is not part of the change:\n{body}"
        );
    }
    let subject_bodies: Vec<&String> = bodies
        .iter()
        .filter(|b| filename_of(b).ends_with("subject.rs"))
        .collect();
    assert!(!subject_bodies.is_empty(), "subject.rs was never sent");
    for body in subject_bodies {
        assert_eq!(view_of(body), view("focused", true, false), "{body}");
        assert!(
            body.contains("===== unified diff for this file"),
            "the diff section must be present:\n{body}"
        );
        assert!(
            body.contains("\n+++ b/src/other.rs\n"),
            "the added line stays in the hunk:\n{body}"
        );
        assert!(
            body.contains(&format!("{}|     \"SENTINEL_FAR_AWAY_BODY\"", far + 1)),
            "the second hunk's function is in the view:\n{body}"
        );
    }
}

/// #769: a hunk that ends before its header's counts are used up puts the
/// next file's headers inside it. Reading on would attribute that file's
/// hunks to this one, so the run stops (exit 3) and says where, before any
/// file is reviewed or any model is called.
#[test]
fn a_malformed_diff_file_is_exit_3_naming_the_line_and_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (subject_path, diff_path) = write_fixture(tmp.path());
    std::fs::write(
        &diff_path,
        "--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -1,3 +1,4 @@\n+x\n--- a/src/db.rs\n+++ b/src/db.rs\n@@ -1 +1 @@\n-a\n+b\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&subject_path)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("malformed diff at line 5 of src/subject.rs:"),
        "the error must name the line and the file:\n{stderr}"
    );
    assert!(sent.is_empty(), "no model call on a malformed diff");
}

/// The user asked for a diff-scoped review; a diff file that cannot be read
/// used to print a warning and review every file whole, as if no diff had
/// been given. It is exit 3 naming the file, before any model call.
#[test]
fn an_unreadable_diff_file_is_exit_3_naming_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (subject_path, _diff_path) = write_fixture(tmp.path());
    let missing = tmp.path().join("no-such.patch");
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&missing)
            .arg(&subject_path)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("Error: cannot read diff file") && stderr.contains("no-such.patch"),
        "the error must name the file:\n{stderr}"
    );
    assert!(sent.is_empty(), "no model call without the diff");
}

/// A changed line longer than the hunk byte cap: the hunk is cut, and the
/// model is told so by the truncation marker, never handed a diff section
/// that silently stops. (#787 dropped git's `@@` heading, the one part of a
/// hunk that could outgrow the cap on its own, so a diff with changed lines
/// always yields some hunk text: the "changed lines, no hunk text" fallback
/// this test used to pin had no remaining way to happen and was deleted.)
#[test]
fn an_oversized_changed_line_is_cut_with_a_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let (_subject, diff_path) = write_fixture(tmp.path());
    let oversized = "x".repeat(70 * 1024);
    let small = tmp.path().join("src").join("small.rs");
    std::fs::write(
        &small,
        format!(
            "fn small(text: &str) -> i32 {{\n    text.parse::<i32>().unwrap() // {oversized}\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        &diff_path,
        format!(
            "diff --git a/src/small.rs b/src/small.rs\n--- a/src/small.rs\n+++ b/src/small.rs\n@@ -2,1 +2,1 @@\n-a\n+    text.parse::<i32>().unwrap() // {oversized}\n"
        ),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&small)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code().map(|c| c < 3), Some(true), "{stderr}");
    let bodies = user_message_per_request(&sent);
    assert!(!bodies.is_empty(), "the binary must have called the LLM");
    for body in bodies {
        assert_eq!(
            view_of(&body),
            view("whole", true, false),
            "the view must state the diff"
        );
        let diff = body
            .find("===== unified diff for this file")
            .expect("the diff section must be sent");
        let tail = &body[diff..];
        assert!(
            tail.contains("@@ -2,1 +2,1 @@\n-a\n"),
            "the hunk's start must be sent"
        );
        assert!(
            tail.contains("... diff truncated after 2 lines: 1 more lines in 1 hunk not shown"),
            "the cut must be stated, not silent"
        );
    }
}

/// Two files with `--parallel 2` take the parallel path, which assembles the
/// axis input separately from the sequential loop. Each request is
/// attributed by the filename in its metadata and must carry its own file's
/// focused view.
#[test]
fn parallel_path_sends_a_focused_view_per_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (subject_path, diff_path) = write_fixture(tmp.path());
    let second_path = tmp.path().join("src").join("second.rs");
    let mut second = String::from("fn other_changed(v: Option<u8>) -> u8 {\n    v.unwrap()\n}\n\n");
    for i in 0..40 {
        second.push_str(&format!("fn pad_{i}() -> u32 {{\n    {i}\n}}\n\n"));
    }
    second.push_str("fn second_far_away() -> &'static str {\n    \"SENTINEL_SECOND_FAR\"\n}\n");
    std::fs::write(&second_path, second).unwrap();
    let mut diff = std::fs::read_to_string(&diff_path).unwrap();
    diff.push_str("diff --git a/src/second.rs b/src/second.rs\n--- a/src/second.rs\n+++ b/src/second.rs\n@@ -1,3 +1,3 @@\n fn other_changed(v: Option<u8>) -> u8 {\n-    v.unwrap_or(0)\n+    v.unwrap()\n }\n");
    std::fs::write(&diff_path, &diff).unwrap();
    let home = tempfile::tempdir().unwrap();

    let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--parallel")
            .arg("2")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&subject_path)
            .arg(&second_path)
            .output()
            .unwrap()
    });
    let bodies = user_message_per_request(&sent);
    let mut seen_subject = 0;
    let mut seen_second = 0;
    for body in &bodies {
        // #800: every request also carries the whole diff, both files'
        // hunks; the view asked about here is the per-file part.
        let (start, end) = (
            body.find("<whole_diff>")
                .expect("a two-file diff is sent whole"),
            body.find("</whole_diff>").unwrap() + "</whole_diff>".len(),
        );
        let body = &format!("{}{}", &body[..start], &body[end..]);
        let name = filename_of(body);
        assert!(
            body.contains("\"kind\":\"focused\""),
            "{name}: every request must carry a focused view:\n{body}"
        );
        if name.ends_with("subject.rs") {
            seen_subject += 1;
            assert!(
                body.contains("2|     text.parse::<i32>().unwrap()"),
                "{body}"
            );
            assert!(!body.contains("SENTINEL_FAR_AWAY_BODY"), "{body}");
            assert!(
                !body.contains("other_changed"),
                "{name} must not carry the other file:\n{body}"
            );
        } else if name.ends_with("second.rs") {
            seen_second += 1;
            assert!(body.contains("2|     v.unwrap()"), "{body}");
            assert!(!body.contains("SENTINEL_SECOND_FAR"), "{body}");
            assert!(
                !body.contains("text.parse"),
                "{name} must not carry the other file:\n{body}"
            );
        } else {
            panic!("request for an unexpected file {name:?}");
        }
    }
    assert!(
        seen_subject >= 1 && seen_second >= 1,
        "both files must be reviewed: {bodies:?}"
    );
}

/// The axes receive what the pipeline knows about the file: here the
/// changed function calls a helper defined further down, and its signature
/// must reach every axis inside `<review_context>`, ahead of the code.
#[test]
fn axes_receive_the_file_context_before_the_code() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    let mut src =
        String::from("fn changed(text: &str) -> i32 {\n    helper_target(text).unwrap()\n}\n\n");
    for i in 0..40 {
        src.push_str(&format!("fn filler_{i}() -> u32 {{\n    {i}\n}}\n\n"));
    }
    src.push_str("fn helper_target(s: &str) -> Option<i32> {\n    s.parse().ok()\n}\n");
    let subject_path = tmp.path().join("src").join("subject.rs");
    std::fs::write(&subject_path, src).unwrap();
    let diff_path = tmp.path().join("change.patch");
    std::fs::write(
        &diff_path,
        "diff --git a/src/subject.rs b/src/subject.rs\n--- a/src/subject.rs\n+++ b/src/subject.rs\n@@ -1,3 +1,3 @@\n fn changed(text: &str) -> i32 {\n-    helper_target(text).unwrap_or(0)\n+    helper_target(text).unwrap()\n }\n",
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();

    let (_out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.arg("review")
            .arg("--json")
            .arg("--skip-context7")
            .arg("--diff-file")
            .arg(&diff_path)
            .arg(&subject_path)
            .output()
            .unwrap()
    });
    let bodies = user_message_per_request(&sent);
    assert!(
        !bodies.is_empty(),
        "the binary must have called the LLM with a user message"
    );
    for body in bodies {
        let ctx = body
            .rfind("<review_context>\n")
            .unwrap_or_else(|| panic!("no review_context:\n{body}"));
        let code = body.rfind("<code_to_review>\n").expect("no code block");
        assert!(ctx < code, "context must precede the code:\n{body}");
        assert!(
            body.contains("fn helper_target(s: &str) -> Option<i32>"),
            "the callee signature must reach the axis:\n{body}"
        );
        assert!(
            !body[ctx..code].contains("s.parse().ok()"),
            "the context carries signatures, not the helper's body:\n{body}"
        );
        assert!(
            body[ctx..code].contains("</hydration_context>"),
            "the inner sandbox closers must survive intact:\n{body}"
        );
    }
}
