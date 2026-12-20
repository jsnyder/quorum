//! `--deep` starts every conversation with the project's file listing, in
//! the part of the system message that files of one run share, instead of
//! telling the model to spend its first tool round on `list_files`.
//!
//! Over 51 saved conversations the model made exactly one `list_files` call
//! per file, about 5,800 characters each time, the same for every file of
//! a run: one of three tool rounds and one model call per file.
//!
//! `judge_empty_verdicts` (`[]`) answers every request, so each file's loop
//! is a first turn and a candidates turn that lists nothing.
mod support;

/// Where the per-file part of the system message starts.
const FILE_PROMPT_START: &str = "You are a code reviewer performing deep analysis of";

const SUBJECT: &str = "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n";

/// A package with two files to review and one beside them.
fn project() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    std::fs::create_dir_all(repo.path().join("src/util")).unwrap();
    std::fs::write(repo.path().join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    for file in ["src/a.rs", "src/b.rs", "src/util/c.rs"] {
        std::fs::write(repo.path().join(file), SUBJECT).unwrap();
    }
    repo
}

/// The system message of the first request that names `file`.
fn first_system_message(sent: &[serde_json::Value], file: &str) -> String {
    let named = format!("{FILE_PROMPT_START} `{file}`");
    sent.iter()
        .filter_map(|req| req["messages"][0]["content"].as_str())
        .find(|system| system.contains(&named))
        .unwrap_or_else(|| panic!("no request reviews {file}"))
        .to_string()
}

fn review(
    repo: &std::path::Path,
    extra: &[&str],
) -> (std::process::Output, Vec<serde_json::Value>) {
    let home = tempfile::tempdir().unwrap();
    support::with_cassette(home.path(), "judge_empty_verdicts", |mut cmd| {
        cmd.current_dir(repo)
            .args([
                "review",
                "--json",
                "--skip-context7",
                "--no-cache",
                "--deep",
            ])
            .args(extra)
            .args(["src/a.rs", "src/b.rs"])
            .output()
            .unwrap()
    })
}

/// Both `--deep` paths (one file at a time, and files in parallel) put the
/// listing in the prefix two files share, and neither tells the model to
/// list the files first.
#[test]
fn files_of_a_run_share_a_prefix_that_carries_the_project_listing() {
    let repo = project();
    for extra in [&["--parallel", "1"][..], &["--parallel", "2"][..]] {
        let (out, sent) = review(repo.path(), extra);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{extra:?}: {stderr}");

        let a = first_system_message(&sent, "src/a.rs");
        let b = first_system_message(&sent, "src/b.rs");
        let prefix = |system: &str| system[..system.find(FILE_PROMPT_START).unwrap()].to_string();
        assert_eq!(prefix(&a).as_bytes(), prefix(&b).as_bytes(), "{extra:?}");
        assert!(
            prefix(&a).contains(
                "<file_listing>\nCargo.toml\nsrc/a.rs\nsrc/b.rs\nsrc/util/c.rs\n</file_listing>"
            ),
            "{extra:?}: {a}"
        );
        for system in [&a, &b] {
            assert!(
                !system.contains("First, call list_files"),
                "{extra:?}: {system}"
            );
            assert!(
                system.contains("The project file listing above shows the project structure"),
                "{extra:?}: {system}"
            );
        }
        // The tool is still offered.
        let offered = sent[0]["tools"].to_string();
        assert!(offered.contains("\"list_files\""), "{offered}");
    }
}

/// A project too large to list (over the tool's 200 files) gets a summary
/// of its directories, still shared byte for byte, and the first step
/// sends the model to `list_files` instead of away from it. Listing the
/// first 200 paths in name order showed quorum's own `.github`, `benches`,
/// `docs` and `eval`, and never `src`.
#[test]
fn a_large_project_gets_a_shared_summary_and_is_sent_to_list_files() {
    let repo = project();
    std::fs::create_dir_all(repo.path().join("docs/guide")).unwrap();
    for i in 0..199 {
        std::fs::write(repo.path().join(format!("docs/d{i:03}.md")), "").unwrap();
    }
    std::fs::write(repo.path().join("docs/guide/intro.md"), "").unwrap();

    for extra in [&["--parallel", "1"][..], &["--parallel", "2"][..]] {
        let (out, sent) = review(repo.path(), extra);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{extra:?}: {stderr}");

        let a = first_system_message(&sent, "src/a.rs");
        let b = first_system_message(&sent, "src/b.rs");
        let prefix = |system: &str| system[..system.find(FILE_PROMPT_START).unwrap()].to_string();
        assert_eq!(prefix(&a).as_bytes(), prefix(&b).as_bytes(), "{extra:?}");
        assert!(
            prefix(&a).contains(
                "<file_listing>\nCargo.toml\ndocs/ (200 files)\nsrc/ (3 files)\ndocs/guide/ (1 file)\nsrc/util/ (1 file)\n</file_listing>"
            ),
            "{extra:?}: {a}"
        );
        assert!(
            prefix(&a).contains("## Project files (summary)"),
            "{extra:?}: {a}"
        );
        for system in [&a, &b] {
            assert!(
                !system.contains("do not call list_files"),
                "{extra:?}: {system}"
            );
            assert!(
                system.contains("call list_files with a path for the directories relevant"),
                "{extra:?}: {system}"
            );
        }
    }
}

/// `--deep-single-pass` gets the listing too: it changes how the loop
/// ends, not how it starts.
#[test]
fn single_pass_carries_the_listing_too() {
    let repo = project();
    let (out, sent) = review(repo.path(), &["--deep-single-pass"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let a = first_system_message(&sent, "src/a.rs");
    assert!(a.contains("<file_listing>\nCargo.toml\n"), "{a}");
    assert!(!a.contains("First, call list_files"), "{a}");
}

/// A project that cannot be listed fails the file (exit 3) with the reason,
/// before any request: the prompt would point at a listing it does not have.
#[cfg(unix)]
#[test]
fn a_project_that_cannot_be_listed_fails_the_review_and_says_why() {
    use std::os::unix::fs::PermissionsExt;

    let repo = project();
    let locked = repo.path().join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads through the mode: nothing to test there.
    let readable_anyway = std::fs::read_dir(&locked).is_ok();

    let results: Vec<_> = [&["--parallel", "1"][..], &["--parallel", "2"][..]]
        .into_iter()
        .map(|extra| (extra, review(repo.path(), extra)))
        .collect();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable_anyway {
        eprintln!("skipped: this user reads a mode-000 directory");
        return;
    }

    for (extra, (out, sent)) in results {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{extra:?}: {stderr}");
        assert!(
            stderr.contains("could not list the project files under")
                && stderr.contains("src/a.rs"),
            "{extra:?}: {stderr}"
        );
        assert!(sent.is_empty(), "{extra:?}: {} request(s) sent", sent.len());
    }
}
