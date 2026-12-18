/// HTTP daemon: serves review requests over localhost.
/// CLI clients can connect via `quorum review --daemon` instead of parsing locally.
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};

use crate::cache::ParseCache;
use crate::config::{Config, EnvConfigSource};
use crate::feedback::FeedbackStore;
use crate::finding::Finding;
use crate::llm_client::review_client;
use crate::parser::Language;
use crate::pipeline::{self, LlmReviewer, PipelineConfig};

/// Shared state for the HTTP daemon.
pub struct DaemonState {
    pub parse_cache: Arc<ParseCache>,
    pub config: Config,
    pub feedback_store: FeedbackStore,
    pub llm_reviewer: Option<Box<dyn LlmReviewer>>,
}

#[derive(Deserialize)]
pub struct ReviewRequest {
    pub file_path: String,
    pub code: String,
    /// Per-request reviewer model override (`--model`). Empty/absent falls
    /// back to the daemon's configured model. Without this the daemon
    /// silently ignored the caller's model selection.
    #[serde(default)]
    pub models: Vec<String>,
    /// `--complexity-threshold`. 0 (absent) means complexity findings are
    /// off, the same default as the local path.
    #[serde(default)]
    pub complexity_threshold: u32,
    /// `--diff-file`: the whole unified diff as the user gave it (#786).
    /// Parsed here by the one strict parser, and the file's view built by
    /// `pipeline::change_view`, as on the CLI paths. Malformed, or not
    /// matching `code`, is an error response, never a plain-file review.
    #[serde(default)]
    pub diff: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ReviewResponse {
    pub findings: Vec<Finding>,
    pub cache_hit: bool,
    /// True when the review used the request's `diff` (#786). A daemon
    /// older than the field ignores an unknown `diff` and omits this, so it
    /// reads as false and the CLI refuses the review instead of showing a
    /// whole-file one as diff-scoped.
    #[serde(default)]
    pub diff_applied: bool,
    /// True when the daemon matched this file to a section of the diff
    /// (`pipeline::diff_names_file`). The daemon resolves the path itself;
    /// in another mount namespace it can fail to, and would stamp every
    /// finding outside the diff. The CLI compares this with its own match.
    #[serde(default)]
    pub diff_names_file: bool,
}

#[derive(Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub cache_size: usize,
    pub cache_hits: u64,
    pub cache_misses: u64,
    /// `/review` takes a `diff` (#786). The CLI checks this before sending
    /// one, so a daemon older than the field (absent reads as false) is
    /// refused before any review is paid for.
    #[serde(default)]
    pub diff: bool,
    /// The largest `/review` body this daemon accepts, in bytes (#786). The
    /// CLI checks each request against it before sending; absent (an older
    /// daemon), it uses its own `MAX_REQUEST_BYTES`.
    #[serde(default)]
    pub max_request_bytes: Option<usize>,
}

/// The largest `/review` body the daemon accepts: axum's default for
/// `Json`, stated here because the CLI names it when a request (the file
/// and the whole diff) is over it (#786).
pub const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;

#[derive(Serialize)]
pub struct StatsResponse {
    pub cache: CacheStatsJson,
    pub feedback_count: usize,
}

#[derive(Serialize)]
pub struct CacheStatsJson {
    pub size: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
}

/// Build the axum router.
pub fn build_router(state: Arc<DaemonState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/stats", get(stats))
        .route("/review", post(review))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state)
}

async fn health(State(state): State<Arc<DaemonState>>) -> Json<HealthResponse> {
    let cs = state.parse_cache.stats();
    Json(HealthResponse {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        cache_size: cs.size,
        cache_hits: cs.hits,
        cache_misses: cs.misses,
        diff: true,
        max_request_bytes: Some(MAX_REQUEST_BYTES),
    })
}

async fn stats(
    State(state): State<Arc<DaemonState>>,
) -> Result<Json<StatsResponse>, (StatusCode, String)> {
    let cs = state.parse_cache.stats();
    // #774: an unreadable store is an error, not a count of 0 (the same
    // answer as a fresh install). Shaped like `/review`'s since #758.
    let feedback_count = state.feedback_store.count().map_err(feedback_store_error)?;
    Ok(Json(StatsResponse {
        cache: CacheStatsJson {
            size: cs.size,
            capacity: cs.capacity,
            hits: cs.hits,
            misses: cs.misses,
            hit_rate: cs.hit_rate(),
        },
        feedback_count,
    }))
}

