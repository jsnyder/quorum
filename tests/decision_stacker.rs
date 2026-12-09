//! #748 slice 3: `quorum calibrate --decision-model` asks a (mock) decision
//! model about a recent sample, with evidence, and stores a fitted stacker.
mod support;

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A prompt-v2 response: the `real` probability and the `act` score (0..4).
fn answers(real: f64, act: f64) -> serde_json::Value {
    serde_json::json!({"answers": [
        {"name": "real", "type": "predicate", "probability": real},
        {"name": "act", "type": "score", "score": act},
    ]})
}

fn row(title: &str, file: &str, cat: &str, verdict: &str, model: Option<&str>, ts: &str) -> String {
    serde_json::json!({"file_path": file, "finding_title": title, "finding_category": cat,
        "verdict": verdict, "reason": "r", "model": model, "timestamp": ts, "provenance": "human"})
    .to_string()
        + "\n"
}

/// 600 older rows (the base P(real) model) and 400 recent ones (the sample).
fn write_fit_corpus(dir: &std::path::Path) {
    // 600 older rows (the base P(real) model) and 400 recent ones (the sample).
    // P(real) cannot tell the recent LLM findings apart: same title, file,
    // category, model. The mock decision model can, from the title suffix.
    let mut rows = String::new();
    for k in 0..300 {
        let ts = format!("2026-10-{:02}T00:00:00Z", k % 28 + 1);
        rows += &row(
            "noisy-rule: flagged",
            "src/a.py",
            "maintainability",
            if k % 10 == 0 { "tp" } else { "fp" },
            None,
            &ts,
        );
        rows += &row(
            "Unchecked index",
            "src/b.rs",
            "correctness",
            if k % 10 == 0 { "fp" } else { "tp" },
            Some("m"),
            &ts,
        );
    }
    for k in 0..400 {
        let ts = format!("2026-11-{:02}T{:02}:00:00Z", k % 28 + 1, k % 24);
        let real = k % 2 == 0;
        let title = if real {
            "Bug: real one"
        } else {
            "Bug: bogus one"
        };
        rows += &row(
            title,
            "src/c.rs",
            "correctness",
            if real { "tp" } else { "fp" },
            Some("m"),
            &ts,
        );
    }
    std::fs::write(dir.join("feedback.jsonl"), rows).unwrap();
    std::fs::write(dir.join("calibrator_traces.jsonl"), "").unwrap();
}

