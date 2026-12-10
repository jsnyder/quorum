// Fixture: if-let-ok-no-else
// Every `ruleid` line must match and no `ok` line may (checked by
// rust_silent_failure_rules_match_exactly_their_annotated_lines).
use std::fs;

fn detect(project_dir: &Path, frameworks: &mut Vec<String>) {
    if let Ok(content) = fs::read_to_string(project_dir.join("pyproject.toml")) { // ruleid: if-let-ok-no-else
        if content.contains("fastapi") {
            frameworks.push("fastapi".into());
        }
    }
    if let Ok(json) = serde_json::from_str::<Value>(body) // ruleid: if-let-ok-no-else
        && let Some(content) = json["content"].as_str()
    {
        out.push_str(content);
    }
    if let Ok(event) = res { // ruleid: if-let-ok-no-else
        handle(event);
    }
    if x {
        run();
    } else if let Ok(c) = fs::read_to_string("ruff.toml") { // ruleid: if-let-ok-no-else
        linters.push(c);
    }
    // A nested return: success can still fall through, so this is no cascade.
    if let Ok(c) = fs::read_to_string("a.toml") { // ruleid: if-let-ok-no-else
        if c.is_empty() {
            return;
        }
        use_it(c);
    }
    // The Ok binding later in a let chain.
    if let Some(dir) = project_dir // ruleid: if-let-ok-no-else
        && let Ok(text) = fs::read_to_string(dir.join("package.json"))
    {
        use_it(text);
    }
    // One benign Ok (env::var) does not excuse a real one in the same chain.
    if let Ok(dir) = std::env::var("CFG_DIR") // ruleid: if-let-ok-no-else
        && let Ok(text) = fs::read_to_string(dir)
    {
        use_it(text);
    }
    // Only benign Oks: still excluded.
    if let Ok(a) = std::env::var("A") // ok: if-let-ok-no-else
        && let Ok(b) = std::env::var("B")
    {
        use_it(a + &b);
    }
}

fn benign(s: &str) -> Result<Vec<Finding>> {
    // A parse cascade: the next attempt is the error path.
    if let Ok(findings) = serde_json::from_str::<Vec<Finding>>(s) { // ok: if-let-ok-no-else
        return Ok(findings);
    }
    // An unset environment variable is not an error.
    if let Ok(lang) = std::env::var("LANG") { // ok: if-let-ok-no-else
        utf8 = lang.contains("UTF-8");
    }
    // A poisoned cache lock only costs a cache miss.
    if let Ok(mut cache) = self.cache.lock() { // ok: if-let-ok-no-else
        cache.put(key, value);
    }
    // Canonicalisation falling back to the path as given.
    if let Ok(abs) = fs::canonicalize(path) { // ok: if-let-ok-no-else
        p = abs;
    }
    // The Err case has an else branch.
    if let Ok(t) = fs::read_to_string("a") { // ok: if-let-ok-no-else
        use_it(t);
    } else {
        eprintln!("cannot read a");
    }
    if let Some(v) = map.get("k") { // ok: if-let-ok-no-else
        use_it(v);
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        if let Ok(t) = std::fs::read_to_string("x") { // ok: if-let-ok-no-else
            assert!(t.is_empty());
        }
    }
}
