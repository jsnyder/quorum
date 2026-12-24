//! Shared spawn helper for integration tests (#501).
//!
//! # Deny-by-default
//!
//! No test spends money unless it explicitly asks. That holds in every
//! environment and for any combination of env vars the developer happens to
//! have exported: a present `QUORUM_API_KEY` must never be sufficient to make
//! a paid call. Before this module, it was -- see #501 and #23.
//!
//! Three layers enforce it, so that no single mistake is enough:
//!
//! 1. **The env surface is stripped here**, in the constructor, rather than by
//!    each test remembering to call `.env_remove`. Remembering is the
//!    discipline that already failed in five files.
//! 2. **A tripwire base_url** (`TRIPWIRE_BASE_URL`) is set on every spawn with
//!    the private-IP allowance deliberately withheld, so a key that gets in
//!    anyway dies loudly in `validate_base_url` before a packet leaves the
//!    process. See the constant's docs for why that works.
//! 3. **`tests/spawn_helper_guard.rs`** fails if any integration test reaches
//!    the binary without going through this module.
//!
//! Real endpoints are reachable two ways, both explicit: `with_cassette`
//! (replays a recorded response off a local mock -- free) and `quorum_live`
//! (requires `QUORUM_TEST_LIVE=1` -- spends real money).

// Each test file uses a different subset of these helpers.
#![allow(dead_code)]

use assert_cmd::Command;
use std::path::Path;

pub mod daemon;
pub mod mcp;

/// Every env var that can send a request off this machine.
///
/// Stripped on every spawn. `QUORUM_API_KEY` alone would stop the spending,
/// but quorum has four independent outbound paths and only one of them is the
/// LLM client -- an audit for #501 found the others reachable purely from a
/// developer's ambient environment:
///
/// | path | destination | gated on |
/// |---|---|---|
/// | LLM client (src/llm_client.rs) | `QUORUM_BASE_URL` | `QUORUM_API_KEY` |
/// | Context7 (`Context7HttpFetcher`, src/context_enrichment.rs) | context7.com, or `QUORUM_CONTEXT7_BASE_URL` | `CONTEXT7_API_KEY` or `~/.context7_key` |
/// | embeddings (src/embeddings.rs) | huggingface.co | *nothing* -- see `QUORUM_DISABLE_EMBEDDINGS` in `sanitize` |
/// | GitHub PR post (src/main.rs:1001, :3347) | api.github.com | `GITHUB_TOKEN` + an explicit subcommand |
///
/// Only the first is covered by [`TRIPWIRE_BASE_URL`]; the rest build their
/// own `reqwest::Client` against a hardcoded host and never see
/// `validate_base_url`. They are closed here, at layer 1, by removing the
/// credential that unlocks them. Pinning `HOME` to a tempdir additionally
/// covers Context7's `~/.context7_key` fallback.
const NETWORK_ENV_VARS: &[&str] = &[
    "QUORUM_API_KEY",
    "QUORUM_BASE_URL",
    "QUORUM_MODEL",
    "QUORUM_ENSEMBLE_MODELS",
    "QUORUM_BYPASS_PROXY_CACHE",
    // The judge is a second LLM call on top of the review.
    "QUORUM_JUDGE",
    "QUORUM_JUDGE_MODEL",
    // Escape hatches for the base_url validator. Cleared so a developer who
    // set them for local Ollama work cannot accidentally disarm the tripwire
    // described on TRIPWIRE_BASE_URL.
    "QUORUM_ALLOW_PRIVATE_BASE_URL",
    "QUORUM_UNSAFE_BASE_URL",
    "QUORUM_ALLOWED_BASE_URL_HOSTS",
    // Non-LLM outbound paths, per the table above.
    "CONTEXT7_API_KEY",
    // #849: where Context7 searches (and the Context7 key) go.
    "QUORUM_CONTEXT7_BASE_URL",
    "GITHUB_TOKEN",
    "GITHUB_REPOSITORY",
    // #734: where `feedback --pull` sends the GitHub token.
    "QUORUM_GITHUB_API_BASE",
    // #775: GitHub Enterprise hosts allowed to receive the GitHub token.
    "QUORUM_GITHUB_API_HOSTS",
];

