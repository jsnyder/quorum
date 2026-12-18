//! `--deep`: the path the prompt shows for the reviewed file is a path the
//! tools accept (#895). The prompt names the file as invoked, from the
//! repository root; the tools resolve against the nearest package root
//! (`find_project_root`). The model's first calls used the shown path and
//! failed on 22 to 25 of 34 files, spending one of three rounds.
//!
//! `deep_tool_calls_repo_paths` is synthetic (hand-written; recording one
//! would cost a paid call and the model's choice of paths is not ours to
//! fix): one assistant message with three tool calls, the paths a model
//! shown `signals/github/src/a.rs` would send. `judge_empty_verdicts`
//! (`[]`) answers every request after the tools ran, so the loop ends and
//! the candidates turn lists nothing.
mod support;

const SUBJECT: &str = "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";

/// The content of the tool message answering `call_id` in `req`.
fn tool_output<'a>(req: &'a serde_json::Value, call_id: &str) -> &'a str {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("no tool message for {call_id}: {req}"))
}

#[test]
fn the_tools_accept_the_path_the_prompt_shows() {
    let repo = tempfile::tempdir().unwrap();
    let pkg = repo.path().join("signals/github");
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    std::fs::create_dir_all(pkg.join("src")).unwrap();
    std::fs::write(pkg.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    std::fs::write(pkg.join("src/a.rs"), SUBJECT).unwrap();
    // In the repository, outside the tool root: stays unreadable.
    let other = repo.path().join("signals/other/src");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("b.rs"), "pub const OTHER_PACKAGE: u8 = 7;\n").unwrap();

    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette_after_tool_calls(
        home.path(),
        "deep_tool_calls_repo_paths",
        "judge_empty_verdicts",
        |mut cmd| {
            cmd.current_dir(repo.path())
                .args(["review", "--json", "--skip-context7", "--deep"])
                .arg("signals/github/src/a.rs")
                .output()
                .unwrap()
        },
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(sent.len() >= 2, "no turn after the tools ran: {stderr}");

    // The premise: the prompt shows the path as invoked.
    let system = sent[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("`signals/github/src/a.rs`"), "{system}");

    let after_tools = &sent[1];
    let read = tool_output(after_tools, "call_read_invoked_path");
    // Tool output is XML-escaped inside its wrapper.
    assert!(
        read.contains("text.parse::&lt;i32&gt;().unwrap()"),
        "read_file of the shown path did not return the file: {read}"
    );
    assert!(!read.contains("Error:"), "{read}");

    let listed = tool_output(after_tools, "call_list_package_dir");
    assert!(listed.contains("src/a.rs"), "{listed}");
    assert!(!listed.contains("Error:"), "{listed}");
    // Root-relative, and never the machine's own directory.
    assert!(!listed.contains("signals/github"), "{listed}");

    let outside = tool_output(after_tools, "call_read_outside_root");
    assert!(!outside.contains("OTHER_PACKAGE"), "{outside}");
    assert!(
        outside.contains("Error:")
            && outside.contains("relative to the tool root (`signals/github` in the repository)"),
        "{outside}"
    );
    assert!(
        !outside.contains(repo.path().file_name().unwrap().to_str().unwrap()),
        "the error names the temp directory: {outside}"
    );

    assert_eq!(out.status.code(), Some(0), "{stderr}");
}
