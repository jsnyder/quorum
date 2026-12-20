//! `QUORUM_DEEP_FIND_DEFINITION=1` offers `--deep` the `find_definition`
//! tool (#917). Off by default: unset, empty or `0` leaves every request as
//! it was; any other value is exit 3 before any model call. The tool itself
//! is tested in `src/tools.rs` and the index in `src/symbol_index.rs`; these
//! pin the wiring through the binary.
//!
//! `deep_find_definition` is hand-written (a tool-call turn in the
//! chat-completions shape, like `deep_tool_calls_excluded_file`): one call,
//! `find_definition` of `checked_total`. Once the tool result is in the
//! request the mock answers `[]`.
mod support;

/// A project whose `src/a.rs` calls `checked_total`, defined in `src/b.rs`
/// and again in `aaa/old.rs`, which sorts first by path but is further from
/// the reviewed file.
fn project(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    std::fs::write(
        dir.join("src/b.rs"),
        "pub fn checked_total(xs: &[u32]) -> u32 {\n    xs.iter().sum()\n}\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("aaa")).unwrap();
    std::fs::write(
        dir.join("aaa/old.rs"),
        "pub fn checked_total(xs: &[u32]) -> u32 {\n    0\n}\n",
    )
    .unwrap();
    let a = dir.join("src/a.rs");
    std::fs::write(&a, "fn report() -> u32 {\n    checked_total(&[1, 2])\n}\n").unwrap();
    a
}

fn deep_review(env: &[(&str, &str)]) -> (std::process::Output, Vec<serde_json::Value>) {
    let tmp = tempfile::tempdir().unwrap();
    let file = project(tmp.path());
    let home = tempfile::tempdir().unwrap();
    support::with_cassette_after_tool_calls(
        home.path(),
        "deep_find_definition",
        "judge_empty_verdicts",
        |mut cmd| {
            for (k, v) in env {
                cmd.env(k, v);
            }
            cmd.args(["review", "--json", "--skip-context7", "--deep"])
                .arg(&file)
                .output()
                .unwrap()
        },
    )
}

fn tool_names(req: &serde_json::Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect()
}

fn tool_results(sent: &[serde_json::Value]) -> String {
    sent.iter()
        .flat_map(|req| req["messages"].as_array().into_iter().flatten())
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn with_the_setting_1_the_tool_is_offered_and_returns_the_definition() {
    let (out, sent) = deep_review(&[("QUORUM_DEEP_FIND_DEFINITION", "1")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        tool_names(&sent[0]),
        ["read_file", "grep", "list_files", "find_definition"]
    );
    let results = tool_results(&sent);
    assert!(
        // The tool output wrapper escapes `&` and `>` in the signature line.
        results.contains("== src/b.rs:1-3 [function]\n   1 | pub fn checked_total(")
            && results.contains("   2 |     xs.iter().sum()\n   3 | }"),
        "{results}"
    );
    // Nearest the reviewed file first: the run passes it to the tool.
    let near = results.find("== src/b.rs").expect(&results);
    let far = results.find("== aaa/old.rs").expect(&results);
    assert!(near < far, "{results}");
}

/// Off is the default, and `0` and empty are off: the tool is not offered,
/// and a call to it is refused as an unknown tool, so nothing is read.
#[test]
fn unset_empty_or_0_leaves_the_tool_out() {
    for env in [
        vec![],
        vec![("QUORUM_DEEP_FIND_DEFINITION", "")],
        vec![("QUORUM_DEEP_FIND_DEFINITION", "0")],
    ] {
        let (out, sent) = deep_review(&env);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{env:?}: {stderr}");
        assert_eq!(
            tool_names(&sent[0]),
            ["read_file", "grep", "list_files"],
            "{env:?}"
        );
        let results = tool_results(&sent);
        assert!(
            results.contains("Error: Unknown tool: find_definition"),
            "{env:?}: {results}"
        );
        assert!(!results.contains("xs.iter().sum()"), "{env:?}: {results}");
    }
}

#[test]
fn any_other_value_is_exit_3_before_any_model_call() {
    let (out, sent) = deep_review(&[("QUORUM_DEEP_FIND_DEFINITION", "yes")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("QUORUM_DEEP_FIND_DEFINITION=\"yes\""),
        "{stderr}"
    );
    assert!(sent.is_empty(), "{sent:?}");
}
