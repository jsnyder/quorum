//! Part of #922: the ast-grep crates are the engine under every rule finding,
//! so a version bump (which moves the tree-sitter runtime and can move the
//! grammars) can change what the bundled rules match without any rule file
//! changing.
//!
//! This runs the bundled rules over every fixture in `rules/<language>/tests/`
//! (each fixture under the rules of its own language) and compares the matches
//! (rule id, fixture, line range, matched byte length) with
//! `tests/fixtures/bundled_rule_matches.tsv`. A difference is a behaviour
//! change of the rule engine and must be explained before the file is updated.
//!
//! Not covered: user rules under `<state dir>/rules`, source shapes no
//! fixture contains, and the matches of a bundled rule that has no fixture
//! (the file lists each one as "no fixture matches this rule").
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const SNAPSHOT: &str = "tests/fixtures/bundled_rule_matches.tsv";

/// Every `rules/<language>/tests/*` file, as (path relative to the repository, contents).
fn fixtures(repo: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for lang in std::fs::read_dir(repo.join("rules")).unwrap() {
        let tests = lang.unwrap().path().join("tests");
        if !tests.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&tests).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(repo)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            out.push((rel, std::fs::read_to_string(&path).unwrap()));
        }
    }
    out.sort();
    out
}

/// One sorted row per match: `rule id, fixture, first line, last line, matched bytes`.
fn dump_matches(repo: &Path) -> String {
    // An empty project directory and no user rules: the bundled set only.
    let empty = tempfile::tempdir().unwrap();
    let (rules, metadata) = quorum::ast_grep::load_rules(empty.path(), None).unwrap();
    let mut rows = Vec::new();
    for (rel, source) in fixtures(repo) {
        let ext = Path::new(&rel).extension().unwrap().to_str().unwrap();
        // Scanned under a neutral name: the fixtures live in `tests/`, and a
        // rule with `skip_test_files` would otherwise skip its own fixture.
        let scanned_as = format!("fixture.{ext}");
        for f in quorum::ast_grep::scan_file(&source, ext, &rules, &metadata, &scanned_as) {
            rows.push(format!(
                "{}\t{rel}\t{}\t{}\t{}",
                f.rule_id.unwrap(),
                f.line_start,
                f.line_end,
                f.evidence.iter().map(String::len).sum::<usize>(),
            ));
        }
    }
    // A rule no fixture exercises gets a row saying so: the file then names
    // every bundled rule, and a rule that stops loading changes it too.
    for rule_id in metadata.keys() {
        if !rows
            .iter()
            .any(|row| row.starts_with(&format!("{rule_id}\t")))
        {
            rows.push(format!(
                "{rule_id}\t(no fixture matches this rule)\t-\t-\t-"
            ));
        }
    }
    rows.sort();
    let mut out = String::from("rule\tfixture\tline_start\tline_end\tmatched_bytes\n");
    for row in rows {
        writeln!(out, "{row}").unwrap();
    }
    out
}

#[test]
fn bundled_rules_match_their_fixtures_exactly_as_recorded() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let actual = dump_matches(&repo);
    let expected = std::fs::read_to_string(repo.join(SNAPSHOT)).unwrap();
    if actual == expected {
        return;
    }
    let want: Vec<&str> = expected.lines().collect();
    let got: Vec<&str> = actual.lines().collect();
    let mut diff = String::new();
    for line in want.iter().filter(|l| !got.contains(l)) {
        writeln!(diff, "- {line}").unwrap();
    }
    for line in got.iter().filter(|l| !want.contains(l)) {
        writeln!(diff, "+ {line}").unwrap();
    }
    panic!(
        "the bundled rules no longer match their fixtures as recorded in {SNAPSHOT} \
         ({} rows recorded, {} now; - is recorded only, + is new):\n{diff}\n\
         Explain each row, then regenerate with:\n  \
         cargo test --test bundled_rule_matches -- --ignored write_snapshot",
        want.len().saturating_sub(1),
        got.len().saturating_sub(1),
    );
}

/// Rewrites the snapshot. Run only after every changed row is explained.
#[test]
#[ignore = "rewrites tests/fixtures/bundled_rule_matches.tsv"]
fn write_snapshot() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    std::fs::write(repo.join(SNAPSHOT), dump_matches(&repo)).unwrap();
}
