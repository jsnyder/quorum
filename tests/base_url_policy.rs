//! #977: one policy decides which base URLs are allowed
//! (`llm_client::validate_base_url`). `Config` had a second, older check that
//! refused every `http://` address but loopback, so the documented LAN setup
//! failed before the policy that allows it was asked.
//!
//! No request is made: the repository keeps the one file from the model, and
//! the client, which applies the policy, is built all the same.
mod support;

fn review(base_url: &str, vars: &[(&str, &str)]) -> (Option<i32>, String) {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    std::fs::create_dir(repo.path().join(".quorum")).unwrap();
    std::fs::write(
        repo.path().join(".quorum/review.toml"),
        "[[scope]]\npaths = [\"**\"]\naxes = []\n",
    )
    .unwrap();
    let file = repo.path().join("a.rs");
    std::fs::write(&file, "pub fn one() -> i32 {\n    1\n}\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = support::quorum_std(home.path())
        .args(["review", "--skip-context7"])
        .arg(&file)
        .env("QUORUM_API_KEY", "not-a-real-key")
        .env("QUORUM_BASE_URL", base_url)
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const PRIVATE: (&str, &str) = ("QUORUM_ALLOW_PRIVATE_BASE_URL", "1");

#[test]
fn an_http_lan_address_is_allowed_when_private_addresses_are() {
    for url in ["http://192.168.1.10:4000/v1", "http://[::1]:4000/v1"] {
        let (code, stderr) = review(url, &[PRIVATE]);
        assert_eq!(code, Some(0), "{url}: {stderr}");
    }
}

#[test]
fn an_http_lan_address_is_refused_by_default_and_the_error_names_the_switch() {
    let (code, stderr) = review("http://192.168.1.10:4000/v1", &[]);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(
        stderr.contains("QUORUM_ALLOW_PRIVATE_BASE_URL=1"),
        "{stderr}"
    );
}

/// #167: allowing private addresses does not allow plaintext to public ones.
#[test]
fn http_to_a_public_host_is_refused_with_private_addresses_allowed() {
    let (code, stderr) = review("http://api.openai.com/v1", &[PRIVATE]);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("plaintext http://"), "{stderr}");
}

#[test]
fn the_unsafe_switch_turns_the_checks_off() {
    let (code, stderr) = review(
        "http://api.openai.com/v1",
        &[("QUORUM_UNSAFE_BASE_URL", "1")],
    );
    assert_eq!(code, Some(0), "{stderr}");
}
