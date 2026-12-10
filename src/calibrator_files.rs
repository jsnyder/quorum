//! Loading and saving the calibrator's state files (#757).
//!
//! `calibrator_model.toml` and `calibrator_thresholds.toml` are written by
//! `quorum calibrate` and read at review start. A missing file means "not
//! calibrated" and is not an error. Anything else that stops a file from
//! loading (a read error, invalid TOML, a wrong schema, out-of-range values)
//! is an error: the run fails and says which file and how to get out, rather
//! than quietly reviewing uncalibrated.

use std::path::{Path, PathBuf};

/// Why a calibrator state file could not be loaded or saved.
#[derive(Debug, thiserror::Error)]
pub enum StateFileError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse {}: {source}", path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("{} is invalid: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("cannot serialize {what}: {source}")]
    Serialize {
        what: &'static str,
        #[source]
        source: toml::ser::Error,
    },
    #[error("cannot write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// What to tell the user after a load error, so every caller says the same.
pub const LOAD_ERROR_HINT: &str = "delete the file and run `quorum calibrate` to write a new one \
     (with no file, reviews run uncalibrated)";

/// Serialize a state file. The one place `to_toml` goes through, so a
/// serialization error is an error and never an empty file (#757).
pub(crate) fn to_toml_string<T: serde::Serialize>(
    what: &'static str,
    value: &T,
) -> Result<String, StateFileError> {
    toml::to_string_pretty(value).map_err(|source| StateFileError::Serialize { what, source })
}

/// Read `path`, mapping NotFound to `Ok(None)` and any other error to
/// [`StateFileError::Read`].
pub(crate) fn read_optional(path: &Path) -> Result<Option<String>, StateFileError> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(StateFileError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Write `contents` to `path` atomically: a temp file in the same directory,
/// flushed, then renamed over `path`. A crash leaves either the old file or
/// the new one, never a truncated one.
///
/// # Errors
///
/// [`StateFileError::Write`] when the temp file cannot be written or renamed.
/// The temp file is removed on failure.
pub fn write_atomic(path: &Path, contents: &str) -> Result<(), StateFileError> {
    use std::io::Write as _;
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .map_or_else(|| "state".into(), |n| n.to_string_lossy().into_owned());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(".{name}.tmp-{}-{nanos}", std::process::id()));
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    result.map_err(|source| {
        // Best-effort cleanup; the write error is the one worth reporting.
        let _ = std::fs::remove_file(&tmp);
        StateFileError::Write {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TOML has no unit value, so this cannot serialize.
    #[derive(serde::Serialize)]
    struct NoTomlForm {
        unit: (),
    }

    #[test]
    fn a_serialization_failure_is_an_error_not_an_empty_string() {
        let err = to_toml_string("test state", &NoTomlForm { unit: () }).unwrap_err();
        assert!(
            matches!(
                err,
                StateFileError::Serialize {
                    what: "test state",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn missing_file_is_none_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            read_optional(&dir.path().join("absent.toml"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_read_error_other_than_not_found_is_an_error() {
        // A directory where a file is expected: read_to_string fails with
        // something other than NotFound.
        let dir = tempfile::tempdir().unwrap();
        let err = read_optional(dir.path()).unwrap_err();
        assert!(matches!(err, StateFileError::Read { .. }), "{err}");
    }

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temp_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrator_model.toml");
        std::fs::write(&path, "old").unwrap();
        write_atomic(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "temp file left behind");
    }

    #[test]
    fn write_atomic_failure_keeps_the_old_file_and_removes_the_temp() {
        // Renaming a file over a non-empty directory fails on every platform.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("calibrator_model.toml");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        let err = write_atomic(&target, "new").unwrap_err();
        assert!(matches!(err, StateFileError::Write { .. }), "{err}");
        assert!(target.join("keep").exists());
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "temp file left behind");
    }
}
