//! #757: `CalibratorModel::to_toml` and `ThresholdConfig::to_toml` must not
//! turn a serialization error into an empty file again.
//!
//! No value of either type currently fails to serialize with toml 1.x (even a
//! `usize` above `i64::MAX` is written), so their error path cannot be driven
//! from a test. Instead both must delegate to
//! `calibrator_files::to_toml_string`, whose error path is unit-tested, and
//! neither file may call the toml serializer itself.

use std::path::Path;

fn code_lines(rel: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn calibrator_state_types_serialize_only_through_the_shared_serializer() {
    for (file, what) in [
        ("src/calibrator_model.rs", "calibrator model"),
        ("src/threshold_config.rs", "calibrator thresholds"),
    ] {
        let lines = code_lines(file);
        let direct: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("toml::to_string") || l.contains("unwrap_or_default()"))
            .collect();
        assert!(
            direct.is_empty(),
            "{file} serializes without calibrator_files::to_toml_string \
             (a serialization error must not become an empty file): {direct:?}"
        );
        let delegation = format!("crate::calibrator_files::to_toml_string(\"{what}\", self)");
        assert!(
            lines.iter().any(|l| l.contains(&delegation)),
            "{file}: to_toml must delegate via `{delegation}`"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("pub fn to_toml(&self) -> Result<String, StateFileError>")),
            "{file}: to_toml must return Result"
        );
    }
}
