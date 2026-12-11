//! #849: `--parallel N` bounds every model call and every Context7 search
//! of the axes path, on every review path: the per-file fan-out of a
//! multi-file run, and a single-file or `--parallel 1` run, which used to
//! have no semaphore at all.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The most requests in flight at once, given each one's arrival time and
/// that the mock holds every response for `hold`. A request is in flight
/// from its arrival until its response leaves the mock (arrival + `hold`);
/// the client releases its permit only after that, so a bounded request
/// arrives strictly after the one whose permit it took.
fn peak_in_flight(arrivals: &[Duration], hold: Duration) -> usize {
    arrivals
        .iter()
        .map(|&t| arrivals.iter().filter(|&&s| s <= t && t < s + hold).count())
        .max()
        .unwrap_or(0)
}

/// A source with a library hint (`sqlx`, declared and imported), so every
/// axis asks Context7 its question.
fn write_file_with_library_hint(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n\n[dependencies]\nsqlx = \"0.8\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let path = dir.join("src").join(name);
    std::fs::write(
        &path,
        "use sqlx::PgPool;\nuse sqlx::query_as;\n\npub fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
    )
    .unwrap();
    path
}

#[test]
fn parallel_two_over_six_files_never_has_more_than_two_model_calls_in_flight() {
    const HOLD: Duration = Duration::from_millis(1000);
    let tmp = tempfile::tempdir().unwrap();
    let files: Vec<_> = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"]
        .iter()
        .map(|n| {
            let p = tmp.path().join(n);
            std::fs::write(
                &p,
                "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
            )
            .unwrap();
            p
        })
        .collect();
    let home = tempfile::tempdir().unwrap();

    let (out, sent) =
        support::with_cassette_timed(home.path(), "rust_unwrap_finding", HOLD, |mut cmd| {
            cmd.args([
                "review",
                "--json",
                "--skip-context7",
                "--axes",
                "correctness",
            ])
            .args(["--parallel", "2"])
            .args(&files)
            .output()
            .unwrap()
        });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert_eq!(sent.len(), 6, "one correctness call per file: {stderr}");

    let at: Vec<Duration> = sent.iter().map(|(t, _)| *t).collect();
    let peak = peak_in_flight(&at, HOLD);
    assert!(
        peak <= 2,
        "--parallel 2 had {peak} model calls in flight at once: arrivals {at:?}"
    );
    // Bounded, not serialised: after the warm-up (#847), two run together.
    assert_eq!(
        peak, 2,
        "the calls after the warm-up ran one at a time: {at:?}"
    );
}

#[test]
fn a_single_file_parallel_one_run_sends_its_context7_searches_one_at_a_time() {
    const HOLD: Duration = Duration::from_millis(500);
    let proj = tempfile::tempdir().unwrap();
    let subject = write_file_with_library_hint(proj.path(), "a.rs");
    let home = tempfile::tempdir().unwrap();

    // The Context7 stub: every search answers "no documentation" (an
    // answer, not a failure) after HOLD, and its arrival time is logged.
    struct Timed {
        start: Instant,
        log: Arc<Mutex<Vec<Duration>>>,
    }
    impl wiremock::Respond for Timed {
        fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
            self.log.lock().unwrap().push(self.start.elapsed());
            wiremock::ResponseTemplate::new(404)
                .set_body_string(r#"{"error":"no_documentation_found"}"#)
                .set_delay(HOLD)
        }
    }
    let log = Arc::new(Mutex::new(Vec::new()));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let context7 = rt.block_on(async {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v3/search"))
            .respond_with(Timed {
                start: Instant::now(),
                log: log.clone(),
            })
            .mount(&server)
            .await;
        server
    });

    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.args(["review", "--json", "--axes", "audit", "--parallel", "1"])
            .arg(&subject)
            // A dummy key so searches are sent, to the stub. The private
            // address is allowed by the QUORUM_ALLOW_PRIVATE_BASE_URL the
            // cassette already sets.
            .env("QUORUM_CONTEXT7_BASE_URL", context7.uri())
            .env("CONTEXT7_API_KEY", "ctx7-dummy-not-a-real-key")
            .output()
            .unwrap()
    });
    drop(context7);
    drop(rt);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );

    let mut at = std::mem::take(&mut *log.lock().unwrap());
    at.sort();
    assert!(
        at.len() >= 2,
        "the audit axes each ask Context7 a question; got {} searches: {stderr}",
        at.len()
    );
    let peak = peak_in_flight(&at, HOLD);
    assert_eq!(
        peak, 1,
        "--parallel 1 had {peak} Context7 searches in flight at once: arrivals {at:?}"
    );
}

/// A Context7 base URL that fails the validator (plaintext http to a
/// public host) stops the run before any file is reviewed, rather than
/// sending the key there or quietly reviewing without docs.
#[test]
fn a_context7_base_url_the_validator_rejects_is_a_tool_error() {
    let proj = tempfile::tempdir().unwrap();
    let subject = write_file_with_library_hint(proj.path(), "a.rs");
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum(home.path())
        .args(["review", "--json"])
        .arg(&subject)
        .env("QUORUM_CONTEXT7_BASE_URL", "http://context7.com/api")
        .env("CONTEXT7_API_KEY", "ctx7-dummy-not-a-real-key")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_CONTEXT7_BASE_URL"), "{stderr}");
}
