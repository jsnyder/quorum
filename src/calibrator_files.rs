//! Loading and saving the calibrator's state files (#757).
//!
//! `calibrator_model.toml` and `calibrator_thresholds.toml` are written by
//! `quorum calibrate` and read at review start. A missing file means "not
//! calibrated" and is not an error. Anything else that stops a file from
//! loading (a read error, invalid TOML, a wrong schema, out-of-range values)
//! is an error: the run fails and says which file and how to get out, rather
//! than quietly reviewing uncalibrated. Every user-facing message about these
//! files is worded here, so load and save paths say the same thing.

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
    /// `calibrate` computed thresholds that `review` would refuse to load.
    #[error("the computed thresholds are invalid: {reason}")]
    InvalidComputed { reason: String },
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

impl StateFileError {
    /// The full message for stderr: what failed, then what to do about it.
    #[must_use]
    pub fn user_message(&self) -> String {
        let hint = match self {
            Self::Read { path, .. } | Self::Parse { path, .. } | Self::Invalid { path, .. } => {
                format!(
                    "To recover, delete {} and run `quorum calibrate` to write a new one \
                     (with no file, reviews run uncalibrated).",
                    path.display()
                )
            }
            Self::InvalidComputed { .. } | Self::Serialize { .. } => {
                "Nothing was written: reviews keep using the deployed calibrator files. \
                 This is a quorum bug; please report it, and rerun `quorum calibrate` \
                 after upgrading."
                    .to_string()
            }
            Self::Write { path, .. } => format!(
                "Make sure the directory holding {} is writable and has free space, then \
                 rerun `quorum calibrate`; it rewrites both calibrator files.",
                path.display()
            ),
        };
        format!("error: {self}\n  {hint}")
    }
}

/// The note for composite thresholds with no model beside them: where a user
/// lands after deleting a damaged model. Not an error (it is the recovery
/// path), but the review runs without those thresholds and must say so.
#[must_use]
pub fn composite_without_model_note(thresholds: &Path, model: &Path) -> String {
    format!(
        "note: {} is for a composite model but {} is missing; reviewing without \
         those thresholds. Run `quorum calibrate` to write both files again.",
        thresholds.display(),
        model.display()
    )
}

/// Serialize a state file. The one place `to_toml` goes through, so a
/// serialization error is an error and never an empty file (#757).
pub(crate) fn to_toml_string<T: serde::Serialize>(
    what: &'static str,
    value: &T,
) -> Result<String, StateFileError> {
    toml::to_string_pretty(value).map_err(|source| StateFileError::Serialize { what, source })
}

