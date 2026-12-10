// Fixture: err-arm-warn-only
// Every `ruleid` line must match and no `ok` line may (checked by
// rust_silent_failure_rules_match_exactly_their_annotated_lines).

fn load(path: &Path) -> Option<Model> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => { // ruleid: err-arm-warn-only
            tracing::warn!(error = %e, "cannot read model");
            return None;
        }
    };
    match save(&model) {
        Ok(()) => {}
        Err(e) => tracing::warn!("save failed: {e}"), // ruleid: err-arm-warn-only
    }
    for p in paths {
        match parse(p) {
            Ok(v) => out.push(v),
            Err(e) => { // ruleid: err-arm-warn-only
                // Skip the bad one.
                warn!(path = %p.display(), "parse failed: {e}");
                continue;
            }
        }
    }
    if let Err(e) = store.save(&model) { // ruleid: err-arm-warn-only
        tracing::warn!(error = %e, "could not persist calibrator model");
    }
    None
}

fn with_log_crate(path: &Path) -> Vec<Dep> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => { // ruleid: err-arm-warn-only
            log::warn!("cannot read {}: {e}", path.display());
            return vec![];
        }
    };
    match parse(&text) {
        Ok(d) => d,
        Err(e) => { // ruleid: err-arm-warn-only
            warn!("parse failed: {e}");
            vec![]
        }
    }
}

fn benign(path: &Path) -> anyhow::Result<()> {
    // The error is also reported on stderr or propagated.
    match std::fs::read_to_string(path) {
        Ok(t) => use_it(t),
        Err(e) => { // ok: err-arm-warn-only
            tracing::warn!(error = %e, "cannot read");
            eprintln!("warning: cannot read {}: {e}", path.display());
        }
    }
    match parse(path) {
        Ok(v) => use_it(v),
        Err(e) => { // ok: err-arm-warn-only
            tracing::warn!(error = %e, "parse failed");
            return Err(e.into());
        }
    }
    // The arm does real work besides the warning.
    match index(entry) {
        Ok(n) => total += n,
        Err(e) => { // ok: err-arm-warn-only
            tracing::warn!(source = %entry.name, error = %e, "index failed");
            outcomes.push(Outcome::failed(&entry.name, e));
        }
    }
    // NotFound is the documented default.
    match std::fs::read_to_string(path) {
        Ok(t) => use_it(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => tracing::warn!("absent"), // ok: err-arm-warn-only
        Err(e) => return Err(e.into()),
    }
    // An inverted guard warns on every error except NotFound.
    match std::fs::read_to_string(path) {
        Ok(t) => use_it(t),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!("{e}"), // ruleid: err-arm-warn-only
        Err(e) if e.kind() == ErrorKind::NotFound || e.kind() == ErrorKind::PermissionDenied => tracing::warn!("{e}"), // ruleid: err-arm-warn-only
        Err(e) if ! matches!(e.kind(), ErrorKind::NotFound) => tracing::warn!("{e}"), // ruleid: err-arm-warn-only
        Err(e) if matches!(e.kind(), ErrorKind::NotFound) == false => tracing::warn!("{e}"), // ruleid: err-arm-warn-only
        Err(e) if !(e.kind() == ErrorKind::NotFound) => tracing::warn!("{e}"), // ruleid: err-arm-warn-only
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound) => tracing::warn!("absent"), // ok: err-arm-warn-only
        Err(_) => {}
    }
    // Unformatted spacing.
    if let Err (e) = save(&model) { // ruleid: err-arm-warn-only
        tracing::warn!(error = %e, "save failed");
    }
    if let Err(e) = save(&model) { // ok: err-arm-warn-only
        tracing::warn!(error = %e, "save failed");
        anyhow::bail!("save failed: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        if let Err(e) = run() { // ok: err-arm-warn-only
            tracing::warn!("{e}");
        }
    }
}