/// Env vars that change review behaviour without costing money.
///
/// Not a spending problem -- a hermeticity one, and the same class of bug as
/// #23: a developer who exported one of these while debugging gets different
/// test results than CI, for reasons no test output explains.
const DETERMINISM_ENV_VARS: &[&str] = &[
    "QUORUM_DISABLE_AST_GROUNDING",
    "QUORUM_DISABLE_CALIBRATOR",
    "QUORUM_DISABLE_FEW_SHOT",
    "QUORUM_DISABLE_FUZZY_MATCHING",
    "QUORUM_FORCE_THRESHOLD",
    "QUORUM_NO_RRF",
    "QUORUM_REASONING_EFFORT",
    // #939: adds a field to every request.
    "QUORUM_SERVICE_TIER",
    "QUORUM_RUBRIC_GATE",
    "QUORUM_TRACE",
    "QUORUM_ALLOWED_AGENTS",
    // #882: `0` makes `--deep` single-pass, which changes every deep test's
    // request and token counts.
    "QUORUM_DEEP_CANDIDATES",
    // Sets how many tool calls `--deep` runs, which changes the requests of
    // every deep test whose cassette calls tools.
    "QUORUM_DEEP_TOOL_CALLS",
    // #917: `1` adds find_definition to every deep request's tool list.
    "QUORUM_DEEP_FIND_DEFINITION",
    // #928: `1` replaces the whole diff in every request.
    "QUORUM_RELATED_DIFF",
];

/// Env vars that `invoked_from` auto-detection keys on.
///
/// Not a money problem -- a hermeticity one. Left set, the same test records a
/// different `invoked_from` depending on whether it ran under Claude Code, CI,
/// or a bare shell.
const CALLER_ENV_VARS: &[&str] = &[
    "CLAUDE_CODE",
    "CODEX_CI",
    "GEMINI_CLI",
    "AGENT",
    "GITHUB_ACTIONS",
];

/// A base_url that cannot reach anything, and that fails *loudly* if used.
///
/// This is layer 2 of the deny-by-default stack. It exploits an asymmetry
/// between quorum's two URL validators:
///
/// - `Config::validate_url` (src/config.rs) permits plaintext http on
///   loopback unconditionally, so setting this never breaks a normal
///   AST-only run.
/// - `validate_base_url` (src/llm_client.rs) does not. A loopback host sets
///   `host_is_private = true`, and with `QUORUM_ALLOW_PRIVATE_BASE_URL`
///   absent -- which `NETWORK_ENV_VARS` guarantees -- it bails immediately with
///   the actionable private-IP error.
///
/// `validate_base_url` runs inside `OpenAiClient::new`, which is only reached
/// when something actually tries to build an LLM client. So the tripwire is
/// inert for the AST-only path and fires only on an un-opted-in LLM call --
/// as a hard error with a readable message, before any network I/O. A silent
/// charge becomes a loud failure.
///
/// Port 9 (discard) is conventional for "nothing is listening here". The port
/// is never dialed; validation rejects the URL first.
pub const TRIPWIRE_BASE_URL: &str = "http://127.0.0.1:9";

/// Set by a developer who has decided to spend real money on a test run.
const LIVE_OPT_IN: &str = "QUORUM_TEST_LIVE";

/// Every var stripped on every spawn, in one iterator.
pub fn stripped_vars() -> impl Iterator<Item = &'static str> {
    NETWORK_ENV_VARS
        .iter()
        .chain(DETERMINISM_ENV_VARS)
        .chain(CALLER_ENV_VARS)
        .copied()
        .chain(std::iter::once("QUORUM_HOME"))
}

/// Strip the ambient environment down to something reproducible.
///
/// Shared by every constructor below so the deny-by-default rules live in
/// exactly one place.
fn sanitize(cmd: &mut Command) {
    for var in stripped_vars() {
        cmd.env_remove(var);
    }
    cmd.env("QUORUM_BASE_URL", TRIPWIRE_BASE_URL);
    // #565: the fifth outbound path. `LocalEmbedder::new` downloads
    // BAAI/bge-small-en-v1.5 from HuggingFace when the cache is cold, and the
    // cache is `$HOME/.quorum/models` -- which every helper here points at a
    // fresh temp dir, so it is cold on every spawn. It is gated on no
    // credential, so there was nothing in NETWORK_ENV_VARS to strip: stripping
    // cannot disable a path that needs no key. Setting the off switch can.
    //
    // Found when a transient DNS stall parked six of these processes for 90
    // minutes with no timeout anywhere in the stack.
    cmd.env("QUORUM_DISABLE_EMBEDDINGS", "1");
}

