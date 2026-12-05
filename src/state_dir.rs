//! The one place quorum works out where its state lives (#716).
//!
//! Every piece of quorum state -- feedback, the review store, user ast-grep
//! rules, the judge cache, calibrator thresholds, context sources, the agent
//! inbox, the embedding model cache -- is a path under one directory: the
//! value of `QUORUM_HOME`, or `$HOME/.quorum` when that is unset or empty,
//! or `./.quorum` when no home is set either. A relative `QUORUM_HOME` is an
//! error for every command, decided here rather than per caller.
//!
//! Before #716 there were several resolvers. `main.rs::quorum_dir()` honoured
//! `QUORUM_HOME`; the pipeline, the daemon, the context CLI and the model cache
//! each read `HOME` themselves and did not. A CI job that pointed
//! `QUORUM_HOME` at a cached per-run directory still had its user rules and
//! judge cache come from (and go to) the runner's real home, and a developer
//! run could pick up rules from the real `~/.quorum/rules`.
//!
//! This module is now the only code that reads `HOME`, `USERPROFILE` or
//! `QUORUM_HOME`. `tests/state_dir_guard.rs` fails if a `"HOME"` literal
//! appears anywhere else under `src/`.
//!
//! The logic lives on [`StateEnv`], which takes the three values explicitly,
//! so it is tested without mutating the process environment (#497).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Overrides the state directory. Empty is treated as unset.
pub const QUORUM_HOME_ENV: &str = "QUORUM_HOME";

/// The three environment values that decide where state lives.
#[derive(Debug, Clone, Default)]
pub struct StateEnv {
    pub quorum_home: Option<OsString>,
    pub home: Option<OsString>,
    pub userprofile: Option<OsString>,
}

fn non_empty(v: &Option<OsString>) -> Option<&OsStr> {
    v.as_deref().filter(|s| !s.is_empty())
}

impl StateEnv {
    /// Read the three values from the process environment.
    ///
    /// `var_os`, not `var`: a non-UTF-8 `HOME` is a legal Unix path, and
    /// `var` would report it as unset.
    pub fn from_process() -> Self {
        Self {
            quorum_home: std::env::var_os(QUORUM_HOME_ENV),
            home: std::env::var_os("HOME"),
            userprofile: std::env::var_os("USERPROFILE"),
        }
    }

    /// `QUORUM_HOME`, if set to something non-empty.
    pub fn quorum_home_override(&self) -> Option<PathBuf> {
        non_empty(&self.quorum_home).map(PathBuf::from)
    }

    /// The user's home directory. `HOME` is canonical on Unix; on Windows
    /// `USERPROFILE` is preferred because MSYS/Git Bash set `HOME` to a
    /// mangled path. Either falls back to the other; empty counts as unset.
    pub fn user_home(&self) -> Option<PathBuf> {
        #[cfg(windows)]
        let picked = non_empty(&self.userprofile).or_else(|| non_empty(&self.home));
        #[cfg(not(windows))]
        let picked = non_empty(&self.home).or_else(|| non_empty(&self.userprofile));
        picked.map(PathBuf::from)
    }

    /// `QUORUM_HOME`, if set, checked: it must be absolute. A relative value
    /// would resolve against wherever the command ran, so two runs from two
    /// directories would use two state dirs without saying so.
    fn checked_override(&self) -> Result<Option<PathBuf>, StateDirError> {
        match self.quorum_home_override() {
            Some(dir) if !dir.is_absolute() => Err(StateDirError::RelativeQuorumHome(dir)),
            other => Ok(other),
        }
    }

    /// The state directory: `QUORUM_HOME`, else `<user home>/.quorum`, else
    /// [`NO_HOME_FALLBACK`] when no home is set at all.
    ///
    /// The fallback lives here, not at each caller: before, seven call sites
    /// each wrote their own `unwrap_or_else(|| ".quorum")` and the model cache
    /// used `.fastembed_cache` instead, so with no `HOME` the state split
    /// across two directories.
    ///
    /// Errors only on a relative `QUORUM_HOME`.
    pub fn quorum_dir(&self) -> Result<PathBuf, StateDirError> {
        if let Some(dir) = self.checked_override()? {
            return Ok(dir);
        }
        Ok(self
            .user_home()
            .map(|h| h.join(".quorum"))
            .unwrap_or_else(|| PathBuf::from(NO_HOME_FALLBACK)))
    }

    /// Like [`Self::quorum_dir`] but refuses any result that is not anchored:
    /// no home at all, or a relative home, is an error rather than a
    /// cwd-relative fallback. For `quorum context`, which writes indexes and
    /// must not scatter them across working directories.
    pub fn quorum_dir_strict(&self) -> Result<PathBuf, StateDirError> {
        if let Some(dir) = self.checked_override()? {
            return Ok(dir);
        }
        let home = self.user_home().ok_or(StateDirError::NoHome)?;
        if !home.is_absolute() {
            return Err(StateDirError::RelativeHome(home));
        }
        Ok(home.join(".quorum"))
    }
}

