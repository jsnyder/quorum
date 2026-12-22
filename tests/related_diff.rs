//! `QUORUM_RELATED_DIFF=1` (#928): each file's model calls carry the hunks
//! of the changed files related to it, and the rest of the change by name,
//! in place of the whole diff (`tests/whole_diff.rs`). Off by default:
//! unset, empty or `0` sends the whole diff as before; any other value is
//! exit 3 before any model call. Pinned at the wire, per mode; which files
//! are related is tested in `src/hydration.rs`, and the caps in
//! `src/pipeline.rs`.

mod support;

use std::path::{Path, PathBuf};

const SETTING: &str = "QUORUM_RELATED_DIFF";

/// A line in the hunks of `src/a.rs`, of `src/callee.rs` (which it calls)
/// and of `src/other.rs` (related to nothing).
const CALLER_HUNK: &str = "+pub fn report(";
const CALLEE_HUNK: &str = "+pub fn checked_total(";
const OTHER_HUNK: &str = "+pub fn far_away(";

/// A repository whose change adds `src/a.rs`, the callee it calls, and
/// `src/other.rs`, larger than the fill cap; and the patch.
fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let other = format!(
        "pub fn far_away() {{}}\n{}",
        format!("// {}\n", "x".repeat(56)).repeat(99)
    );
    let mut patch = String::new();
    for (path, content) in [
        (
            "src/a.rs",
            "pub fn report(text: &str) -> u32 {\n    checked_total(text.parse().unwrap())\n}\n",
        ),
        (
            "src/callee.rs",
            "pub fn checked_total(x: u32) -> u32 {\n    x\n}\n",
        ),
        ("src/other.rs", other.as_str()),
    ] {
        std::fs::write(dir.path().join(path), content).unwrap();
        patch.push_str(&format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
            content.lines().count()
        ));
        for line in content.lines() {
            patch.push_str(&format!("+{line}\n"));
        }
    }
    std::fs::write(dir.path().join("change.patch"), patch).unwrap();
    (dir, PathBuf::from("change.patch"))
}