/// The sanctioned way to spawn `quorum` in an integration test.
///
/// Isolates the home directory to `home` and removes every env var that could
/// reach an LLM. Sets both `HOME` (Unix) and `USERPROFILE` (Windows, preferred
/// by `ProdDeps::from_env` per src/context/cli.rs) so a test cannot leak into
/// the developer's real profile on either platform.
pub fn quorum(home: &Path) -> Command {
    isolate(
        Command::cargo_bin("quorum").expect("quorum binary builds"),
        home,
    )
}

/// `HOME`/`USERPROFILE` pinned to `home` and the env stripped: what every
/// `assert_cmd` constructor here applies, in one place.
fn isolate(mut cmd: Command, home: &Path) -> Command {
    cmd.env("HOME", home).env("USERPROFILE", home);
    sanitize(&mut cmd);
    cmd
}

/// Same guarantees as [`quorum`], but points `QUORUM_HOME` at `home` as well.
/// For tests that exercise the `QUORUM_HOME` override itself.
///
/// `HOME` is pinned here too, and that is load-bearing rather than tidiness:
/// Context7 falls back to reading `$HOME/.context7_key` when
/// `CONTEXT7_API_KEY` is unset (`Context7HttpFetcher::from_env`). Setting only
/// `QUORUM_HOME` would leave the developer's real profile readable, so
/// stripping the env var would not actually close that outbound path.
pub fn quorum_with_quorum_home(home: &Path) -> Command {
    // Delegates rather than repeating the setup. The earlier version built its
    // own Command and forgot to pin HOME, which left Context7's
    // `~/.context7_key` fallback reading the developer's real profile. One
    // constructor means one place that can be wrong.
    let mut cmd = quorum(home);
    cmd.env("QUORUM_HOME", home); // after sanitize, which removes it
    cmd
}

/// [`quorum`] with `HOME` and `QUORUM_HOME` pointed at two *different*
/// directories, for tests that prove state follows `QUORUM_HOME` and nothing
/// leaks back to `$HOME/.quorum` (#716). [`quorum_with_quorum_home`] points
/// both at one directory, so it cannot tell the two apart.
pub fn quorum_with_separate_quorum_home(home: &Path, quorum_home: &Path) -> Command {
    let mut cmd = quorum(home);
    cmd.env("QUORUM_HOME", quorum_home); // after sanitize, which removes it
    cmd
}

/// `sanitize` for the `std::process::Command` variants.
fn sanitize_std(cmd: &mut std::process::Command) {
    for var in stripped_vars() {
        cmd.env_remove(var);
    }
    cmd.env("QUORUM_BASE_URL", TRIPWIRE_BASE_URL);
    // #565: the fifth outbound path. `LocalEmbedder::new` downloads
    // BAAI/bge-small-en-v1.5 from HuggingFace when the cache is cold, and the
    // cache is `$HOME/.quorum/models` -- which every helper here points at a
    // fresh temp dir, so it is cold on every spawn. It is gated on no
    // credential, so there was nothing in NETWORK_ENV_VARS to strip: stripping
    // cannot disable a path that needs no key. Setting the off switch can.
    //
    // Found when a transient DNS stall parked six of these processes for 90
    // minutes with no timeout anywhere in the stack.
    cmd.env("QUORUM_DISABLE_EMBEDDINGS", "1");
}

fn quorum_std_bare() -> std::process::Command {
    std::process::Command::new(assert_cmd::cargo::cargo_bin("quorum"))
}

/// Same guarantees as [`quorum`], as a `std::process::Command`.
///
/// For tests that need to configure stdio (pipes, closed descriptors) or to
/// `spawn` rather than wait -- `assert_cmd::Command` exposes neither.
pub fn quorum_std(home: &Path) -> std::process::Command {
    let mut cmd = quorum_std_bare();
    cmd.env("HOME", home).env("USERPROFILE", home);
    sanitize_std(&mut cmd);
    cmd
}