/// Load a state file. A missing file is `Ok(None)`; any other read error, or
/// content that does not parse as `T`, is an error naming `path`.
pub(crate) fn load_toml<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, StateFileError> {
    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(StateFileError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    toml::from_str(&content)
        .map(Some)
        .map_err(|source| StateFileError::Parse {
            path: path.to_path_buf(),
            source,
        })
}

/// Write every `(path, contents)` pair, staging all of them before replacing
/// any: each goes to a temp file in its target's directory and is fsynced,
/// and only then are the temp files renamed over their targets, in order.
///
/// What this guarantees: a failure while staging (the write itself: disk
/// full, permissions, a missing directory) leaves every target as it was and
/// no temp file behind, and a crash never leaves a truncated target. What it
/// does not: if a rename fails after an earlier one succeeded, the earlier
/// target is already replaced. Renames within one directory rarely fail, and
/// rerunning `quorum calibrate` rewrites both files.
///
/// # Errors
///
/// [`StateFileError::Write`] naming the target that could not be written.
pub fn write_all_atomic(files: &[(PathBuf, String)]) -> Result<(), StateFileError> {
    let remove_all = |tmps: &[PathBuf]| {
        for t in tmps {
            // Best-effort cleanup; the write error is the one worth reporting.
            let _ = std::fs::remove_file(t);
        }
    };
    let mut staged: Vec<PathBuf> = Vec::with_capacity(files.len());
    for (path, contents) in files {
        match stage(path, contents) {
            Ok(tmp) => staged.push(tmp),
            Err(e) => {
                remove_all(&staged);
                return Err(e);
            }
        }
    }
    for (i, (tmp, (path, _))) in staged.iter().zip(files).enumerate() {
        if let Err(source) = std::fs::rename(tmp, path) {
            remove_all(&staged[i..]);
            return Err(StateFileError::Write {
                path: path.clone(),
                source,
            });
        }
    }
    Ok(())
}

/// Write `contents` to a fresh temp file beside `path` and fsync it.
fn stage(path: &Path, contents: &str) -> Result<PathBuf, StateFileError> {
    stage_at(path, temp_path_for(path), contents)
}

/// A temp file name beside `path`, unique per process and instant.
fn temp_path_for(path: &Path) -> PathBuf {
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
    dir.join(format!(".{name}.tmp-{}-{nanos}", std::process::id()))
}

/// Write `contents` to `tmp`, which must not exist yet: `create_new` (O_EXCL)
/// refuses anything already there, including a symlink planted at the
/// predictable name, rather than following it and overwriting its target.
/// Only a file this call created is removed on failure.
fn stage_at(path: &Path, tmp: PathBuf, contents: &str) -> Result<PathBuf, StateFileError> {
    use std::io::Write as _;
    let write_err = |source| StateFileError::Write {
        path: path.to_path_buf(),
        source,
    };
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(write_err)?;
    let result = f.write_all(contents.as_bytes()).and_then(|()| f.sync_all());
    match result {
        Ok(()) => Ok(tmp),
        Err(source) => {
            let _ = std::fs::remove_file(&tmp);
            Err(StateFileError::Write {
                path: path.to_path_buf(),
                source,
            })
        }
    }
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

    fn io_err() -> std::io::Error {
        std::io::Error::other("boom")
    }

    fn parse_err() -> toml::de::Error {
        toml::from_str::<toml::Table>("x = [").unwrap_err()
    }

    fn ser_err() -> toml::ser::Error {
        toml::to_string_pretty(&NoTomlForm { unit: () }).unwrap_err()
    }

    /// #757 review: every failure, load or save, says what to do next, and
    /// says it the same way from every caller.
    #[test]
    fn every_error_says_how_to_get_out() {
        let p = || PathBuf::from("/q/calibrator_model.toml");
        let load = [
            StateFileError::Read {
                path: p(),
                source: io_err(),
            },
            StateFileError::Parse {
                path: p(),
                source: parse_err(),
            },
            StateFileError::Invalid {
                path: p(),
                reason: "r".into(),
            },
        ];
        for e in &load {
            let m = e.user_message();
            assert!(m.starts_with("error: "), "{m}");
            assert!(m.contains("delete /q/calibrator_model.toml"), "{m}");
            assert!(m.contains("quorum calibrate"), "{m}");
        }
        let save = [
            StateFileError::InvalidComputed { reason: "r".into() },
            StateFileError::Serialize {
                what: "w",
                source: ser_err(),
            },
            StateFileError::Write {
                path: p(),
                source: io_err(),
            },
        ];
        for e in &save {
            let m = e.user_message();
            assert!(m.starts_with("error: "), "{m}");
            assert!(m.contains("quorum calibrate"), "{m}");
            assert!(
                !m.contains("delete"),
                "a save error must not say to delete: {m}"
            );
        }
    }

    /// #757 review: a write failure on one file leaves every deployed file
    /// as it was, because all temp files are staged before any rename.
    #[test]
    fn write_all_atomic_stages_every_file_before_replacing_any() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("calibrator_model.toml");
        std::fs::write(&model, "deployed").unwrap();
        // The second file's directory does not exist: its temp file cannot be
        // created, after the first one's was.
        let thresholds = dir
            .path()
            .join("missing")
            .join("calibrator_thresholds.toml");
        let err = write_all_atomic(&[(model.clone(), "new".into()), (thresholds, "new".into())])
            .unwrap_err();
        assert!(matches!(err, StateFileError::Write { .. }), "{err}");
        assert_eq!(std::fs::read_to_string(&model).unwrap(), "deployed");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "a staged temp file was left behind"
        );
    }

    /// Quorum review of #757: a symlink planted at the temp name is refused,
    /// not followed, so its target is not overwritten.
    #[cfg(unix)]
    #[test]
    fn staging_refuses_a_symlink_at_the_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "precious").unwrap();
        let tmp = dir.path().join(".calibrator_model.toml.tmp-1-1");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        let target = dir.path().join("calibrator_model.toml");
        let err = stage_at(&target, tmp.clone(), "attacker-chosen").unwrap_err();
        assert!(matches!(err, StateFileError::Write { .. }), "{err}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert!(
            tmp.symlink_metadata().is_ok(),
            "a file this call did not create was removed"
        );
    }

    #[test]
    fn write_all_atomic_replaces_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        std::fs::write(&a, "old").unwrap();
        write_all_atomic(&[(a.clone(), "new-a".into()), (b.clone(), "new-b".into())]).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new-a");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new-b");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn missing_file_is_none_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            load_toml::<toml::Table>(&dir.path().join("absent.toml"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_read_error_other_than_not_found_is_an_error() {
        // A directory where a file is expected: read_to_string fails with
        // something other than NotFound.
        let dir = tempfile::tempdir().unwrap();
        let err = load_toml::<toml::Table>(dir.path()).unwrap_err();
        assert!(matches!(err, StateFileError::Read { .. }), "{err}");
    }

    #[test]
    fn write_replaces_the_file_and_leaves_no_temp_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrator_model.toml");
        std::fs::write(&path, "old").unwrap();
        write_all_atomic(&[(path.clone(), "new".into())]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "temp file left behind");
    }

    #[test]
    fn write_failure_keeps_the_old_file_and_removes_the_temp() {
        // Renaming a file over a non-empty directory fails on every platform.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("calibrator_model.toml");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        let err = write_all_atomic(&[(target.clone(), "new".into())]).unwrap_err();
        assert!(matches!(err, StateFileError::Write { .. }), "{err}");
        assert!(target.join("keep").exists());
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "temp file left behind");
    }
}
