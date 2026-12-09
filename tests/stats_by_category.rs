//! `stats --by-category` (#709) and `--by-quarter` (#737): precision from
//! feedback, grouped by finding category or by calendar quarter.
mod support;

fn row(cat: &str, verdict: &str, ts: &str) -> String {
    serde_json::json!({
        "file_path": "src/a.rs", "finding_title": "t", "finding_category": cat,
        "verdict": verdict, "reason": "r", "model": null, "timestamp": ts,
    })
    .to_string()
}

fn stats(args: &[&str]) -> serde_json::Value {
    let home = tempfile::tempdir().unwrap();
    let q = home.path().join(".quorum");
    std::fs::create_dir_all(&q).unwrap();
    let rows = [
        row("Security", "tp", "2026-06-02T00:00:00Z"),
        row("security", "tp", "2026-11-02T00:00:00Z"),
        row("SECURITY", "tp", "2026-11-03T00:00:00Z"),
        row("security", "fp", "2026-12-01T00:00:00Z"),
        row("security", "wontfix", "2026-12-02T00:00:00Z"),
        row("", "fp", "2026-12-03T00:00:00Z"),
        row("correctness", "partial", "2026-12-04T00:00:00Z"),
    ];
    std::fs::write(q.join("feedback.jsonl"), rows.join("\n") + "\n").unwrap();
    let out = support::quorum_with_quorum_home(&q)
        .arg("stats")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn find<'a>(v: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == key)
        .unwrap_or_else(|| panic!("no row {key}: {v}"))
}

#[test]
fn by_category_counts_case_insensitively_with_uncategorized_bucket() {
    let v = stats(&["--by-category"]);
    assert_eq!(v["mode"], "by-category");
    let sec = find(&v, "security");
    assert_eq!(
        (
            sec["tp"].as_u64(),
            sec["fp"].as_u64(),
            sec["wontfix"].as_u64()
        ),
        (Some(3), Some(1), Some(1))
    );
    assert_eq!(sec["precision"], 0.75);
    assert_eq!(sec["low_sample"], false);
    let unc = find(&v, "uncategorized");
    assert_eq!(unc["fp"], 1);
    assert_eq!(unc["low_sample"], true);
    assert_eq!(v["rows"].as_array().unwrap().len(), 3);
}

#[test]
fn by_category_honours_top() {
    let v = stats(&["--by-category", "--top", "1"]);
    let rows = v["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["key"], "security");
}

#[test]
fn by_quarter_groups_by_calendar_quarter() {
    let v = stats(&["--by-quarter"]);
    assert_eq!(v["mode"], "by-quarter");
    let q4 = find(&v, "2026-Q4");
    assert_eq!((q4["tp"].as_u64(), q4["fp"].as_u64()), (Some(2), Some(2)));
    assert_eq!(find(&v, "2026-Q2")["tp"], 1);
    // Oldest first: a quarter table reads as a time series.
    assert_eq!(v["rows"][0]["key"], "2026-Q2");
}

#[test]
fn since_filters_before_grouping() {
    let v = stats(&["--by-category", "--since", "2026-11-03"]);
    let sec = find(&v, "security");
    // The June and 2026-11-02 tps are before the cutoff; 11-03 is on it.
    assert_eq!((sec["tp"].as_u64(), sec["fp"].as_u64()), (Some(1), Some(1)));
    let v = stats(&["--by-quarter", "--since", "2026-11-03"]);
    let keys: Vec<_> = v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].clone())
        .collect();
    assert_eq!(keys, ["2026-Q4"]);
}