#[test]
fn calibrate_fits_and_stores_a_decision_stacker() {
    let dir = tempfile::tempdir().unwrap();
    write_fit_corpus(dir.path());

    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .and(body_string_contains("bogus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answers(0.1, 0.4)))
            .with_priority(1)
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answers(0.9, 3.6)))
            .with_priority(2)
            .mount(&s)
            .await;
        s
    });
    let out = support::quorum_with_quorum_home(dir.path())
        .env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-mock-not-a-real-key")
        .args(["calibrate", "--decision-model", "luna-test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");

    let reqs = rt.block_on(server.received_requests()).unwrap();
    assert_eq!(reqs.len(), 400, "one call per sampled verdict");
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let input = body["input"].as_str().unwrap();
    let evidence: serde_json::Value =
        serde_json::from_str(&input[input.find('{').unwrap()..]).unwrap();
    assert_eq!(
        evidence["history"]["group"], "llm findings in category 'correctness'",
        "{input}"
    );
    assert!(
        !evidence["similar_earlier_findings"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{input}"
    );
    assert_eq!(body["questions"][0]["name"], "real");
    assert_eq!(body["questions"][1]["name"], "act");
    assert!(
        stderr.contains("Decision stacker (luna-test, prompt v2): fitted on 400 fixed/rejected verdicts (0 calls failed, 0 refused)"),
        "{stderr}"
    );

    let text = std::fs::read_to_string(dir.path().join("calibrator_model.toml")).unwrap();
    let model: toml::Value = toml::from_str(&text).unwrap();
    let st = &model["real_score"]["decision"];
    assert_eq!(st["model"].as_str(), Some("luna-test"), "{text}");
    assert!(
        st["w_dec_real"].as_float().unwrap() + st["w_dec_act"].as_float().unwrap() > 0.5,
        "decision score not trusted: {text}"
    );
}

const MODEL_WITH_STACKER: &str = r#"word_lor = {}
family_fp_rate = {}
language_fp_rate = {}
[meta]
computed_at = "2026-12-09"
feedback_count = 1
global_fp_rate = 0.2
[weights]
score = 0.5
word_lor = 1.0
family_fp_inv = 1.0
language_fp_inv = 0.5
[real_score]
computed_at = "2026-12-09"
n_samples = 1000
n_false = 300
intercept = 3.0
threshold = 0.5
[real_score.weights]
[real_score.decision]
model = "luna-test"
n_samples = 400
prompt_version = 2
w_real = 1.0
w_dec_real = 1.0
w_dec_act = 0.0
intercept = 0.0
threshold = 0.5
"#;

/// Review time: the decision model's answer decides through the stacker,
/// and an endpoint failure fails the review (fail fast).
fn axes_unwrap_findings(decision_status: u16) -> usize {
    let (n, calls) = review_with(decision_status, RUST_SUBJECT, &|_, cmd| {
        cmd.args(["--axes", "correctness"]);
    });
    assert!(calls > 0, "the decision model was never asked");
    n
}

/// Runs the review; returns (matching findings, /decisions calls made).
/// `setup` gets the subject's directory and the command before it runs.
const RUST_SUBJECT: (&str, &str) = (
    "subject.rs",
    "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
);

fn review_with(
    decision_status: u16,
    subject_file: (&str, &str),
    setup: &dyn Fn(&std::path::Path, &mut assert_cmd::Command),
) -> (usize, usize) {
    let (n, calls, stderr, code) = review_full(
        decision_status,
        answers(0.01, 0.0),
        MODEL_WITH_STACKER,
        subject_file,
        setup,
    );
    if decision_status != 200 {
        // Fail fast: a deployed stacker whose calls fail fails the review,
        // with the provider's reason and the way out (no silent fallback).
        assert_eq!(code, Some(3), "{stderr}");
        assert!(stderr.contains("Decision API Error (404)"), "{stderr}");
        assert!(stderr.contains("[real_score.decision]"), "{stderr}");
        return (0, calls);
    }
    assert!(matches!(code, Some(0..=2)), "{stderr}");
    // Files left with no findings are omitted from the JSON; the summary
    // line proves the review ran.
    assert!(stderr.contains("Reviewed 1 file(s)"), "{stderr}");
    (n, calls)
}

/// Runs the review against a mock that answers `/decisions` with `body`
/// (status `decision_status`), with `model_toml` as the calibrator model.
/// Returns (matching findings, /decisions calls, stderr).
fn review_full(
    decision_status: u16,
    body: serde_json::Value,
    model_toml: &str,
    subject_file: (&str, &str),
    setup: &dyn Fn(&std::path::Path, &mut assert_cmd::Command),
) -> (usize, usize, String, Option<i32>) {
    let tmp = tempfile::tempdir().unwrap();
    let subject = tmp.path().join(subject_file.0);
    std::fs::write(&subject, subject_file.1).unwrap();
    let home = tempfile::tempdir().unwrap();
    let q = home.path().join(".quorum");
    std::fs::create_dir_all(&q).unwrap();
    std::fs::write(q.join("calibrator_model.toml"), model_toml).unwrap();
    // Calibration runs only with some feedback present.
    std::fs::write(
        q.join("feedback.jsonl"),
        row(
            "Unrelated",
            "x.py",
            "performance",
            "tp",
            None,
            "2026-11-01T00:00:00Z",
        ),
    )
    .unwrap();

    let chat: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/llm/rust_unwrap_finding.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(chat))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(ResponseTemplate::new(decision_status).set_body_json(body.clone()))
            .mount(&s)
            .await;
        s
    });
    let mut cmd = support::quorum(home.path());
    cmd.env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-mock-not-a-real-key")
        .args(["review", "--json", "--skip-context7"]);
    setup(tmp.path(), &mut cmd);
    let out = cmd.arg(&subject).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let calls = rt
        .block_on(server.received_requests())
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/decisions")
        .count();
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} {stderr}"));
    let n = v
        .as_array()
        .unwrap_or_else(|| panic!("expected per-file array: {stdout}"))
        .iter()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["title"] == "unwrap() on a fallible parse can panic")
        .count();
    (n, calls, stderr.into_owned(), out.status.code())
}

