//! #757: `CalibratorModel::to_toml` and `ThresholdConfig::to_toml` must not
//! turn a serialization error into an empty file again.
//!
//! No value of either type currently fails to serialize with toml 1.x (even a
//! `usize` above `i64::MAX` is written), so their error path cannot be driven
//! from a test. Instead:
//! - the body of each `to_toml` must be exactly the delegation to
//!   `calibrator_files::to_toml_string`, whose error path is unit-tested, so
//!   wrapping it (`.unwrap_or_default()`, `.or_else(..)`) goes red;
//! - neither file may call the toml serializer directly. This one is
//!   file-wide on purpose: it is the property itself (these types serialize
//!   only through the shared serializer), not a proxy for it, so unrelated
//!   code cannot trip it.

use std::path::Path;

fn source(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The non-blank lines between `pub fn to_toml` and its closing brace.
fn to_toml_body(src: &str, file: &str) -> Vec<String> {
    let sig = "pub fn to_toml(&self) -> Result<String, StateFileError> {";
    let mut lines = src.lines().skip_while(|l| l.trim() != sig);
    assert!(
        lines.next().is_some(),
        "{file}: no `{sig}` (to_toml must return Result)"
    );
    lines
        .take_while(|l| l.trim() != "}")
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

#[test]
fn calibrator_state_types_serialize_only_through_the_shared_serializer() {
    for (file, what) in [
        ("src/calibrator_model.rs", "calibrator model"),
        ("src/threshold_config.rs", "calibrator thresholds"),
    ] {
        let src = source(file);
        let body = to_toml_body(&src, file);
        let delegation = format!("crate::calibrator_files::to_toml_string(\"{what}\", self)");
        assert_eq!(
            body,
            vec![delegation],
            "{file}: to_toml must only delegate (a serialization error must not become an \
             empty file)"
        );
        let direct: Vec<&str> = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//") && l.contains("toml::to_string"))
            .collect();
        assert!(
            direct.is_empty(),
            "{file} calls the toml serializer directly instead of \
             calibrator_files::to_toml_string: {direct:?}"
        );
    }
}
