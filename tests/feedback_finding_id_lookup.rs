//! #758: a failed finding-id lookup must fail `quorum feedback`, not record
//! the verdict unlinked. `resolve_finding_id` turned `prepare`, `query_map`
//! and row decode errors into `None` ("no match"), and the caller turned a
//! review log it could not open into the same `None`.

mod support;

use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;

fn feedback(home: &Path, finding: &str) -> std::process::Output {
    support::quorum_with_quorum_home(home)
        .args([
            "feedback",
            "--file",
            "src/auth.rs",
            "--finding",
            finding,
            "--verdict",
            "tp",
            "--reason",
            "fixed",
            "--category",
            "security",
        ])
        .output()
        .unwrap()
}

/// A review log holding one real review run, so a candidate row can join it.
fn seeded_home() -> (TempDir, String) {
    let home = TempDir::new().unwrap();
    support::quorum_with_quorum_home(home.path())
        .args(["review", "tests/fixtures/rust/clean.rs"])
        .assert()
        .code(0);
    let conn = Connection::open(home.path().join("quorum.db")).unwrap();
    let run_id: String = conn
        .query_row("SELECT run_id FROM reviews", [], |r| r.get(0))
        .unwrap();
    (home, run_id)
}

/// Verdict rows in feedback.jsonl. No file is zero rows; any other read
/// error fails the test, so "nothing recorded" cannot be faked by a file
/// the test could not read.
fn feedback_rows(home: &Path) -> usize {
    let path = home.join("feedback.jsonl");
    match std::fs::read_to_string(&path) {
        Ok(s) => s.lines().filter(|l| !l.trim().is_empty()).count(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => panic!("cannot read {}: {e}", path.display()),
    }
}

#[test]
fn a_candidate_row_that_does_not_decode_fails_feedback_with_exit_3() {
    let (home, run_id) = seeded_home();
    // finding_id is a BLOB: TEXT affinity keeps blobs as blobs, so reading it
    // as a String is a decode error, not a value.
    Connection::open(home.path().join("quorum.db"))
        .unwrap()
        .execute(
            "INSERT INTO review_finding_ids (run_id, finding_id, title, file_path)
             VALUES (?1, X'00FF', 'SQL injection risk', 'src/auth.rs')",
            [&run_id],
        )
        .unwrap();

    let out = feedback(home.path(), "SQL injection risk");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "a lookup that failed is not 'no match'; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("finding id"),
        "stderr must say the finding-id lookup failed; got:\n{stderr}"
    );
    assert_eq!(
        feedback_rows(home.path()),
        0,
        "no unlinked verdict may be recorded"
    );
}

#[test]
fn a_review_log_that_cannot_be_opened_fails_feedback_with_exit_3() {
    // A schema written by a later quorum is the open failure `initialize`
    // does not recover from (a damaged file is renamed aside, with a warning).
    let (home, _) = seeded_home();
    Connection::open(home.path().join("quorum.db"))
        .unwrap()
        .pragma_update(None, "user_version", 9999)
        .unwrap();

    let out = feedback(home.path(), "SQL injection risk");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(
        stderr.contains("cannot open the review log"),
        "stderr must say the review log could not be opened; got:\n{stderr}"
    );
    assert_eq!(feedback_rows(home.path()), 0);
}

#[test]
fn no_match_still_records_the_verdict_unlinked() {
    let (home, _) = seeded_home();
    let out = feedback(home.path(), "SQL injection risk");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(feedback_rows(home.path()), 1);
    let row = only_feedback_row(home.path());
    assert!(
        row.get("finding_id").is_none_or(serde_json::Value::is_null),
        "no match must leave the verdict unlinked; row: {row}"
    );
}