#[test]
fn decision_model_answer_decides_at_review_time() {
    assert_eq!(
        axes_unwrap_findings(200),
        0,
        "a 0.01 decision should dispute it"
    );
}

#[test]
fn failed_decision_call_fails_the_review() {
    // review_with asserts exit 3 and the error text for a non-200 status.
    let (_, calls) = review_with(404, RUST_SUBJECT, &|_, cmd| {
        cmd.args(["--axes", "correctness"]);
    });
    assert!(calls > 0, "the decision model was never asked");
}

/// A file the repository keeps from the model is not sent to the decision
/// model either (#632 invariant; codex on #751).
#[test]
fn scoped_out_file_makes_no_decision_calls() {
    // A Python file: its local `open()` finding is `reliability`, not
    // security, so only the scope exclusion keeps it from /decisions.
    let python = ("subject.py", "def f(p):\n    return open(p).read()\n");
    let (_, calls) = review_with(200, python, &|dir, _| {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join(".quorum")).unwrap();
        std::fs::write(
            dir.join(".quorum/review.toml"),
            "[[scope]]\npaths = [\"subject.py\"]\naxes = []\n",
        )
        .unwrap();
    });
    assert_eq!(calls, 0, "excluded file reached /decisions");
    // Control: the same file without the scope rule does reach /decisions.
    let (_, calls) = review_with(200, python, &|_, _| {});
    assert!(
        calls > 0,
        "control made no decision call; the test proves nothing"
    );
}

/// QUORUM_DISABLE_CALIBRATOR bypasses calibration, so no paid decision
/// calls either (CodeRabbit on #751).
#[test]
fn disabled_calibrator_makes_no_decision_calls() {
    let (_, calls) = review_with(200, RUST_SUBJECT, &|_, cmd| {
        cmd.env("QUORUM_DISABLE_CALIBRATOR", "1")
            .args(["--axes", "correctness"]);
    });
    assert_eq!(calls, 0, "decision calls made with the calibrator disabled");
}

/// An endpoint that fails every call is reported as such, not as "needs
/// more history" (quorum CI and CodeRabbit on #751).
#[test]
fn calibrate_reports_failed_decision_calls() {
    let dir = tempfile::tempdir().unwrap();
    write_fit_corpus(dir.path());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!(
                {"error": {"message": "The model `luna-test` does not exist or you do not have access to it."}}
            )))
            .mount(&s)
            .await;
        s
    });
    let out = support::quorum_with_quorum_home(dir.path())
        .env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-mock-not-a-real-key")
        .args(["calibrate", "--decision-model", "luna-test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("400 of 400 /decisions calls failed"),
        "{stderr}"
    );
    // The provider's reason reaches the operator (the model name or access).
    assert!(
        stderr.contains("404") && stderr.contains("does not exist"),
        "{stderr}"
    );
}

/// A sample too small to fit makes no paid calls (codex on #751).
#[test]
fn undersized_sample_makes_no_decision_calls() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = String::new();
    for k in 0..300 {
        let ts = format!("2026-10-{:02}T00:00:00Z", k % 28 + 1);
        rows += &row(
            "Unchecked index",
            "src/b.rs",
            "correctness",
            "tp",
            Some("m"),
            &ts,
        );
    }
    // codex's example: 300 older tp, 10 fp, then 30 alternating tp/fp pairs.
    // A valid base corpus remains, but the half-class cap leaves a 40-row sample.
    for k in 0..10 {
        let ts = format!("2026-10-29T{k:02}:00:00Z");
        rows += &row(
            "noisy-rule: x",
            "src/a.py",
            "maintainability",
            "fp",
            None,
            &ts,
        );
    }
    for k in 0..30 {
        let ts = format!("2026-11-{:02}T00:00:00Z", k % 28 + 1);
        rows += &row(
            "Unchecked index",
            "src/b.rs",
            "correctness",
            "tp",
            Some("m"),
            &ts,
        );
        rows += &row(
            "noisy-rule: x",
            "src/a.py",
            "maintainability",
            "fp",
            None,
            &ts,
        );
    }
    std::fs::write(dir.path().join("feedback.jsonl"), rows).unwrap();
    std::fs::write(dir.path().join("calibrator_traces.jsonl"), "").unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"answers": [{"probability": 0.5}]})),
            )
            .mount(&s)
            .await;
        s
    });
    let out = support::quorum_with_quorum_home(dir.path())
        .env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-mock-not-a-real-key")
        .args(["calibrate", "--decision-model", "luna-test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("Decision stacker (luna-test): not fitted"),
        "{stderr}"
    );
    assert_eq!(
        rt.block_on(server.received_requests()).unwrap().len(),
        0,
        "paid for a fit that cannot succeed"
    );
}