/// [`quorum_std`] with `QUORUM_HOME` pointed at `home` as well.
///
/// Pins `HOME` for the same reason as [`quorum_with_quorum_home`].
pub fn quorum_std_with_quorum_home(home: &Path) -> std::process::Command {
    // Delegates, for the same reason as `quorum_with_quorum_home`.
    let mut cmd = quorum_std(home);
    cmd.env("QUORUM_HOME", home); // after sanitize, which removes it
    cmd
}

/// Replay a recorded LLM response to the spawned binary. Costs nothing.
///
/// Pure env-stripping makes the suite free and hermetic but leaves the LLM
/// path with *zero* integration coverage, which is its own hole. This closes
/// it: a checked-in provider response from `tests/fixtures/llm/<cassette>.json`
/// is served off a loopback `wiremock` server, and the binary reviews against
/// it exactly as it would against a real endpoint.
///
/// The three interacting env vars this needs are the reason the helper exists.
/// `Config::validate_url` accepts loopback http, but `validate_base_url`
/// rejects it unless `QUORUM_ALLOW_PRIVATE_BASE_URL=1` -- deliberate post-#167
/// semantics, since the scheme check keys on whether the host is actually
/// private rather than on the env var. Getting one of the three wrong yields a
/// confusing failure, so no individual test should have to.
///
/// The closure form keeps the server and its runtime alive for exactly the
/// duration of the run, and shuts both down after.
///
/// # Returns the requests the binary actually sent
///
/// The mock matches any `POST /chat/completions` and does not inspect the
/// request body, so on its own it would replay the cassette no matter what
/// the binary sent -- including a truncated prompt, a missing system message,
/// or no prompt at all. That is the classic VCR staleness hole: the test stays
/// green while testing nothing about prompt assembly.
///
/// Matching strictly on the body would be the over-correction, since then
/// every prompt tweak forces a re-record with real money. Instead the captured
/// request bodies come back with the result, so a test can pin a few
/// invariants that break loudly on a real regression and survive a wording
/// change. See `tests/llm_path_replay.rs`.
///
/// Recording a new cassette is `scripts/record-llm-cassette.sh`, run by hand.
/// There is deliberately no record mode wired into the harness: it would run
/// twice a year, and would itself need to be money-safe.
pub fn with_cassette<T>(
    home: &Path,
    cassette: &str,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<serde_json::Value>) {
    with_cassette_status(home, 200, cassette, f)
}

/// [`with_cassette`] with the HTTP status the mock answers with, for a
/// provider error such as a proxy budget cap (HTTP 400 with an error body,
/// #761). Error statuses quorum retries (429, 5xx) are answered on every
/// attempt, so a test of one pays the client's backoff.
pub fn with_cassette_status<T>(
    home: &Path,
    status: u16,
    cassette: &str,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<serde_json::Value>) {
    with_cassette_on(quorum(home), status, cassette, f)
}

/// [`quorum`] run from a copy of the binary placed in `dir`, so a test can
/// put files next to the executable. The binary reads `<exe dir>/skills/`
/// (`main.rs`, `bundled_skills_dir`); in `target/debug` nothing is there, so
/// without this no test can see what a stale directory beside an installed
/// or `target/release` binary does to a review.
///
/// A hard link when `dir` is on the same filesystem as the build (cheap: the
/// debug binary is over 100 MB), else a copy.
pub fn quorum_relocated(home: &Path, dir: &Path) -> Command {
    let placed = place_binary(&assert_cmd::cargo::cargo_bin("quorum"), dir);
    isolate(Command::new(placed), home)
}

/// Put `built` in `dir` under its own name and return the new path. Panics
/// if something is already there: an earlier placement is a hard link to
/// `built`, and copying over it would truncate the build itself.
pub fn place_binary(built: &Path, dir: &Path) -> std::path::PathBuf {
    let placed = dir.join(built.file_name().expect("binary has a file name"));
    assert!(
        std::fs::symlink_metadata(&placed).is_err(),
        "{} already exists; relocate into a fresh directory",
        placed.display()
    );
    if std::fs::hard_link(built, &placed).is_err() {
        std::fs::copy(built, &placed).expect("copy the quorum binary");
    }
    placed
}

