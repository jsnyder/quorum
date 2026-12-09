//! #693: axes findings go through feedback calibration like pipeline
//! findings do. Recorded fp precedents for the cassette's finding must
//! suppress it on the sequential and the parallel axes paths; with no
//! feedback the same finding survives (the control).
mod support;

const TITLE: &str = "unwrap() on a fallible parse can panic";

fn llm_findings(home: &std::path::Path, files: &[std::path::PathBuf], parallel: &str) -> usize {
    let (out, _sent) = support::with_cassette(home, "rust_unwrap_finding", |mut cmd| {
        cmd.args([
            "review",
            "--json",
            "--skip-context7",
            "--axes",
            "correctness",
        ])
        .args(["--parallel", parallel])
        .args(files)
        .output()
        .unwrap()
    });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{e}: {stdout} {}", String::from_utf8_lossy(&out.stderr)));
    v.as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| f["findings"].as_array().into_iter().flatten())
        .filter(|f| f["title"] == TITLE)
        .count()
}

fn subjects(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    ["a.rs", "b.rs"]
        .iter()
        .map(|n| {
            let p = dir.join(n);
            std::fs::write(
                &p,
                "fn changed(text: &str) -> i32 {\n    text.parse::<i32>().unwrap()\n}\n",
            )
            .unwrap();
            p
        })
        .collect()
}

fn seed_fp_precedents(home: &std::path::Path, files: &[std::path::PathBuf]) {
    let q = home.join(".quorum");
    std::fs::create_dir_all(&q).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let rows: String = files
        .iter()
        .flat_map(|f| std::iter::repeat_n(f, 4))
        .map(|f| {
            serde_json::json!({
                "file_path": f.to_string_lossy(), "finding_title": TITLE,
                "finding_category": "correctness", "verdict": "fp",
                "reason": "parse input is validated upstream", "model": "gpt-5.6",
                "timestamp": now, "provenance": "human",
            })
            .to_string()
                + "\n"
        })
        .collect();
    std::fs::write(q.join("feedback.jsonl"), rows).unwrap();
}

#[test]
fn fp_precedents_suppress_axes_findings_sequential_and_parallel() {
    for parallel in ["1", "4"] {
        let tmp = tempfile::tempdir().unwrap();
        let files = subjects(tmp.path());

        let control = tempfile::tempdir().unwrap();
        assert_eq!(
            llm_findings(control.path(), &files, parallel),
            2,
            "control, --parallel {parallel}"
        );

        let home = tempfile::tempdir().unwrap();
        seed_fp_precedents(home.path(), &files);
        assert_eq!(
            llm_findings(home.path(), &files, parallel),
            0,
            "fp precedents ignored on the axes path, --parallel {parallel}"
        );
    }
}
