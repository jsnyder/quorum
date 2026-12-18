//! #870: a `--deep` review records the tokens its agent turns spent. Before
//! the fix `agent_loop` returned only findings, the deep file result was
//! built with zero usage, and every deep run reached the review log with
//! `tokens_in = tokens_out = tokens_cache_read = 0`, so cost and `stats`
//! were wrong for deep runs. Both routes, sequential and parallel.
mod support;

use rusqlite::Connection;

/// The cassette's `usage`: 412 prompt, 87 completion, 300 of the prompt
/// served from cache. Every turn is billed this, so a run's totals are these
/// times the number of turns: per file, the loop's turn (the cassette answers
/// with final content), then by default (#882) the candidates turn and the
/// verify turn.
const PROMPT: i64 = 412;
const COMPLETION: i64 = 87;
const CACHED: i64 = 300;

fn subjects(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    ["a.rs", "b.rs"]
        .iter()
        .map(|n| {
            let p = dir.join(n);
            std::fs::write(
                &p,
                "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().expect(\"a numeric argument\")\n}\n",
            )
            .unwrap();
            p
        })
        .collect()
}

/// `(flag_deep, tokens_in, tokens_out, tokens_cache_read)` of the one
/// review the run logged.
fn logged_usage(home: &std::path::Path) -> (i64, i64, i64, i64) {
    let conn = Connection::open(home.join(".quorum/quorum.db")).unwrap();
    let rows: Vec<(i64, i64, i64, i64)> = conn
        .prepare("SELECT flag_deep, tokens_in, tokens_out, tokens_cache_read FROM reviews")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 1, "expected one logged review: {rows:?}");
    rows[0]
}

#[test]
fn deep_review_records_the_tokens_its_agent_turns_spent() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());
        let home = tempfile::tempdir().unwrap();
        let (out, _sent) =
            support::with_cassette(home.path(), "deep_unwrap_candidates", |mut cmd| {
                cmd.args(["review", "--json", "--skip-context7", "--deep"])
                    .args(["--parallel", parallel])
                    .args(&files)
                    .output()
                    .unwrap()
            });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            matches!(out.status.code(), Some(0..=2)),
            "--parallel {parallel}: review failed: {stderr}"
        );
        assert!(
            stderr.contains("Reviewed 2 file(s)"),
            "--parallel {parallel}: {stderr}"
        );
        // Three turns per file: the loop, candidates, verify.
        let n = 3 * files.len() as i64;
        assert_eq!(
            logged_usage(home.path()),
            (1, PROMPT * n, COMPLETION * n, CACHED * n),
            "--parallel {parallel}: (flag_deep, tokens_in, tokens_out, tokens_cache_read)"
        );
    }
}

/// A deep review that fails still spent its turns: the answer below is prose,
/// so the loop's turn ends it and the candidates turn's answer is not a
/// candidate list; the review fails (exit 3), but the provider billed both
/// turns and the log must say so. `malformed_response`'s `usage`: 412
/// prompt, 87 completion, no cached breakdown.
#[test]
fn a_failed_deep_review_still_records_the_tokens_it_spent() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());
        let home = tempfile::tempdir().unwrap();
        let (out, _sent) = support::with_cassette(home.path(), "malformed_response", |mut cmd| {
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .args(["--parallel", parallel])
                .args(&files)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(3),
            "--parallel {parallel}: an unparseable deep answer fails the review: {stderr}"
        );
        // Two turns per file: the loop, then the candidates turn that failed.
        let n = 2 * files.len() as i64;
        assert_eq!(
            logged_usage(home.path()),
            (1, PROMPT * n, COMPLETION * n, 0),
            "--parallel {parallel}: (flag_deep, tokens_in, tokens_out, tokens_cache_read)"
        );
    }
}

/// A turn whose body the chat parser refuses was still billed (#875 review):
/// `truncated_response` stops at `finish_reason=length`, so
/// `parse_chat_response` fails before the agent sees an answer. Its `usage`
/// (412 prompt, 87 completion) must still reach the log; before the fix the
/// parse error returned ahead of `parse_usage` and the run logged zero.
#[test]
fn a_deep_turn_whose_answer_does_not_parse_still_records_its_tokens() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());
        let home = tempfile::tempdir().unwrap();
        let (out, _sent) = support::with_cassette(home.path(), "truncated_response", |mut cmd| {
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .args(["--parallel", parallel])
                .args(&files)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(3),
            "--parallel {parallel}: a truncated deep answer fails the review: {stderr}"
        );
        let n = files.len() as i64;
        assert_eq!(
            logged_usage(home.path()),
            (1, PROMPT * n, COMPLETION * n, 0),
            "--parallel {parallel}: (flag_deep, tokens_in, tokens_out, tokens_cache_read)"
        );
    }
}

/// The stderr summary's cached-token note counts the same tokens the log
/// does, failed `--deep` files included (#875 review). It used to sum only
/// the files that produced a result, so a run whose deep reviews failed
/// after the provider served cached prompt tokens said nothing about them.
/// `truncated_response_cached` is `truncated_response` with 300 cached.
#[test]
fn the_summary_counts_cached_tokens_of_failed_deep_files() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());
        let home = tempfile::tempdir().unwrap();
        let (out, _sent) =
            support::with_cassette(home.path(), "truncated_response_cached", |mut cmd| {
                cmd.args(["review", "--json", "--skip-context7", "--deep"])
                    .args(["--parallel", parallel])
                    .args(&files)
                    .output()
                    .unwrap()
            });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(3),
            "--parallel {parallel}: {stderr}"
        );
        let n = files.len() as i64;
        assert_eq!(
            logged_usage(home.path()),
            (1, PROMPT * n, COMPLETION * n, CACHED * n),
            "--parallel {parallel}: (flag_deep, tokens_in, tokens_out, tokens_cache_read)"
        );
        let summary = stderr
            .lines()
            .find(|l| l.starts_with("Reviewed "))
            .unwrap_or_else(|| panic!("--parallel {parallel}: no summary line:\n{stderr}"));
        assert!(
            summary.contains(&format!(
                ", {} prompt tokens reported cached by the provider",
                CACHED * n
            )),
            "--parallel {parallel}: {summary}"
        );
    }
}