/// [`with_cassette_status`] for a command built by another helper here, such
/// as [`quorum_relocated`]. Takes the `Command` rather than a binary path so
/// the env stripping cannot be skipped.
pub fn with_cassette_on<T>(
    base: Command,
    status: u16,
    cassette: &str,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<serde_json::Value>) {
    with_cassette_env(status, cassette, |env| {
        let mut cmd = base;
        cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        f(cmd)
    })
}

/// The cassette server behind [`with_cassette_on`], handing `f` the env vars
/// that point a `quorum` process at it rather than a command: for a process
/// spawned as a `std::process::Command`, or more than once, such as a daemon
/// ([`daemon::start`]). Apply them only to a command built by a helper here,
/// after it has sanitised the env.
pub fn with_cassette_env<T>(
    status: u16,
    cassette: &str,
    f: impl FnOnce(&[(&'static str, String)]) -> T,
) -> (T, Vec<serde_json::Value>) {
    serve_cassettes(status, cassette, None, f)
}

/// [`with_cassette`] that answers the judge's requests apart from every
/// other call (#801): a judge prompt (it carries `</findings_to_judge>`) gets
/// `judge_status` with `judge_cassette`, everything else 200 with
/// `cassette`. A test of a failed judge call needs the reviewer to succeed,
/// or the run exits 3 for the reviewer's failure and proves nothing about
/// the judge's.
pub fn with_cassette_judge_status<T>(
    home: &Path,
    cassette: &str,
    judge_status: u16,
    judge_cassette: &str,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<serde_json::Value>) {
    let base = quorum(home);
    let judge = Some(("</findings_to_judge>", judge_status, judge_cassette));
    serve_cassettes(200, cassette, judge, |env| {
        let mut cmd = base;
        cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        f(cmd)
    })
}

/// [`with_cassette`] that answers every `POST /chat/completions` after
/// `delay` and returns each request with the time it arrived, measured from
/// when the mock started, in arrival order (#847). The response leaves the
/// mock at arrival + `delay`, so a test can tell whether one request had
/// completed before another started, and whether two were in flight at once.
pub fn with_cassette_timed<T>(
    home: &Path,
    cassette: &str,
    delay: std::time::Duration,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<(std::time::Duration, serde_json::Value)>) {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    struct Timed {
        start: Instant,
        delay: std::time::Duration,
        body: serde_json::Value,
        log: Arc<Mutex<Vec<(std::time::Duration, serde_json::Value)>>>,
    }
    impl Respond for Timed {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let sent = serde_json::from_slice(&req.body)
                .unwrap_or_else(|e| panic!("request body the binary sent is not JSON: {e}"));
            self.log.lock().unwrap().push((self.start.elapsed(), sent));
            ResponseTemplate::new(200)
                .set_body_json(self.body.clone())
                .set_delay(self.delay)
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime for the cassette server");
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(Timed {
                start: Instant::now(),
                delay,
                body: load_cassette(cassette),
                log: log.clone(),
            })
            .mount(&server)
            .await;
        server
    });

    let mut cmd = quorum(home);
    cmd.env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-cassette-not-a-real-key");
    let out = f(cmd);

    drop(server);
    drop(rt);
    let mut sent = std::mem::take(&mut *log.lock().unwrap());
    sent.sort_by_key(|(at, _)| *at);
    (out, sent)
}

/// A stub HTTP server that counts requests in flight (#849): each request
/// counts from when its body has arrived until just before its response is
/// written, `hold` later. The count drops before the reply leaves, so a
/// client that sends its next request only after a reply can never be seen
/// overlapping it: `max_in_flight` above a bound is a real breach, never
/// timing noise. Every request gets `status` and `body`, whatever its path.
pub struct InFlightStub {
    uri: String,
    current: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    total: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl InFlightStub {
    pub fn start(status: u16, body: String, hold: std::time::Duration) -> Self {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the stub");
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let current = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        let body = Arc::new(body);
        let (c, m, t) = (current.clone(), max.clone(), total.clone());
        // Detached: the accept loop ends with the test process.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (c, m, t, body) = (c.clone(), m.clone(), t.clone(), body.clone());
                std::thread::spawn(move || {
                    // Read the head, then Content-Length bytes of body.
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let head_end = loop {
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    t.fetch_add(1, Ordering::SeqCst);
                    let now = c.fetch_add(1, Ordering::SeqCst) + 1;
                    m.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(hold);
                    c.fetch_sub(1, Ordering::SeqCst);
                    let reply = format!(
                        "HTTP/1.1 {status} STUB\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                    let _ = stream.flush();
                });
            }
        });
        Self {
            uri,
            current,
            max,
            total,
        }
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The most requests that were in flight at once.
    pub fn max_in_flight(&self) -> usize {
        self.max.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Requests received.
    pub fn total(&self) -> usize {
        self.total.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// [`with_cassette`] served by an [`InFlightStub`] holding every reply for
/// `hold`, returning the stub so a test can read the in-flight peak (#849).
pub fn with_cassette_in_flight<T>(
    home: &Path,
    cassette: &str,
    hold: std::time::Duration,
    f: impl FnOnce(Command) -> T,
) -> (T, InFlightStub) {
    let stub = InFlightStub::start(200, load_cassette(cassette).to_string(), hold);
    let mut cmd = quorum(home);
    cmd.env("QUORUM_BASE_URL", stub.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-cassette-not-a-real-key");
    let out = f(cmd);
    (out, stub)
}

fn load_cassette(cassette: &str) -> serde_json::Value {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/llm")
        .join(format!("{cassette}.json"));
    serde_json::from_str(
        &std::fs::read_to_string(&fixture)
            .unwrap_or_else(|e| panic!("cassette {} unreadable: {e}", fixture.display())),
    )
    .unwrap_or_else(|e| panic!("cassette {} is not valid JSON: {e}", fixture.display()))
}

/// [`with_cassette`] that answers the requests for one model apart from the
/// rest (#809): a request whose body names `model` gets `model_status` with
/// `model_cassette`, every other call 200 with `cassette`. An `--ensemble`
/// test of one failing model needs the others to answer, or it cannot show
/// that their findings are kept.
pub fn with_cassette_model_status<T>(
    home: &Path,
    cassette: &str,
    model: &str,
    model_status: u16,
    model_cassette: &str,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<serde_json::Value>) {
    let base = quorum(home);
    // `post_json` sends the body with reqwest's `.json()`, which writes
    // compact serde_json, so the model field is exactly this text. If the
    // body were ever pretty-printed the marker would miss and the tests that
    // use it go red (no call fails), not green.
    let marker = format!("\"model\":\"{model}\"");
    let matching = Some((marker.as_str(), model_status, model_cassette));
    serve_cassettes(200, cassette, matching, |env| {
        let mut cmd = base;
        cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        f(cmd)
    })
}

/// [`with_cassette`] for a `--deep` loop that calls tools (#895): a request
/// with no tool result in it yet gets `tool_call_cassette`, and every
/// request after the tools ran gets `cassette`. One body for every request
/// cannot do this: a tool-call answer to the turns that offer no tools
/// fails the review.
pub fn with_cassette_after_tool_calls<T>(
    home: &Path,
    tool_call_cassette: &str,
    cassette: &str,
    f: impl FnOnce(Command) -> T,
) -> (T, Vec<serde_json::Value>) {
    let base = quorum(home);
    // How chat completions and the Responses API each link a tool result to
    // its call. `post_json` sends compact serde_json, and quotes inside
    // message text are escaped, so only a real tool result carries this text.
    // If it ever missed, every turn would get the tool call and the review
    // would fail: red, not green.
    let responses = load_cassette(tool_call_cassette)["output"].is_array();
    let marker = if responses {
        "\"type\":\"function_call_output\""
    } else {
        "\"role\":\"tool\""
    };
    let after = Some((marker, 200, cassette));
    serve_cassettes(200, tool_call_cassette, after, |env| {
        let mut cmd = base;
        cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        f(cmd)
    })
}

/// The mock behind every cassette helper. `matching`, when set, answers the
/// requests whose body contains its text (a judge prompt, one model) with
/// its own status and body ahead of the catch-all.
fn serve_cassettes<T>(
    status: u16,
    cassette: &str,
    matching: Option<(&str, u16, &str)>,
    f: impl FnOnce(&[(&'static str, String)]) -> T,
) -> (T, Vec<serde_json::Value>) {
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let body = load_cassette(cassette);
    let matching = matching.map(|(m, s, c)| (m.to_owned(), s, load_cassette(c)));

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime for the cassette server");
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        if let Some((marker, matched_status, matched_body)) = matching {
            // A Responses-shaped answer is served only where that API lives, so
            // a request sent to the wrong endpoint does not get it.
            let endpoint = if matched_body["output"].is_array() {
                "/responses"
            } else {
                "/chat/completions"
            };
            // Priority 1 outranks the catch-all below (default priority 5).
            Mock::given(method("POST"))
                .and(path(endpoint))
                .and(body_string_contains(marker))
                .respond_with(ResponseTemplate::new(matched_status).set_body_json(matched_body))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body.clone()))
            .mount(&server)
            .await;
        // The Responses API is a second egress shape, used for codex models
        // (`RESPONSES_API_MODELS`). Mounted so a secret-egress guard can reach
        // it -- an endpoint the mock does not serve is an endpoint the guard
        // silently never inspects.
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    });

    let env = [
        ("QUORUM_BASE_URL", server.uri()),
        ("QUORUM_ALLOW_PRIVATE_BASE_URL", "1".to_owned()),
        ("QUORUM_API_KEY", "sk-cassette-not-a-real-key".to_owned()),
    ];

    let out = f(&env);

    let sent = rt.block_on(async {
        server
            .received_requests()
            .await
            .expect("wiremock failed to record received requests")
            .iter()
            .map(|r| {
                serde_json::from_slice(&r.body)
                    .unwrap_or_else(|e| panic!("request body the binary sent is not JSON: {e}"))
            })
            .collect::<Vec<serde_json::Value>>()
    });

    drop(server);
    (out, sent)
}

/// Spawn `quorum` pointed at a real endpoint, spending real money.
///
/// Panics unless `QUORUM_TEST_LIVE=1` is set. A present `QUORUM_API_KEY` is
/// deliberately *not* sufficient -- present-key-means-live is the #501 bug and
/// must not survive in any form.
pub fn quorum_live(home: &Path) -> Command {
    let opted_in = std::env::var(LIVE_OPT_IN).is_ok_and(|v| v == "1");
    assert!(
        opted_in,
        "This test makes a real, paid LLM call. Set {LIVE_OPT_IN}=1 to allow it.\n\
         A present QUORUM_API_KEY is not enough on purpose -- see issue #501."
    );

    let api_key = std::env::var("QUORUM_API_KEY")
        .unwrap_or_else(|_| panic!("{LIVE_OPT_IN}=1 was set but QUORUM_API_KEY is not available"));

    let mut cmd = quorum(home);
    cmd.env("QUORUM_API_KEY", api_key);
    if let Ok(base) = std::env::var("QUORUM_BASE_URL") {
        cmd.env("QUORUM_BASE_URL", base);
    } else {
        cmd.env_remove("QUORUM_BASE_URL"); // fall back to the production default
    }
    if let Ok(model) = std::env::var("QUORUM_MODEL") {
        cmd.env("QUORUM_MODEL", model);
    }
    cmd
}

/// Whether `ast-grep` is in PATH, for a test whose subject is an ast-grep
/// rule hit (the judge judges nothing else). Without it such a test has
/// nothing to observe: on a developer machine it says so and the caller
/// returns; under CI (`CI` set, as on GitHub Actions) it panics, because CI
/// installs a pinned ast-grep (`.github/workflows/ci.yml`) and a skip there
/// would pass while testing nothing (#767).
#[must_use]
pub fn require_ast_grep(reason: &str) -> bool {
    let present = std::process::Command::new("ast-grep")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !present {
        assert!(
            std::env::var_os("CI").is_none(),
            "ast-grep is not in PATH under CI, so {reason}; install it in the workflow"
        );
        eprintln!("skipping: ast-grep is not in PATH, so {reason}");
    }
    present
}