/// The response for a feedback store that could not be read: a 500 with the
/// reason, never a default (#758 for `/review`, #774 for `/stats`).
fn feedback_store_error(e: anyhow::Error) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Could not load feedback store: {e:#}"),
    )
}

/// The response for a review that failed. A model call that failed or did
/// not parse (#809) is a 502 naming the model, the kind and the provider's
/// message (redacted): the daemon's upstream failed, and a 200 with the
/// findings that survived read as a complete review. Anything else is a 500.
fn review_error(e: anyhow::Error) -> (StatusCode, String) {
    let status = if e.downcast_ref::<pipeline::ModelCallsFailed>().is_some() {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, format!("Review error: {e}"))
}

async fn review(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<ReviewRequest>,
) -> Result<Json<ReviewResponse>, (StatusCode, String)> {
    let lang = Language::from_path(std::path::Path::new(&req.file_path)).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            format!("Unsupported file type: {}", req.file_path),
        )
    })?;

    let cache_before = state.parse_cache.stats().hits;

    // #758: an unreadable store is an error, not "no feedback". Defaulting
    // to empty gave an uncalibrated review that looked like a normal one.
    let feedback = state
        .feedback_store
        .load_all()
        .map_err(feedback_store_error)?;
    // Bound the caller-supplied override. This array multiplies LLM calls --
    // one review pass per model -- so accepting it unvalidated turns a single
    // HTTP request into arbitrary API spend. Cap the count and the identifier
    // length, and drop duplicates.
    const MAX_MODELS: usize = 4;
    const MAX_MODEL_LEN: usize = 64;
    let models = if req.models.is_empty() {
        vec![state.config.model.clone()]
    } else {
        if req.models.len() > MAX_MODELS {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("at most {MAX_MODELS} models may be requested"),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(req.models.len());
        for m in &req.models {
            let m = m.trim();
            if m.is_empty() {
                continue;
            }
            if m.len() > MAX_MODEL_LEN {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("model identifier exceeds {MAX_MODEL_LEN} characters"),
                ));
            }
            if seen.insert(m.to_owned()) {
                out.push(m.to_owned());
            }
        }
        if out.is_empty() {
            vec![state.config.model.clone()]
        } else {
            out
        }
    };
    // #786: parsed and ranged as `run_review` does, by the same function.
    let (parsed_diff, diff_ranges) = match req.diff.as_deref().map(pipeline::parse_diff) {
        Some(Ok((parsed, ranges))) => (Some(Arc::new(parsed)), ranges),
        Some(Err(e)) => {
            return Err((StatusCode::BAD_REQUEST, format!("malformed diff: {e}")));
        }
        None => (None, None),
    };
    let pipeline_cfg = PipelineConfig {
        models,
        feedback,
        complexity_threshold: req.complexity_threshold,
        diff_ranges,
        parsed_diff,
        // User rules live beside the feedback log in the state dir (#716).
        user_rules_dir: state
            .feedback_store
            .path()
            .parent()
            .map(quorum::state_dir::user_rules_dir),
        ..Default::default()
    };

    // #787: a diff that does not match the file cannot be redacted against
    // it. Checked before any review, as `run_review` does, since the view
    // is otherwise built only when a model is configured.
    let file_path = std::path::Path::new(&req.file_path);
    pipeline::check_diff_matches(file_path, &req.code, &pipeline_cfg)
        .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, format!("{e}")))?;
    let diff_names_file = pipeline::diff_names_file(file_path, &pipeline_cfg);

    let result = pipeline::review_source(
        file_path,
        &req.code,
        lang,
        state.llm_reviewer.as_deref(),
        &pipeline_cfg,
        Some(&state.parse_cache),
    )
    .await
    .map_err(review_error)?;

    let cache_hit = state.parse_cache.stats().hits > cache_before;

    Ok(Json(ReviewResponse {
        findings: result.findings,
        cache_hit,
        diff_applied: req.diff.is_some(),
        diff_names_file,
    }))
}

/// Default socket path for the daemon.
pub fn default_socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("quorum.sock")
}

