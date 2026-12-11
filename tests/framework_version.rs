//! #845: a repository states its framework version in `.quorum/review.toml`
//! (`[project] framework_versions`), or by a `.HA_VERSION` beside it, and the
//! version reaches Context7's `/v3/search` with that framework's library
//! hint. A Home Assistant config repository has no dependency manifest, so
//! before this every HA review got docs for whatever version Context7 ranked
//! first.
//!
//! The wire seam is #843's: a stub Context7 server (`QUORUM_CONTEXT7_BASE_URL`,
//! a dummy key) that records every search, and a recorded model response.

mod support;

use std::path::{Path, PathBuf};

const HA_LIBRARY_ID: &str = "/home-assistant/home-assistant.io";

/// A Home Assistant config repository: no manifest, detected by its
/// `configuration.yaml`, with the given `.quorum/review.toml` and, when
/// given, a `.HA_VERSION`.
fn ha_repo(config: &str, ha_version: Option<&str>) -> (tempfile::TempDir, PathBuf) {
    let proj = tempfile::tempdir().unwrap();
    let root = proj.path();
    for d in [".git", ".quorum"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(root.join(".quorum/review.toml"), config).unwrap();
    std::fs::write(
        root.join("configuration.yaml"),
        "homeassistant:\n  name: Home\nautomation: !include automations.yaml\n",
    )
    .unwrap();
    if let Some(v) = ha_version {
        std::fs::write(root.join(".HA_VERSION"), v).unwrap();
    }
    let file = root.join("automations.yaml");
    std::fs::write(
        &file,
        "- alias: Porch light\n  trigger:\n    - platform: sun\n      event: sunset\n  action:\n    - service: light.turn_on\n      target:\n        entity_id: light.porch\n",
    )
    .unwrap();
    (proj, file)
}

/// The `(key, value)` query pairs of every search the stub received.
type Searches = Vec<Vec<(String, String)>>;

/// Review `file` from `cwd` (an HA repository has no manifest, so the
/// project root is the working directory) against a stub Context7 that
/// answers every search "no documentation", returning the run and the
/// searches it sent.
fn review_with_context7(cwd: &Path, file: &Path) -> (std::process::Output, Searches) {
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
            // A dummy key so searches are sent, to the stub. Its private
            // address is allowed by the cassette's QUORUM_ALLOW_PRIVATE_BASE_URL.
            .env("QUORUM_CONTEXT7_BASE_URL", context7.uri())
            .env("CONTEXT7_API_KEY", "ctx7-dummy-not-a-real-key")
            .output()
            .unwrap()
    });
    let searches = rt.block_on(async {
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
    (out, searches)
}

fn values<'a>(search: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    search
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// Every search the run sent: at least one, each with the HA hint alone.
fn ha_searches(out: &std::process::Output, searches: &Searches) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert!(
        !searches.is_empty(),
        "no Context7 search was sent: {stderr}"
    );
    for s in searches {
        assert_eq!(values(s, "library"), [HA_LIBRARY_ID], "{s:?}");
    }
    stderr
}

#[test]
fn the_configured_ha_version_is_sent_with_the_ha_library_hint() {
    let (proj, file) = ha_repo(
        "[project]\nframework_versions = { home-assistant = \"2026.12\" }\n",
        None,
    );
    let (out, searches) = review_with_context7(proj.path(), &file);
    ha_searches(&out, &searches);
    for s in &searches {
        assert_eq!(values(s, "version"), ["2026.12"], "{s:?}");
    }
}

#[test]
fn no_key_and_no_ha_version_file_sends_no_version() {
    let (proj, file) = ha_repo("[project]\nnotes = [\"HA config\"]\n", None);
    let (out, searches) = review_with_context7(proj.path(), &file);
    ha_searches(&out, &searches);
    for s in &searches {
        assert!(values(s, "version").is_empty(), "{s:?}");
    }
}

#[test]
fn a_tracked_ha_version_file_is_sent_when_the_key_is_unset() {
    let (proj, file) = ha_repo("", Some("2026.12.1\n"));
    let (out, searches) = review_with_context7(proj.path(), &file);
    ha_searches(&out, &searches);
    for s in &searches {
        assert_eq!(values(s, "version"), ["2026.12.1"], "{s:?}");
    }
}

#[test]
fn the_key_wins_over_the_ha_version_file() {
    let (proj, file) = ha_repo(
        "[project]\nframework_versions = { home-assistant = \"2026.11\" }\n",
        Some("2026.12.1\n"),
    );
    let (out, searches) = review_with_context7(proj.path(), &file);
    ha_searches(&out, &searches);
    for s in &searches {
        assert_eq!(values(s, "version"), ["2026.11"], "{s:?}");
    }
}