fn review(
    dir: &Path,
    setting: Option<&str>,
    files: &[&str],
    args: &[&str],
) -> (std::process::Output, Vec<String>) {
    let home = tempfile::tempdir().unwrap();
    let (out, sent) = support::with_cassette(home.path(), "deep_unwrap_candidates", |mut cmd| {
        if let Some(value) = setting {
            cmd.env(SETTING, value);
        }
        cmd.args(["review", "--json", "--skip-context7", "--diff-file"])
            .arg(dir.join("change.patch"))
            .args(args)
            .args(files.iter().map(|f| dir.join(f)))
            .output()
            .unwrap()
    });
    let prompts = sent
        .iter()
        .map(|req| {
            req["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    (out, prompts)
}

/// The section, and the rest of the prompt.
fn split(prompt: &str) -> (&str, String) {
    const CLOSE: &str = "</whole_diff>";
    let start = prompt
        .find("<whole_diff>")
        .unwrap_or_else(|| panic!("no section: {prompt}"));
    let end = prompt.find(CLOSE).unwrap() + CLOSE.len();
    (
        &prompt[start..end],
        format!("{}{}", &prompt[..start], &prompt[end..]),
    )
}

/// Every mode, one code path: `src/a.rs`'s requests carry its callee's
/// hunks, `src/callee.rs`'s carry its caller's, and both name
/// `src/other.rs` with its line counts instead of sending it.
#[test]
fn every_mode_sends_the_related_hunks_and_names_the_rest() {
    for args in [
        &["--parallel", "1"][..],
        &["--parallel", "2"],
        &["--ensemble", "--model", "model-a,model-b"],
        &["--mode", "plan"],
        &["--mode", "docs"],
        &["--deep", "--parallel", "1"],
        &["--deep", "--parallel", "2"],
    ] {
        let (dir, _) = project();
        let (out, prompts) = review(dir.path(), Some("1"), &["src/a.rs", "src/callee.rs"], args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            matches!(out.status.code(), Some(0..=2)),
            "{args:?}: {stderr}"
        );
        let mut seen = [0, 0];
        for p in &prompts {
            let (section, rest) = split(p);
            let (own, own_hunk, related, hunk) = if rest.contains("pub fn report(") {
                seen[0] += 1;
                ("src/a.rs", CALLER_HUNK, "src/callee.rs", CALLEE_HUNK)
            } else {
                assert!(rest.contains("pub fn checked_total("), "{args:?}: {p}");
                seen[1] += 1;
                ("src/callee.rs", CALLEE_HUNK, "src/a.rs", CALLER_HUNK)
            };
            assert!(
                section.contains(&format!("===== {related} (new file) =====\n")),
                "{args:?}: {section}"
            );
            assert!(section.contains(hunk), "{args:?}: {section}");
            // Its own come with its code, after the section.
            assert!(!section.contains(own_hunk), "{args:?}: {section}");
            assert!(!section.contains(OTHER_HUNK), "{args:?}: {section}");
            assert!(
                section.contains("\nsrc/other.rs: +100 -0\n"),
                "{args:?}: {section}"
            );
            assert!(
                section.contains(&format!("\n{own}: the file under review")),
                "{args:?}: {section}"
            );
        }
        assert!(seen[0] > 0 && seen[1] > 0, "{args:?}: {seen:?}: {stderr}");
        assert!(
            stderr.contains(
                "Related diff: each file's model calls get the hunks of 1 of the 3 changed file(s)"
            ),
            "{args:?}: {stderr}"
        );
    }
}

/// Off, the section is the whole diff, the same in every request.
#[test]
fn unset_empty_or_0_sends_the_whole_diff() {
    for setting in [None, Some(""), Some("0")] {
        let (dir, _) = project();
        let (out, prompts) = review(dir.path(), setting, &["src/a.rs", "src/callee.rs"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(prompts.len() >= 4, "{setting:?}: {stderr}");
        let first = split(&prompts[0]).0;
        for hunk in [CALLER_HUNK, CALLEE_HUNK, OTHER_HUNK] {
            assert!(first.contains(hunk), "{setting:?}: {first}");
        }
        for p in &prompts {
            assert_eq!(split(p).0, first, "{setting:?}");
        }
    }
}

#[test]
fn any_other_value_is_exit_3_naming_the_variable_before_any_request() {
    let (dir, _) = project();
    let (out, prompts) = review(dir.path(), Some("yes"), &["src/a.rs"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("QUORUM_RELATED_DIFF=\"yes\""), "{stderr}");
    assert!(prompts.is_empty(), "{prompts:?}");
}

/// The trust boundary: a related file `.quorum/review.toml` keeps from the
/// model is named with that reason, as in the whole diff, and not sent.
#[test]
fn a_related_file_review_toml_keeps_from_the_model_is_named_only() {
    for args in [&[][..], &["--deep"]] {
        let (dir, _) = project();
        std::fs::create_dir_all(dir.path().join(".quorum")).unwrap();
        std::fs::write(
            dir.path().join(".quorum/review.toml"),
            "[[scope]]\npaths = [\"src/callee.rs\"]\naxes = []\n",
        )
        .unwrap();
        let (out, prompts) = review(dir.path(), Some("1"), &["src/a.rs"], args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!prompts.is_empty(), "{args:?}: {stderr}");
        for p in &prompts {
            assert!(!p.contains("pub fn checked_total("), "{args:?}: {p}");
            assert!(
                split(p)
                    .0
                    .contains("\nsrc/callee.rs: kept from the model by .quorum/review.toml\n"),
                "{args:?}: {p}"
            );
        }
        assert!(
            stderr.contains("src/callee.rs (kept from the model by .quorum/review.toml)"),
            "{args:?}: {stderr}"
        );
    }
}

/// The PR description still comes first, unchanged; and `--no-whole-diff`
/// outranks the setting, and says so.
#[test]
fn the_description_stays_and_no_whole_diff_wins() {
    let (dir, _) = project();
    let description = dir.path().join("pr.txt");
    std::fs::write(&description, "Total the report\nBody\n").unwrap();
    let description = description.to_str().unwrap();
    let sections = |setting, extra: &[&str]| {
        let mut args = vec!["--pr-description-file", description];
        args.extend(extra);
        let (out, prompts) = review(dir.path(), setting, &["src/a.rs"], &args);
        assert!(!prompts.is_empty());
        (out, prompts)
    };
    let block = |p: &str| {
        let start = p.find("<pr_description>").expect("a description");
        let end = p.find("</pr_description>").unwrap();
        assert!(p.find("<whole_diff>").is_none_or(|w| w > end), "{p}");
        p[start..end].to_owned()
    };
    let (_, off) = sections(None, &[]);
    let (_, on) = sections(Some("1"), &[]);
    assert!(on[0].contains("<whole_diff>"));
    assert_eq!(block(&on[0]), block(&off[0]));

    let (out, none) = sections(Some("1"), &["--no-whole-diff"]);
    assert!(none.iter().all(|p| !p.contains("<whole_diff>")));
    assert_eq!(block(&none[0]), block(&off[0]));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--no-whole-diff outranks QUORUM_RELATED_DIFF"),
        "{stderr}"
    );
}
