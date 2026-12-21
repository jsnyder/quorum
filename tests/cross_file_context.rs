//! `QUORUM_CROSS_FILE_CONTEXT=1` adds the definitions a file's changed code
//! calls or uses from other files of its project to the hydration block
//! (#927): the axes get them, and `--deep` gets the same block in its first
//! user message. Off by default: unset, empty or `0` leaves every request as
//! it was; any other value is exit 3 before any model call. A file the
//! repository's `.quorum/review.toml` keeps from the model is not searched.
//! The selection itself is tested in `src/hydration.rs`.
mod support;

/// The definition of `checked_total` in `src/b.rs`, as the block shows it.
const B_SIGNATURE: &str = "[src/b.rs:1] pub fn checked_total(xs: &[u32]) -> u32";

/// A git repository whose `src/a.rs` calls `checked_total`, defined in
/// `src/b.rs`; `config` is its `.quorum/review.toml`, if any.
fn project(dir: &std::path::Path, config: Option<&str>) -> std::path::PathBuf {
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    std::fs::write(
        dir.join("src/b.rs"),
        "pub fn checked_total(xs: &[u32]) -> u32 {\n    xs.iter().sum()\n}\n",
    )
    .unwrap();
    if let Some(config) = config {
        std::fs::create_dir_all(dir.join(".quorum")).unwrap();
        std::fs::write(dir.join(".quorum/review.toml"), config).unwrap();
    }
    let a = dir.join("src/a.rs");
    std::fs::write(&a, "fn report() -> u32 {\n    checked_total(&[1, 2])\n}\n").unwrap();
    a
}

fn review(
    env: &[(&str, &str)],
    config: Option<&str>,
) -> (std::process::Output, Vec<serde_json::Value>) {
    review_with(env, config, &[])
}

fn review_with(
    env: &[(&str, &str)],
    config: Option<&str>,
    args: &[&str],
) -> (std::process::Output, Vec<serde_json::Value>) {
    let tmp = tempfile::tempdir().unwrap();
    let file = project(tmp.path(), config);
    let home = tempfile::tempdir().unwrap();
    support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.args(["review", "--json", "--skip-context7"])
            .args(args)
            .arg(&file)
            .output()
            .unwrap()
    })
}

fn bodies(sent: &[serde_json::Value]) -> Vec<String> {
    sent.iter().map(|r| r.to_string()).collect()
}

#[test]
fn with_the_setting_1_every_axis_gets_the_definition_from_the_other_file() {
    let (out, sent) = review(&[("QUORUM_CROSS_FILE_CONTEXT", "1")], None);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!sent.is_empty(), "{stderr}");
    let axes: Vec<String> = bodies(&sent)
        .into_iter()
        .filter(|b| b.contains("checked_total(&[1, 2])"))
        .collect();
    // correctness and security; testing-antipatterns is for test files only.
    assert_eq!(axes.len(), 2, "{stderr}");
    for body in &axes {
        assert!(body.contains(B_SIGNATURE), "{body}");
    }
}

#[test]
fn unset_empty_or_0_adds_nothing() {
    for env in [
        vec![],
        vec![("QUORUM_CROSS_FILE_CONTEXT", "")],
        vec![("QUORUM_CROSS_FILE_CONTEXT", "0")],
    ] {
        let (out, sent) = review(&env, None);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!sent.is_empty(), "{env:?}: {stderr}");
        for body in bodies(&sent) {
            assert!(!body.contains("src/b.rs"), "{env:?}: {body}");
            assert!(!body.contains("hydration_context"), "{env:?}: {body}");
        }
    }
}

#[test]
fn any_other_value_is_exit_3_naming_the_variable_before_any_request() {
    let (out, sent) = review(&[("QUORUM_CROSS_FILE_CONTEXT", "yes")], None);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("QUORUM_CROSS_FILE_CONTEXT=\"yes\""),
        "{stderr}"
    );
    assert!(sent.is_empty(), "{sent:?}");
}

/// The trust boundary: `src/b.rs` is kept from the model, so its code is
/// not pulled into `src/a.rs`'s requests, and the run says so.
#[test]
fn a_file_review_toml_keeps_from_the_model_is_not_pulled_in() {
    let config = "[[scope]]\npaths = [\"src/b.rs\"]\naxes = []\n";
    let (out, sent) = review(&[("QUORUM_CROSS_FILE_CONTEXT", "1")], Some(config));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!sent.is_empty(), "{stderr}");
    for body in bodies(&sent) {
        assert!(!body.contains("src/b.rs"), "{body}");
        assert!(!body.contains("xs.iter().sum()"), "{body}");
    }
    assert!(
        stderr.contains("cross-file context did not search 1 file(s)"),
        "{stderr}"
    );
}

/// Review round 2 on #932: `--axes` bypasses the scopes for the files it
/// reviews, but a file review.toml keeps from the model is still not
/// pulled into another file's requests.
#[test]
fn a_kept_file_stays_out_when_axes_bypass_the_scopes() {
    let config = "[[scope]]\npaths = [\"src/b.rs\"]\naxes = []\n";
    let (out, sent) = review_with(
        &[("QUORUM_CROSS_FILE_CONTEXT", "1")],
        Some(config),
        &["--axes", "correctness"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!sent.is_empty(), "{stderr}");
    for body in bodies(&sent) {
        assert!(!body.contains("src/b.rs"), "{body}");
        assert!(!body.contains("xs.iter().sum()"), "{body}");
    }
    assert!(
        stderr.contains("cross-file context did not search 1 file(s)"),
        "{stderr}"
    );
}

/// `--deep` gets the same block at the top of its first user message, and
/// nothing when the setting is off.
#[test]
fn deep_gets_the_block_in_its_first_user_message_only_when_on() {
    for (env, shown) in [
        (vec![("QUORUM_CROSS_FILE_CONTEXT", "1")], true),
        (vec![], false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let file = project(tmp.path(), None);
        let home = tempfile::tempdir().unwrap();
        let (out, sent) = support::with_cassette(home.path(), "rust_unwrap_finding", |mut cmd| {
            for (k, v) in &env {
                cmd.env(k, v);
            }
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .arg(&file)
                .output()
                .unwrap()
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first_user = sent
            .first()
            .and_then(|r| r["messages"].as_array())
            .and_then(|m| m.iter().find(|m| m["role"] == "user"))
            .and_then(|m| m["content"].as_str())
            .unwrap_or_else(|| panic!("no user message: {stderr}"))
            .to_string();
        assert_eq!(
            first_user.contains(&format!(
                "<hydration_context>\nCalled function signatures:\n- {B_SIGNATURE}\n"
            )),
            shown,
            "{env:?}: {first_user}"
        );
        assert_eq!(
            first_user.contains("<hydration_context>"),
            shown,
            "{first_user}"
        );
    }
}