/// A framework quorum does not detect is a typo, not a no-op: exit 3 naming
/// it, before any search (or model call) is made.
#[test]
fn an_unknown_framework_name_is_a_tool_error_before_any_search() {
    let (proj, file) = ha_repo(
        "[project]\nframework_versions = { home-assistent = \"2026.12\" }\n",
        None,
    );
    let (out, searches) = review_with_context7(proj.path(), &file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("home-assistent"), "{stderr}");
    assert!(
        stderr.contains("home-assistant"),
        "names the known ones: {stderr}"
    );
    assert!(searches.is_empty(), "searched before failing: {searches:?}");
}

#[test]
fn a_value_that_is_not_a_version_is_a_tool_error() {
    for bad in ["latest", "", "^2026.12", "2026.12; rm -rf /"] {
        let (proj, file) = ha_repo(
            &format!("[project]\nframework_versions = {{ home-assistant = {bad:?} }}\n"),
            None,
        );
        let (out, searches) = review_with_context7(proj.path(), &file);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{bad:?}: {stderr}");
        assert!(
            stderr.contains("framework_versions") && stderr.contains("is not a version"),
            "{bad:?}: {stderr}"
        );
        assert!(searches.is_empty(), "{bad:?}: searched before failing");
    }
}

#[test]
fn an_ha_version_file_that_is_not_a_version_is_a_tool_error() {
    let (proj, file) = ha_repo("", Some("not a version\n"));
    let (out, searches) = review_with_context7(proj.path(), &file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(".HA_VERSION") && stderr.contains("is not a version"),
        "{stderr}"
    );
    assert!(searches.is_empty(), "searched before failing");
}

/// The repository is untrusted on a fork PR: a `.HA_VERSION` symlink (here
/// to a real file holding a valid version, so only the type check can
/// refuse it) is never followed, so it cannot point at `/dev/zero`.
#[cfg(unix)]
#[test]
fn an_ha_version_symlink_is_refused_without_being_read() {
    let (proj, file) = ha_repo("", None);
    let target = proj.path().join("version-target");
    std::fs::write(&target, "2026.12.1\n").unwrap();
    std::os::unix::fs::symlink(&target, proj.path().join(".HA_VERSION")).unwrap();
    let (out, searches) = review_with_context7(proj.path(), &file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("not a regular file"), "{stderr}");
    assert!(searches.is_empty(), "searched before failing");
}

/// Codex on #859: a plain HA config repository has a `.HA_VERSION` and no
/// `.quorum/` at all. Its version is found on its own, not only beside a
/// `review.toml`.
#[test]
fn a_ha_version_file_is_sent_without_any_review_config() {
    let (proj, file) = ha_repo("", Some("2026.12.1\n"));
    std::fs::remove_dir_all(proj.path().join(".quorum")).unwrap();
    let (out, searches) = review_with_context7(proj.path(), &file);
    ha_searches(&out, &searches);
    for s in &searches {
        assert_eq!(values(s, "version"), ["2026.12.1"], "{s:?}");
    }
}

/// The walk for `.HA_VERSION` stops at the file's repository: one in a
/// directory above the checkout is not this repository's.
#[test]
fn a_ha_version_file_above_the_repository_is_not_read() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::write(outer.path().join(".HA_VERSION"), "2026.12.1\n").unwrap();
    let repo = outer.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        repo.join("configuration.yaml"),
        "homeassistant:\n  name: Home\n",
    )
    .unwrap();
    let file = repo.join("automations.yaml");
    std::fs::write(
        &file,
        "- alias: Porch light\n  trigger:\n    - platform: sun\n",
    )
    .unwrap();
    let (out, searches) = review_with_context7(&repo, &file);
    ha_searches(&out, &searches);
    for s in &searches {
        assert!(values(s, "version").is_empty(), "{s:?}");
    }
}

/// A file longer than the cap is refused, not truncated into a version: a
/// valid version followed by padding past 64 bytes is not a version file.
#[test]
fn an_ha_version_file_over_the_cap_is_a_tool_error() {
    let padded = format!("2026.12{}x\n", " ".repeat(70));
    let (proj, file) = ha_repo("", Some(&padded));
    let (out, searches) = review_with_context7(proj.path(), &file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("over 64 bytes"), "{stderr}");
    assert!(searches.is_empty(), "searched before failing");
}