/// Default port for the daemon.
pub const DEFAULT_PORT: u16 = 7842;

/// Create the daemon state.
pub fn create_daemon_state(cache_capacity: usize) -> anyhow::Result<Arc<DaemonState>> {
    let config = Config::load(&EnvConfigSource)?;
    // #716: this read `$HOME/.quorum` directly, so the daemon ignored
    // QUORUM_HOME while every CLI command honoured it.
    let state_dir = quorum::state_dir::quorum_dir()?;
    // A fresh install has no state dir yet. Create it at startup, as the CLI
    // paths do on first write, so the daemon fails here (with the reason)
    // if it cannot, rather than on every request (Codex on #779).
    std::fs::create_dir_all(&state_dir)
        .map_err(|e| anyhow::anyhow!("cannot create the state dir {}: {e}", state_dir.display()))?;
    let feedback_path = state_dir.join("feedback.jsonl");
    let feedback_store = FeedbackStore::new(feedback_path);

    // The daemon holds ONE long-lived client, so cache-bypass is a process-level
    // setting rather than a per-request one. Honour the env var at startup;
    // `review --daemon --no-cache` is rejected outright rather than silently
    // ignored (see run_review_via_daemon).
    let bypass_proxy_cache = std::env::var("QUORUM_BYPASS_PROXY_CACHE")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    // The same goes for the reasoning effort: `review --daemon
    // --reasoning-effort` is refused, and QUORUM_REASONING_EFFORT (checked by
    // `Config::load` above) is read once here.
    let llm_reviewer: Option<Box<dyn LlmReviewer>> = review_client(&config, None)?
        .map(|c| Box::new(c.with_bypass_proxy_cache(bypass_proxy_cache)) as Box<dyn LlmReviewer>);

    Ok(Arc::new(DaemonState {
        parse_cache: Arc::new(ParseCache::new(cache_capacity)),
        config,
        feedback_store,
        llm_reviewer,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A feedback store path in its own temp dir, kept for the process.
    ///
    /// The MCP server and daemon take the user rules root from the store's
    /// parent (#716). A fixed `/tmp/x.jsonl` store made `/tmp` the state dir,
    /// so these tests loaded anything in the shared, world-writable
    /// `/tmp/rules/<lang>/` -- the #558 leak in another form.
    /// `tests/state_dir_guard.rs` rejects a fixed-path store.
    fn private_store_path(name: &str) -> PathBuf {
        tempfile::tempdir()
            .expect("tempdir for a test feedback store")
            .keep()
            .join(name)
    }

    /// `--model` must reach the daemon. Before this, `ReviewRequest` carried
    /// only file_path/code and the handler always used the daemon's own
    /// configured model, so `--daemon --model X` silently ignored X.
    #[test]
    fn review_request_carries_model_override() {
        let json = r#"{"file_path":"a.rs","code":"fn main() {}","models":["gpt-5.6"]}"#;
        let req: ReviewRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.models, vec!["gpt-5.6".to_owned()]);
    }

    /// Older clients omit the field entirely; it must default rather than
    /// fail to deserialize, so the daemon stays compatible.
    #[test]
    fn review_request_without_models_defaults_empty() {
        let json = r#"{"file_path":"a.rs","code":"fn main() {}"}"#;
        let req: ReviewRequest = serde_json::from_str(json).unwrap();
        assert!(
            req.models.is_empty(),
            "absent models must default, letting the handler fall back to its configured model"
        );
    }
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_state() -> Arc<DaemonState> {
        Arc::new(DaemonState {
            parse_cache: Arc::new(ParseCache::new(10)),
            config: Config {
                base_url: "https://example.com".into(),
                api_key: None,
                model: "test".into(),
                reasoning_effort: None,
            },
            feedback_store: FeedbackStore::new(private_store_path("quorum-http-test.jsonl")),
            llm_reviewer: None,
        })
    }

    #[tokio::test]
    async fn health_endpoint() {
        let app = build_router(test_state());
        let req = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let health: HealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(health.status, "ok");
        assert!(
            health.diff,
            "the daemon advertises that /review takes a diff (#786)"
        );
        assert_eq!(health.max_request_bytes, Some(MAX_REQUEST_BYTES));
    }

    #[tokio::test]
    async fn stats_endpoint() {
        let app = build_router(test_state());
        let req = Request::builder()
            .uri("/stats")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    async fn review_findings(state: &Arc<DaemonState>, body: serde_json::Value) -> Vec<Finding> {
        let req = Request::builder()
            .method("POST")
            .uri("/review")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = build_router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice::<ReviewResponse>(&body)
            .unwrap()
            .findings
    }

    /// The daemon path builds its own PipelineConfig, so the flag has to be
    /// carried in the request or `--daemon --complexity-threshold N` is a
    /// silent no-op.
    #[tokio::test]
    async fn review_endpoint_honours_complexity_threshold() {
        let state = test_state();
        let code = "fn complex(a: bool, b: bool, c: bool, d: bool, e: bool) {\n    if a { return; }\n    if b { return; }\n    if c { return; }\n    if d { return; }\n    if e { return; }\n    for i in 0..10 {\n        if i > 5 { break; }\n        while i < 3 { break; }\n        match i { 0 => {}, 1 => {}, _ => {} }\n    }\n}\n";
        let is_cc = |f: &Finding| f.rule_id.as_deref() == Some("local-ast:complexity");

        let off = review_findings(
            &state,
            serde_json::json!({ "file_path": "cc_off.rs", "code": code }),
        )
        .await;
        assert!(!off.iter().any(is_cc), "off by default: {off:?}");

        let on = review_findings(
            &state,
            serde_json::json!({ "file_path": "cc_on.rs", "code": code, "complexity_threshold": 10 }),
        )
        .await;
        assert!(
            on.iter().any(is_cc),
            "threshold 10 must report CC=11: {on:?}"
        );
    }

    #[tokio::test]
    async fn review_endpoint_rust() {
        let state = test_state();
        let app = build_router(state.clone());

        let body = serde_json::json!({
            "file_path": "test.rs",
            "code": "fn main() { let x = 42; }"
        });

        let req = Request::builder()
            .method("POST")
            .uri("/review")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let review: ReviewResponse = serde_json::from_slice(&body).unwrap();
        assert!(!review.cache_hit, "First request should be a cache miss");

        // Second request should hit cache
        let app2 = build_router(state.clone());
        let body2 = serde_json::json!({
            "file_path": "test.rs",
            "code": "fn main() { let x = 42; }"
        });
        let req2 = Request::builder()
            .method("POST")
            .uri("/review")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body2).unwrap()))
            .unwrap();
        let resp2 = app2.oneshot(req2).await.unwrap();
        let body2 = axum::body::to_bytes(resp2.into_body(), usize::MAX)
            .await
            .unwrap();
        let review2: ReviewResponse = serde_json::from_slice(&body2).unwrap();
        assert!(review2.cache_hit, "Second request should be a cache hit");
    }

    #[tokio::test]
    async fn review_endpoint_python_with_findings() {
        let app = build_router(test_state());
        let body = serde_json::json!({
            "file_path": "app.py",
            "code": "SECRET_KEY = \"my-secret-abc123\"\napp.run(debug=True, host=\"0.0.0.0\")"
        });
        let req = Request::builder()
            .method("POST")
            .uri("/review")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let review: ReviewResponse = serde_json::from_slice(&body).unwrap();
        assert!(
            !review.findings.is_empty(),
            "Should find issues in vulnerable Python"
        );
    }

    /// A git repository holding `a.rs` with `src`, so the diff's paths
    /// resolve against its root. Returns the absolute path the CLI sends.
    fn repo_with(src: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, src).unwrap();
        (dir, path.to_string_lossy().into_owned())
    }

    async fn post_review(
        state: &Arc<DaemonState>,
        body: serde_json::Value,
    ) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method("POST")
            .uri("/review")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = build_router(state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    const DIFF_SRC: &str = "fn a(x: Option<u8>) -> u8 {\n    x.unwrap_or(1)\n}\n\nfn b(y: Option<u8>) -> u8 {\n    y.unwrap()\n}\n";
    const DIFF_A: &str = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@\n fn a(x: Option<u8>) -> u8 {\n-    x.unwrap_or(0)\n+    x.unwrap_or(1)\n }\n";

    /// #786: the daemon reviews against the diff it is sent and says so.
    /// Findings are stamped against it: the `unwrap` in the untouched
    /// function is outside the change (unstamped without a diff, below).
    #[tokio::test]
    async fn review_endpoint_applies_the_diff_and_confirms_it() {
        let (_dir, path) = repo_with(DIFF_SRC);
        let (status, body) = post_review(
            &test_state(),
            serde_json::json!({ "file_path": path, "code": DIFF_SRC, "diff": DIFF_A }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let review: ReviewResponse = serde_json::from_slice(&body).unwrap();
        assert!(
            review.diff_applied,
            "the daemon must confirm it used the diff"
        );
        assert!(
            review.diff_names_file,
            "the daemon must say it matched the file to the diff"
        );
        let unwrap = review
            .findings
            .iter()
            .find(|f| f.line_start == 6)
            .unwrap_or_else(|| panic!("no finding on line 6: {:?}", review.findings));
        assert_eq!(unwrap.in_diff, Some(false));
    }

    /// A path the daemon cannot resolve to the diff's (another mount
    /// namespace, a relative path from another cwd) is reviewed as a file
    /// the diff does not name, and the response says so, so the CLI can
    /// tell that from the file it matched itself.
    #[tokio::test]
    async fn review_endpoint_reports_a_file_it_could_not_match_to_the_diff() {
        let (status, body) = post_review(
            &test_state(),
            serde_json::json!({
                "file_path": "not/on/this/machine/a.rs",
                "code": DIFF_SRC,
                "diff": DIFF_A,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let review: ReviewResponse = serde_json::from_slice(&body).unwrap();
        assert!(review.diff_applied);
        assert!(!review.diff_names_file);
    }

    /// Without a diff there is nothing to confirm.
    #[tokio::test]
    async fn review_endpoint_without_a_diff_does_not_claim_one() {
        let (_dir, path) = repo_with(DIFF_SRC);
        let (status, body) = post_review(
            &test_state(),
            serde_json::json!({ "file_path": path, "code": DIFF_SRC }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let review: ReviewResponse = serde_json::from_slice(&body).unwrap();
        assert!(!review.diff_applied);
        assert!(review.findings.iter().all(|f| f.in_diff.is_none()));
    }

    /// A diff the strict parser rejects is a 400 with the parser's reason,
    /// never a plain-file review.
    #[tokio::test]
    async fn review_endpoint_rejects_a_malformed_diff_with_the_reason() {
        let (_dir, path) = repo_with(DIFF_SRC);
        let bad = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,9 +1,9 @@\n fn a(x: Option<u8>) -> u8 {\n";
        let (status, body) = post_review(
            &test_state(),
            serde_json::json!({ "file_path": path, "code": DIFF_SRC, "diff": bad }),
        )
        .await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("malformed diff"), "{body}");
    }

    /// A `git diff --no-prefix` patch names no file the parser keeps; the
    /// daemon refuses it rather than review the file unscoped.
    #[tokio::test]
    async fn review_endpoint_rejects_an_unprefixed_diff() {
        let (_dir, path) = repo_with(DIFF_SRC);
        let unprefixed = DIFF_A
            .replace(" a/a.rs", " a.rs")
            .replace(" b/a.rs", " a.rs");
        let (status, body) = post_review(
            &test_state(),
            serde_json::json!({ "file_path": path, "code": DIFF_SRC, "diff": unprefixed }),
        )
        .await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("--dst-prefix=b/"), "{body}");
    }

    /// A diff that does not match the file (stale) cannot be redacted
    /// against it, so nothing is reviewed (#787): 422 with the reason.
    #[tokio::test]
    async fn review_endpoint_rejects_a_diff_that_does_not_match_the_file() {
        let (_dir, path) = repo_with(DIFF_SRC);
        let stale = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n fn a(x: Option<u8>) -> u8 {\n-    old()\n+    not_in_the_file()\n";
        let (status, body) = post_review(
            &test_state(),
            serde_json::json!({ "file_path": path, "code": DIFF_SRC, "diff": stale }),
        )
        .await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains("a.rs"), "the reason names the file: {body}");
    }

    #[tokio::test]
    async fn review_endpoint_unsupported_extension() {
        let app = build_router(test_state());
        let body = serde_json::json!({
            "file_path": "file.xyz",
            "code": "some code"
        });
        let req = Request::builder()
            .method("POST")
            .uri("/review")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
