//! #864: Context7's `library` parameter is a hint, not a filter, so an
//! answer to a Home Assistant search carries sections from other libraries
//! (integration-developer docs, ESPHome, `/components/web_server`). Only
//! sections from the libraries the file asked for reach the prompt: Home
//! Assistant's pinned id and its `/websites/` mirror. The dropped sections
//! are counted, and `quorum stats` shows the count.
//!
//! The wire seam is #843's: a stub Context7 server (`QUORUM_CONTEXT7_BASE_URL`,
//! a dummy key) and a recorded model response, whose captured request bodies
//! are what the model was sent.

mod support;

/// One info section of a `/v3/search` JSON answer from `library`, with
/// `marker` in its text.
fn section(rank: u32, library: &str, marker: &str) -> serde_json::Value {
    serde_json::json!({
        "breadcrumb": format!("Docs > {marker}"),
        "content": format!("{marker} is documented here."),
        "contentTokens": 10,
        "libraryId": library,
        "rank": rank,
    })
}

#[test]
fn only_sections_from_the_requested_libraries_reach_the_prompt() {
    let proj = tempfile::tempdir().unwrap();
    let root = proj.path();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(
        root.join("configuration.yaml"),
        "homeassistant:\n  name: Home\nautomation: !include automations.yaml\n",
    )
    .unwrap();
    let file = root.join("automations.yaml");
    std::fs::write(
        &file,
        "- alias: Porch light\n  trigger:\n    - platform: sun\n      event: sunset\n  action:\n    - service: light.turn_on\n      target:\n        entity_id: light.porch\n",
    )
    .unwrap();

    let answer = serde_json::json!({
        "codeSnippets": [],
        "infoSnippets": [
            section(1, "/home-assistant/developers.home-assistant", "DEVELOPER-DOCS-SECTION"),
            section(2, "/home-assistant/home-assistant.io", "PINNED-HA-SECTION"),
            section(3, "/esphome/esphome.io", "ESPHOME-SECTION"),
            section(4, "/websites/home-assistant_io", "MIRROR-HA-SECTION"),
            section(5, "/components/web_server", "WEB-SERVER-SECTION"),
        ],
    })
    .to_string();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let context7 = rt.block_on(async {
        let server = wiremock::MockServer::start().await;
        // Only searches get the answer, so `searches` below counts searches.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(r"/v3/search$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(answer))
            .mount(&server)
            .await;
        server
    });

    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.current_dir(root)
            .args(["review", "--json", "--axes", "correctness"])
            .arg(&file)
            .env("QUORUM_CONTEXT7_BASE_URL", context7.uri())
            .env("CONTEXT7_API_KEY", "ctx7-dummy-not-a-real-key")
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    let requests = rt.block_on(async { context7.received_requests().await.unwrap() });
    let searches = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/v3/search"))
        .count();
    assert!(searches > 0, "no Context7 search was sent: {stderr}");
    assert!(!sent.is_empty(), "no model request was sent: {stderr}");

    let prompts = serde_json::Value::Array(sent).to_string();
    for kept in ["PINNED-HA-SECTION", "MIRROR-HA-SECTION"] {
        assert!(prompts.contains(kept), "{kept} missing from the prompt");
    }
    for dropped in [
        "DEVELOPER-DOCS-SECTION",
        "ESPHOME-SECTION",
        "WEB-SERVER-SECTION",
    ] {
        assert!(
            !prompts.contains(dropped),
            "{dropped} from another library reached the prompt"
        );
    }

    // Three sections dropped per search, counted in telemetry and shown by
    // `quorum stats`.
    let stats = support::quorum(home.path()).arg("stats").output().unwrap();
    let text = String::from_utf8_lossy(&stats.stdout);
    assert!(
        text.contains(&format!(
            "Sections from other libraries dropped: {}",
            3 * searches
        )),
        "the dropped sections are not in `quorum stats`:\n{text}"
    );
}
