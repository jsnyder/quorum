//! #896: a finding gets its `--deep` verify verdict in one place,
//! `Finding::set_verify_verdict`, which also caps an unconfirmed finding's
//! severity. A second site that assigned the field directly would produce an
//! unverified finding above the cap, shown in the lower tier at `high`. This
//! fails when one appears anywhere under `src/` (tests included: they go
//! through the setter too).

fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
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
fn the_verify_verdict_is_assigned_only_by_its_setter() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 20, "src/ was scanned: {}", files.len());
    let mut sites = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            let assigns =
                code.contains("verify_verdict = ") || code.contains("verify_verdict: Some(");
            if assigns {
                sites.push(format!("{}:{}", file.display(), n + 1));
            }
        }
    }
    assert_eq!(
        sites.len(),
        1,
        "verify_verdict is assigned at {sites:?}; use Finding::set_verify_verdict"
    );
    assert!(sites[0].contains("finding.rs"), "{sites:?}");
}
