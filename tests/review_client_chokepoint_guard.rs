//! The reviewer client is built in one place, `llm_client::review_client`,
//! which resolves the reasoning effort (`--reasoning-effort`, else
//! `QUORUM_REASONING_EFFORT`, else the model's default) and the proxy-cache bypass
//! (`--no-cache` or `QUORUM_BYPASS_PROXY_CACHE`). The daemon and the MCP
//! server each called `OpenAiClient::new` themselves and sent no effort at
//! all, and the MCP server never read the bypass variable.
//!
//! A substring scan, line by line, skipping `//` comment lines as the other
//! guards do, so prose about the rule does not trip it. A string literal
//! that quotes the constructor still does: a tripwire errs toward a false
//! positive. It does not see a renamed import (`use OpenAiClient as C`),
//! nor a builder call that overrides the effort or bypass after
//! `review_client`. The wire tests in `tests/reasoning_effort.rs` and
//! `tests/bypass_proxy_cache.rs` cover those per entry point.
//! This fails when any file under `src/` other than `src/llm_client.rs`
//! constructs the client directly again.

use std::path::Path;

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn openai_client_is_constructed_only_in_llm_client() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut offenders: Vec<String> = Vec::new();
    for p in files.iter().filter(|p| !p.ends_with("llm_client.rs")) {
        let text = std::fs::read_to_string(p).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if line.contains("OpenAiClient::new(")
                || line.contains("OpenAiClient::new_with_policy(")
            {
                offenders.push(format!("{}:{}", p.display(), i + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "build the reviewer client with llm_client::review_client, not OpenAiClient::new: {offenders:?}"
    );
}
