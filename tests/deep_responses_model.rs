//! #909: `--deep` calls tools over the Responses API when the model or the
//! provider takes them nowhere else. A Responses-only model (the codex models)
//! takes that route on any host, so these tests reach it through the local
//! mock; that api.openai.com takes it too is unit-tested in `llm_client`.
mod support;

use serde_json::{Value, json};

const RESPONSES_ONLY_MODEL: &str = "gpt-5.3-codex";

/// One file reviewed with `--deep`: a tool call, then the candidates and the
/// verify turns, all answered in the Responses API's shape.
fn review(extra: &[&str]) -> (std::process::Output, Vec<Value>) {
    let tmp = tempfile::tempdir().unwrap();
    // The project root, which is what the agent's tools may read.
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    let file = tmp.path().join("subject.rs");
    let code = "fn f(text: &str) -> i32 {\n    text.parse().unwrap()\n}\n";
    std::fs::write(&file, code).unwrap();
    std::fs::write(tmp.path().join("other.rs"), "fn other() {}\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    support::with_cassette_after_tool_calls(
        home.path(),
        "deep_responses_tool_call",
        "deep_responses_candidates",
        |mut cmd| {
            cmd.args([
                "review",
                "--deep",
                "--json",
                "--model",
                RESPONSES_ONLY_MODEL,
            ])
            .args(extra)
            .arg(&file)
            .output()
            .unwrap()
        },
    )
}

#[test]
fn deep_reviews_with_a_model_only_the_responses_api_serves() {
    let (out, sent) = review(&["--reasoning-effort", "medium"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // 2: the review finished, and its one finding is critical.
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stdout.contains("unwrap() on a fallible parse"), "{stdout}");

    assert!(
        sent.len() >= 3,
        "tool call, candidates, verify: {}",
        sent.len()
    );
    for body in &sent {
        assert!(body.get("messages").is_none(), "a chat request: {body}");
        assert_eq!(body["reasoning"], json!({"effort": "medium"}));
        assert_eq!(body["store"], json!(false));
    }
    let last = sent.last().unwrap();
    assert!(last.get("tools").is_none(), "an empty tool list: {last}");
    let tool = &sent[0]["tools"][0];
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["strict"], json!(false));
    assert!(
        tool["name"].is_string() && tool["parameters"].is_object(),
        "{tool}"
    );
}

/// What the model sent with its tool call goes back unchanged and in order,
/// then the result. The encrypted reasoning holds a key-shaped run, which
/// redaction must leave alone: the provider refuses an altered one.
#[test]
fn a_tool_calling_turn_is_replayed_as_the_model_sent_it() {
    let (_, sent) = review(&[]);
    let fixture = include_str!("fixtures/llm/deep_responses_tool_call.json");
    let answer: Value = serde_json::from_str(fixture).unwrap();
    let answered = answer["output"].as_array().unwrap();

    let input = sent[1]["input"].as_array().unwrap();
    let at = input.iter().position(|i| i["type"] == "reasoning").unwrap();
    assert_eq!(&input[at..at + answered.len()], &answered[..]);
    let result = &input[at + answered.len()];
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], "call_1");
    assert!(
        result["output"].as_str().unwrap().contains("fn other()"),
        "{result}"
    );
}