/// The control for the test above: with a matching finding in the review
/// log, the verdict is linked to it. Without this, "unlinked" could pass
/// because linking never works.
#[test]
fn a_match_records_the_verdict_linked() {
    let (home, run_id) = seeded_home();
    Connection::open(home.path().join("quorum.db"))
        .unwrap()
        .execute(
            "INSERT INTO review_finding_ids (run_id, finding_id, title, file_path)
             VALUES (?1, 'F-linked', 'SQL injection risk', 'src/auth.rs')",
            [&run_id],
        )
        .unwrap();

    let out = feedback(home.path(), "SQL injection risk");

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let row = only_feedback_row(home.path());
    assert_eq!(row["finding_id"], "F-linked", "row: {row}");
}

/// The single verdict row in feedback.jsonl, parsed.
fn only_feedback_row(home: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(home.join("feedback.jsonl")).unwrap();
    let rows: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(rows.len(), 1, "expected one row; got:\n{text}");
    serde_json::from_str(rows[0]).unwrap()
}

/// An unlinked verdict for a backfill to retry, then a candidate row whose
/// lookup fails. Returns the home and feedback.jsonl as it was.
fn home_where_backfill_lookup_fails() -> (TempDir, Vec<u8>) {
    let (home, run_id) = seeded_home();
    // Nothing matches yet, so the verdict is recorded unlinked.
    assert_eq!(
        feedback(home.path(), "SQL injection risk").status.code(),
        Some(0)
    );
    let before = std::fs::read(home.path().join("feedback.jsonl")).unwrap();
    Connection::open(home.path().join("quorum.db"))
        .unwrap()
        .execute(
            "INSERT INTO review_finding_ids (run_id, finding_id, title, file_path)
             VALUES (?1, X'00FF', 'SQL injection risk', 'src/auth.rs')",
            [&run_id],
        )
        .unwrap();
    (home, before)
}

/// #758 review round: the backfill that runs before every `review` is
/// best-effort. A failed lookup there is a labelled warning with the way out;
/// it said "Error: ... not rewritten" while the run went on and exited 0.
#[test]
fn opportunistic_backfill_failure_is_a_labelled_warning() {
    let (home, before) = home_where_backfill_lookup_fails();

    let out = support::quorum_with_quorum_home(home.path())
        .args(["review", "--json", "tests/fixtures/rust/clean.rs"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{stderr}");
    assert!(
        stderr.contains("Warning: could not link earlier verdicts")
            && stderr.contains("finding id lookup")
            && stderr.contains("quorum backfill-linkage"),
        "stderr:\n{stderr}"
    );
    assert!(!stderr.contains("Error:"), "stderr:\n{stderr}");
    assert_eq!(
        std::fs::read(home.path().join("feedback.jsonl")).unwrap(),
        before
    );
}

#[test]
fn backfill_linkage_stops_with_exit_3_when_a_lookup_fails() {
    let (home, before) = home_where_backfill_lookup_fails();

    let out = support::quorum_with_quorum_home(home.path())
        .args(["backfill-linkage", "--json"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("finding id lookup"), "stderr:\n{stderr}");
    assert_eq!(
        std::fs::read(home.path().join("feedback.jsonl")).unwrap(),
        before,
        "a failed backfill must not rewrite feedback.jsonl"
    );
}

/// #758 review round: the id resolves, but reading what produced the
/// finding fails. `attribution_for` turned that into "no attribution", so the
/// verdict was linked with model and category silently missing.
#[test]
fn an_attribution_row_that_does_not_decode_fails_feedback_with_exit_3() {
    let (home, run_id) = seeded_home();
    // finding_id and title decode; model is a BLOB, which is not a String.
    Connection::open(home.path().join("quorum.db"))
        .unwrap()
        .execute(
            "INSERT INTO review_finding_ids (run_id, finding_id, title, file_path, model)
             VALUES (?1, 'F1', 'SQL injection risk', 'src/auth.rs', X'00FF')",
            [&run_id],
        )
        .unwrap();

    let out = feedback(home.path(), "SQL injection risk");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{stderr}");
    assert!(stderr.contains("attribution"), "stderr:\n{stderr}");
    assert_eq!(
        feedback_rows(home.path()),
        0,
        "no verdict may be recorded without its attribution"
    );
}
