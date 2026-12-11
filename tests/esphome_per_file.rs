//! #863: whether a file gets ESPHome docs from Context7 is decided by the
//! file, not the repository. A Home Assistant config repository with an
//! `esphome/` directory used to send the ESPHome library hint (and
//! "esphome" in the question) for every file, so HA package YAML spent about
//! a quarter of its docs budget on ESPHome. A file is ESPHome when its own
//! content has a top-level `esphome:` key (or an `esp32:`/`esp8266:`/
//! `rp2040:` platform key).
//!
//! The wire seam is #843's: a stub Context7 server (`QUORUM_CONTEXT7_BASE_URL`,
//! a dummy key) that records every search, and a recorded model response.

mod support;

use std::path::{Path, PathBuf};

/// A Home Assistant config repository with an ESPHome device beside it:
/// `esphome/device.yaml` is what makes repository-level detection add
/// `esphome`. Returns the repository, the HA package file and the device.
fn ha_repo_with_esphome_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let proj = tempfile::tempdir().unwrap();
    let root = proj.path();
    for d in [".git", "esphome", "packages"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("configuration.yaml"),
        "homeassistant:\n  name: Home\n  packages: !include_dir_named packages\n",
    )
    .unwrap();
    std::fs::write(root.join("automations.yaml"), "[]\n").unwrap();
    let device = root.join("esphome/device.yaml");
    std::fs::write(&device, "esphome:\n  name: d\nesp32:\n  board: esp32dev\n").unwrap();
    let package = root.join("packages/x.yaml");
    std::fs::write(
        &package,
        "automation:\n  - alias: Porch light\n    trigger:\n      - platform: sun\n        event: sunset\n    action:\n      - service: light.turn_on\n        target:\n          entity_id: light.porch\n",
    )
    .unwrap();
    (proj, package, device)
}

/// The `(key, value)` query pairs of every search the stub received.
type Searches = Vec<Vec<(String, String)>>;

/// Review `file` from `cwd` against a stub Context7 that answers every
/// search "no documentation", returning the searches it sent. Fails unless
/// the review ran and sent at least one search.
fn searches_for(cwd: &Path, file: &Path) -> Searches {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let context7 = rt.block_on(async {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(404)
                    .set_body_string(r#"{"error":"no_documentation_found"}"#),
            )
            .mount(&server)
            .await;
        server
    });
    let home = tempfile::tempdir().unwrap();
    let (out, _sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        cmd.current_dir(cwd)
            .args(["review", "--json", "--axes", "correctness"])
            .arg(file)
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
    let searches: Searches = rt.block_on(async {
        context7
            .received_requests()
            .await
            .expect("the stub records requests")
            .iter()
            .map(|r| {
                r.url
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .collect()
    });
    assert!(
        !searches.is_empty(),
        "no Context7 search was sent: {stderr}"
    );
    searches
}

fn mentions_esphome(search: &[(String, String)], key: &str) -> bool {
    search
        .iter()
        .any(|(k, v)| k == key && v.to_ascii_lowercase().contains("esphome"))
}

#[test]
fn an_ha_package_gets_no_esphome_docs_from_an_esphome_dir_beside_it() {
    let (proj, package, _device) = ha_repo_with_esphome_dir();
    let searches = searches_for(proj.path(), &package);
    for s in &searches {
        assert!(!mentions_esphome(s, "library"), "ESPHome hint: {s:?}");
        assert!(
            !mentions_esphome(s, "query"),
            "ESPHome in the question: {s:?}"
        );
    }
}

#[test]
fn an_esphome_device_config_still_gets_esphome_docs() {
    let (proj, _package, device) = ha_repo_with_esphome_dir();
    let searches = searches_for(proj.path(), &device);
    assert!(
        searches.iter().any(|s| mentions_esphome(s, "library")),
        "no ESPHome hint for the device config: {searches:?}"
    );
}

/// Quorum on #866: the file decides both ways. A device config outside
/// `esphome/` and the repository root (here `devices/`) is missed by
/// repository-level detection, but its own `esphome:` key still gets it
/// ESPHome docs.
#[test]
fn an_esphome_config_the_repository_scan_misses_still_gets_esphome_docs() {
    let proj = tempfile::tempdir().unwrap();
    let root = proj.path();
    for d in [".git", "devices"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let device = root.join("devices/device.yaml");
    std::fs::write(&device, "esphome:\n  name: d\nesp32:\n  board: esp32dev\n").unwrap();
    let searches = searches_for(root, &device);
    assert!(
        searches.iter().any(|s| mentions_esphome(s, "library")),
        "no ESPHome hint for a device config outside esphome/: {searches:?}"
    );
}