/// Where state goes when neither `QUORUM_HOME` nor a home directory is set.
pub const NO_HOME_FALLBACK: &str = ".quorum";

/// Why the state directory could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StateDirError {
    #[error("QUORUM_HOME must be an absolute path, got {0:?}")]
    RelativeQuorumHome(PathBuf),
    #[error("neither HOME nor USERPROFILE is set")]
    NoHome,
    #[error("HOME/USERPROFILE must be an absolute path, got {0:?}")]
    RelativeHome(PathBuf),
}

/// The state directory for this process. See [`StateEnv::quorum_dir`].
pub fn quorum_dir() -> Result<PathBuf, StateDirError> {
    StateEnv::from_process().quorum_dir()
}

/// `QUORUM_HOME` for this process, if set and non-empty.
pub fn quorum_home_override() -> Option<PathBuf> {
    StateEnv::from_process().quorum_home_override()
}

/// The user's home directory, for the few files that are the user's own and
/// not quorum state (`~/.context7_key`). Never use it to build a path under
/// `.quorum`; use [`quorum_dir`].
pub fn user_home() -> Option<PathBuf> {
    StateEnv::from_process().user_home()
}

/// User ast-grep rules: `<state>/rules/<language>/*.yml`.
pub fn user_rules_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("rules")
}

/// The judge verdict cache.
pub fn judge_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("judge_cache.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(q: Option<&str>, home: Option<&str>, up: Option<&str>) -> StateEnv {
        StateEnv {
            quorum_home: q.map(OsString::from),
            home: home.map(OsString::from),
            userprofile: up.map(OsString::from),
        }
    }

    #[test]
    fn quorum_home_wins_over_home() {
        let e = env(Some("/state"), Some("/home/u"), None);
        assert_eq!(e.quorum_dir(), Ok(PathBuf::from("/state")));
    }

    #[test]
    fn falls_back_to_home_dot_quorum() {
        let e = env(None, Some("/home/u"), None);
        assert_eq!(e.quorum_dir(), Ok(PathBuf::from("/home/u/.quorum")));
    }

    #[test]
    fn empty_quorum_home_is_unset() {
        // The MCP server used to map an empty QUORUM_HOME to a cwd-relative
        // `.quorum` while the CLI fell back to `$HOME/.quorum`, so the two
        // could read different feedback logs on one host.
        let e = env(Some(""), Some("/home/u"), None);
        assert_eq!(e.quorum_dir(), Ok(PathBuf::from("/home/u/.quorum")));
    }

    #[test]
    fn empty_home_falls_through_to_userprofile() {
        let e = env(None, Some(""), Some("/profile"));
        assert_eq!(e.quorum_dir(), Ok(PathBuf::from("/profile/.quorum")));
    }

    #[test]
    fn nothing_set_falls_back_to_one_cwd_relative_dir() {
        let fallback = Ok(PathBuf::from(NO_HOME_FALLBACK));
        assert_eq!(env(None, None, None).quorum_dir(), fallback);
        assert_eq!(env(Some(""), Some(""), Some("")).quorum_dir(), fallback);
    }

    #[test]
    fn strict_refuses_an_unanchored_result() {
        assert_eq!(
            env(None, None, None).quorum_dir_strict(),
            Err(StateDirError::NoHome)
        );
        assert_eq!(
            env(None, Some("rel"), None).quorum_dir_strict(),
            Err(StateDirError::RelativeHome(PathBuf::from("rel")))
        );
        assert_eq!(
            env(None, Some("/home/u"), None).quorum_dir_strict(),
            Ok(PathBuf::from("/home/u/.quorum"))
        );
    }

    #[test]
    fn relative_quorum_home_is_rejected_by_both_forms() {
        let e = env(Some("rel"), Some("/home/u"), None);
        let want = Err(StateDirError::RelativeQuorumHome(PathBuf::from("rel")));
        assert_eq!(e.quorum_dir(), want);
        assert_eq!(e.quorum_dir_strict(), want);
    }

    #[test]
    fn user_home_ignores_quorum_home() {
        let e = env(Some("/state"), Some("/home/u"), None);
        assert_eq!(e.user_home(), Some(PathBuf::from("/home/u")));
    }

    #[test]
    fn state_paths_are_under_the_state_dir() {
        let s = Path::new("/state");
        assert_eq!(user_rules_dir(s), PathBuf::from("/state/rules"));
        assert_eq!(
            judge_cache_path(s),
            PathBuf::from("/state/judge_cache.jsonl")
        );
    }
}
