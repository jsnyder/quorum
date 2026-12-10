// Fixture: err-arm-swallowed
// Every `ruleid` line must match and no `ok` line may (checked by
// rust_silent_failure_rules_match_exactly_their_annotated_lines).
use std::fs;

fn load_rules(roots: &[PathBuf]) -> Vec<Rule> {
    for dir in roots {
        let meta = match fs::symlink_metadata(dir) {
            Ok(m) => m,
            Err(_) => continue, // ruleid: err-arm-swallowed
        };
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => String::new(), // ruleid: err-arm-swallowed
    };
    let parsed = match serde_json::from_str::<Model>(&text) {
        Ok(m) => Some(m),
        Err(_) => None, // ruleid: err-arm-swallowed
    };
    match save(&model) {
        Ok(()) => {}
        Err(_) => {} // ruleid: err-arm-swallowed
    }
    match load_all() {
        Ok(v) => v,
        Err(_e) => return Vec::new(), // ruleid: err-arm-swallowed
    }
    // Block forms of the same defaults.
    let parsed = match serde_json::from_str::<Model>(&text) {
        Ok(m) => Some(m),
        Err(_) => { None } // ruleid: err-arm-swallowed
    };
    match load_all() {
        Ok(v) => v,
        Err(_) => { // ruleid: err-arm-swallowed
            return Vec::new();
        }
    }
    for p in paths {
        match fs::metadata(p) {
            Ok(m) => total += m.len(),
            Err(_) => { continue; } // ruleid: err-arm-swallowed
        }
    }
    // An inverted guard swallows every error except NotFound.
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => String::new(), // ruleid: err-arm-swallowed
        Err(e) if !matches!(e.kind(), std::io::ErrorKind::NotFound) => String::new(), // ruleid: err-arm-swallowed
        Err(e) if ! matches!(e.kind(), std::io::ErrorKind::NotFound) => String::new(), // ruleid: err-arm-swallowed
        Err(e) if matches!(e.kind(), ErrorKind::NotFound) == false => String::new(), // ruleid: err-arm-swallowed
        // A guard that also admits other kinds swallows those too.
        Err(e) if e.kind() == ErrorKind::NotFound || e.kind() == ErrorKind::PermissionDenied => String::new(), // ruleid: err-arm-swallowed
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => String::new(), // ruleid: err-arm-swallowed
        Err(e) if !(e.kind() == ErrorKind::NotFound) => String::new(), // ruleid: err-arm-swallowed
        // Only a guard that is exactly one positive NotFound test is exempt;
        // anything compound goes to the judge, even when it only narrows.
        Err(e) if e.kind() == ErrorKind::NotFound && optional => String::new(), // ruleid: err-arm-swallowed
        Err(err) if ErrorKind::NotFound == err.kind() => String::new(), // ok: err-arm-swallowed
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(), // ok: err-arm-swallowed
        Err(e) => return Err(e.into()),
    };
    // Only a bare env::var is exempt; a chained parse error is a real error.
    let port = match std::env::var("PORT").map_err(Error::from).and_then(|v| parse(&v)) {
        Ok(p) => Some(p),
        Err(_) => None, // ruleid: err-arm-swallowed
    };
    // A block that does something else is not a swallowed arm.
    match save(&model) {
        Ok(()) => {}
        Err(e) => { // ok: err-arm-swallowed
            failures.push(e);
            return Vec::new();
        }
    }
}

fn benign() {
    // Missing file is the documented "no rules" case.
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(), // ok: err-arm-swallowed
        Err(e) => return Err(e.into()),
    };
    // An unset environment variable is not an error.
    let base = match std::env::var("QUORUM_GITHUB_API_BASE") {
        Ok(b) => Some(b),
        Err(_) => None, // ok: err-arm-swallowed
    };
    // `matches!` on NotFound is the same positive check.
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound) => String::new(), // ok: err-arm-swallowed
        Err(e) => return Err(e.into()),
    };
    // The error is reported.
    match save(&model) {
        Ok(()) => {}
        Err(e) => eprintln!("save failed: {e}"), // ok: err-arm-swallowed
    }
    // Option, not Result.
    match map.get("k") {
        Some(v) => v,
        None => continue, // ok: err-arm-swallowed
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        match fs::read_to_string("x") {
            Ok(t) => t,
            Err(_) => String::new(), // ok: err-arm-swallowed
        };
    }
}
