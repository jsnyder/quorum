// Fixture: filter-map-ok
// Every `ruleid` line must match and no `ok` line may (checked by
// rust_silent_failure_rules_match_exactly_their_annotated_lines).
use std::io::BufRead;

fn load(text: &str, reader: impl BufRead, values: &[Value]) {
    // A match starts where the method chain starts.
    let entries: Vec<Entry> = values // ruleid: filter-map-ok
        .iter()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    let converted: Vec<Row> = raw // ruleid: filter-map-ok
        .into_iter()
        .filter_map(|r| Row::try_from(r).ok())
        .collect();
    // Already reported by silent-error-conversion (from_str, parse); not twice.
    let skills: Vec<toml::Value> = EMBEDDED // ok: filter-map-ok
        .iter()
        .filter_map(|(_, body)| toml::from_str::<toml::Value>(body).ok())
        .collect();
    let ids: Vec<u64> = text // ok: filter-map-ok
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let nums: Vec<u32> = text.lines().filter_map(|l| l.parse::<u32>().ok()).collect(); // ok: filter-map-ok
    let rows: Vec<Row> = stmt.query_map([], map_row)?.filter_map(Result::ok).collect(); // ruleid: filter-map-ok
    let lines: Vec<String> = reader.lines().flatten().collect(); // ruleid: filter-map-ok
    let head: Vec<String> = reader.lines().map_while(Result::ok).collect(); // ruleid: filter-map-ok
}

fn benign(_entries: ReadDir, values: &[Option<u32>]) {
    // Size of entries that can still be stat'ed; a vanished file is not an error.
    let total: u64 = paths.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum(); // ok: filter-map-ok
    // Option, not Result.
    let some: Vec<u32> = values.iter().filter_map(|v| *v).collect(); // ok: filter-map-ok
    let nested: Vec<u32> = values.iter().flatten().copied().collect(); // ok: filter-map-ok
    // Errors collected, not dropped.
    let parsed: Result<Vec<u32>, _> = text.lines().map(str::parse).collect(); // ok: filter-map-ok
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let v: Vec<u32> = s.lines().filter_map(|l| l.parse().ok()).collect(); // ok: filter-map-ok
    }
}