/// A model file whose stacker was fitted for prompt v1 is refused with a
/// "refit" error, not silently applied to v2 answers.
#[test]
fn v1_stacker_fails_the_review_with_refit() {
    let v1 = MODEL_WITH_STACKER
        .replace("prompt_version = 2\n", "")
        .replace("w_dec_real", "w_decision");
    let (_, calls, stderr, code) =
        review_full(200, answers(0.9, 3.0), &v1, RUST_SUBJECT, &|_, cmd| {
            cmd.args(["--axes", "correctness"]);
        });
    assert_eq!(code, Some(3), "{stderr}");
    assert_eq!(calls, 0, "asked the decision model with a stale stacker");
    assert!(
        stderr.contains("fitted for prompt v1") && stderr.contains("refit"),
        "{stderr}"
    );
}

/// A refusal is a valid answer: the finding is scored by P(real) and the
/// run says so (announced, not hidden).
#[test]
fn refusal_leaves_the_finding_to_p_real_and_is_announced() {
    let refused = serde_json::json!({"answers": [
        {"name": "real", "type": "refusal"}, {"name": "act", "type": "refusal"},
    ]});
    let (n, calls, stderr, code) =
        review_full(200, refused, MODEL_WITH_STACKER, RUST_SUBJECT, &|_, cmd| {
            cmd.args(["--axes", "correctness"]);
        });
    assert!(matches!(code, Some(0..=2)), "{stderr}");
    assert!(calls > 0);
    assert_eq!(n, 1, "P(real) = sigmoid(3) keeps it");
    assert!(
        stderr.contains("declined to judge 1 finding(s)"),
        "{stderr}"
    );
}

/// A fit where every call is refused says so (exit 3), not "needs more
/// history" (CodeRabbit on #755).
#[test]
fn calibrate_reports_refusals_when_no_stacker_fits() {
    let dir = tempfile::tempdir().unwrap();
    write_fit_corpus(dir.path());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"answers": [
                    {"name": "real", "type": "refusal"}, {"name": "act", "type": "refusal"},
                ]})),
            )
            .mount(&s)
            .await;
        s
    });
    let out = support::quorum_with_quorum_home(dir.path())
        .env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-mock-not-a-real-key")
        .args(["calibrate", "--decision-model", "luna-test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("refused 400 of 400"), "{stderr}");
}

/// Failures are reported ahead of refusals: one refusal must not hide
/// 399 endpoint errors behind "try another model" (codex on #755).
#[test]
fn calibrate_reports_failures_before_refusals() {
    let dir = tempfile::tempdir().unwrap();
    write_fit_corpus(dir.path());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"answers": [
                    {"name": "real", "type": "refusal"}, {"name": "act", "type": "refusal"},
                ]})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/decisions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("rate limited by upstream"))
            .with_priority(2)
            .mount(&s)
            .await;
        s
    });
    let out = support::quorum_with_quorum_home(dir.path())
        .env("QUORUM_BASE_URL", server.uri())
        .env("QUORUM_ALLOW_PRIVATE_BASE_URL", "1")
        .env("QUORUM_API_KEY", "sk-mock-not-a-real-key")
        .args(["calibrate", "--decision-model", "luna-test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("399 of 400 /decisions calls failed (1 refused)"),
        "{stderr}"
    );
    assert!(stderr.contains("rate limited by upstream"), "{stderr}");
}
