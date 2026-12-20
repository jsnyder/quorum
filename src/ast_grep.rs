use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use ast_grep_config::{GlobalRules, RuleConfig, SerializableRuleConfig, Severity as AstSeverity};
use ast_grep_language::{LanguageExt, SupportLang};

use crate::finding::{Finding, JudgeRequirement, PrecisionTier, Severity, Source};

/// Optional metadata block that rule authors can embed in ast-grep YAML rules
/// to declare precision tier and judge requirements. Example:
///
/// ```yaml
/// metadata:
///   precision: speculative
///   judge: required
/// ```
///
/// Rules without a `metadata` block default to `precision: high, judge: skip`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RuleMetadata {
    #[serde(default)]
    pub precision: PrecisionTier,
    #[serde(default)]
    pub judge: JudgeRequirement,
    /// Suppress this rule in test files. For rules that describe a
    /// production-only hazard (`assert` stripped by `python -O`, debug logging,
    /// `console.log`), firing in `tests/` is pure noise: one 208-line Python
    /// diff produced 26 findings, all of them `assert-in-prod-code` against a
    /// test file. Bad precision trains skimming and feeds junk FP verdicts to
    /// the calibrator, so it costs more than it looks.
    #[serde(default)]
    pub skip_test_files: bool,
}

/// Why a rule file did not load.
#[derive(Debug)]
pub enum RuleFileError {
    /// A document is not a valid ast-grep rule.
    Rule(String),
    /// A document's `metadata` block is invalid (unknown precision or judge
    /// value, wrong type). Always an error, whatever the root (#820).
    /// What the YAML parser itself rejects inside the block (a duplicate
    /// key) never gets this far: it is a [`RuleFileError::Yaml`].
    Metadata(String),
    /// The file is not valid YAML (a syntax error, a duplicate key).
    /// Always an error, whatever the root (#925): ast-grep 0.51 reports one
    /// error for the whole file, so a broken metadata block could otherwise
    /// pass for "not a rule" and be skipped.
    Yaml(String),
}

/// Every rule in an ast-grep YAML rule file, each paired with its own
/// document's metadata. A file may hold several rules separated by `---`,
/// as ast-grep reads it.
///
/// The pair is made per document and travels together through the loader's
/// dedupe. Metadata parsed in a second pass and joined back by key went
/// wrong twice on #779 (Codex): keyed by id, a JavaScript and a TypeScript
/// rule sharing an id swapped metadata; keyed by (language, id), a duplicate
/// later in the file lent its metadata to the rule that won.
///
/// The file is parsed once, by ast-grep's own `from_multiple`, into the
/// `SerializableRuleConfig` documents `from_yaml_string` builds its rules
/// from, so YAML options and scalar coercion are ast-grep's (`id: 123` is the
/// string "123"). Each document's metadata is read from the `metadata` field
/// of that same parsed document, so there is nothing to pair.
///
/// An absent metadata block, or an absent key in it, is the default. An
/// invalid block (an unknown `precision` or `judge` value, a non-bool
/// `skip_test_files`) is an error in every root (#820): defaulting it ran
/// the rule without the judge requirement or tier it asked for, and before
/// #820 that hid `judge: suppress_if_matched` in a bundled rule.
///
/// # Errors
///
/// When the file does not parse as rule documents (it is not YAML, or a
/// document is not a rule document; the whole file is rejected, as
/// `from_yaml_string` does): [`RuleFileError::Metadata`] if any document
/// that can still be read has an invalid metadata block, else
/// [`RuleFileError::Rule`]. [`RuleFileError::Rule`] for a file with no rule
/// document (empty or only comments). Then, document by document,
/// [`RuleFileError::Rule`] for a rule that does not compile and
/// [`RuleFileError::Metadata`] for an invalid metadata block.
pub fn parse_rule_documents(
    yaml: &str,
    globals: &GlobalRules,
) -> Result<Vec<(RuleConfig<SupportLang>, RuleMetadata)>, RuleFileError> {
    let rule_err = |e: &dyn std::fmt::Display| RuleFileError::Rule(e.to_string());
    let documents =
        match ast_grep_config::from_multiple::<SerializableRuleConfig<SupportLang>>(yaml) {
            Ok(documents) => documents,
            // One error for the whole stream, so no document's metadata was
            // read. An invalid metadata block anywhere in the file must still
            // be the metadata error (#820).
            Err(e) => {
                if let Err(syntax) = ast_grep_config::from_multiple::<serde_value::Value>(yaml) {
                    return Err(RuleFileError::Yaml(syntax.to_string()));
                }
                return Err(match invalid_metadata_in_unparsed(yaml) {
                    Some(invalid) => RuleFileError::Metadata(invalid),
                    None => rule_err(&e),
                });
            }
        };
    // `from_multiple` skips empty documents, so an empty or comment-only file
    // is no documents and no error. Before 0.51 it did not parse.
    if documents.is_empty() {
        return Err(rule_err(&"the file holds no rule document"));
    }
    let mut out = Vec::new();
    for document in documents {
        let metadata = document.metadata.as_ref().map(rule_metadata);
        let rule = RuleConfig::try_from(document, globals).map_err(|e| rule_err(&e))?;
        let metadata = metadata
            .transpose()
            .map_err(RuleFileError::Metadata)?
            .unwrap_or_default();
        out.push((rule, metadata));
    }
    Ok(out)
}

/// Quorum's view of a rule's `metadata` block. ast-grep keeps the block as an
/// opaque map with no accessor, so it is read through its `Serialize` impl.
fn rule_metadata(block: &ast_grep_config::Metadata) -> Result<RuleMetadata, String> {
    let value = match serde_value::to_value(block).map_err(|e| e.to_string())? {
        // `Metadata` is a newtype struct around the map.
        serde_value::Value::Newtype(map) => *map,
        other => other,
    };
    value.deserialize_into().map_err(|e| e.to_string())
}

/// The first invalid `metadata` block in a file that did not parse as rule
/// documents: every document is read again as plain YAML, and each mapping's
/// `metadata` key is checked. A document that is not a mapping has none.
///
/// `None` when no block is invalid, and when the text is not YAML at all:
/// the parser gives one error for the whole stream, so a syntax error in one
/// document leaves the others unread and only the rule error is known.
fn invalid_metadata_in_unparsed(yaml: &str) -> Option<String> {
    use serde_value::Value;
    ast_grep_config::from_multiple::<Value>(yaml)
        .ok()?
        .into_iter()
        .filter_map(|document| match document {
            Value::Map(mut keys) => keys.remove(&Value::String("metadata".into())),
            _ => None,
        })
        .find_map(|block| block.deserialize_into::<Option<RuleMetadata>>().err())
        .map(|e| e.to_string())
}

/// Maximum size for a single ast-grep YAML rule file. Files exceeding this
/// are skipped with a warning instead of being read into memory. Intended
/// to prevent DoS from oversized files in the user-rules tree
/// (~/.quorum/rules/<lang>/), where the trust boundary is weaker than the
/// bundled rules tree. Largest bundled rule today is ~1.6 KiB; 1 MiB gives
/// 600x headroom for legitimate growth. See issue #120.
const MAX_RULE_FILE_BYTES: u64 = 1024 * 1024; // 1 MiB

/// Read a rule file safely: O_NOFOLLOW open (rejects symlinks at the syscall
/// boundary, eliminating TOCTOU between stat-and-read), validate via the
/// opened handle, then bounded read.
///
/// Codex review of #120 flagged the original stat-then-read design as having
/// a TOCTOU window: an attacker with write access to the rule path could
/// swap a validated regular file for a symlink (or oversized file) between
/// `symlink_metadata` and `read_to_string`. By opening with O_NOFOLLOW first
/// and validating from the resulting handle, we bind the metadata check to
/// the same inode we read.
fn read_rule_file(path: &Path) -> std::io::Result<String> {
    use std::fs::OpenOptions;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        // libc::O_NOFOLLOW: open() returns ELOOP if the final path component
        // is a symlink. Available on all Unix platforms we support.
        //
        // libc::O_NONBLOCK: open() returns immediately on FIFOs and char
        // devices instead of blocking. Without this, a malicious FIFO at
        // ~/.quorum/rules/<lang>/foo.yml would hang load_rules forever
        // waiting for a writer (quorum self-review caught this in-branch).
        // The is_file() check on the opened handle then rejects the FIFO
        // before any read.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    let file = opts.open(path)?;

    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        // FIFO, socket, char/block device, etc. (Symlinks already rejected
        // at open time on Unix; this is the residual non-regular-file case.)
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "rule path is not a regular file",
        ));
    }
    if meta.len() > MAX_RULE_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "rule file size {} exceeds cap {}",
                meta.len(),
                MAX_RULE_FILE_BYTES
            ),
        ));
    }

    // Defense in depth: bound the read to MAX_RULE_FILE_BYTES + 1 even
    // though we just stat-validated. Inode size can lie on some filesystems
    // (proc, sysfs, network FS); this guarantees we never allocate more
    // than the cap regardless.
    let mut yaml = String::new();
    file.take(MAX_RULE_FILE_BYTES + 1)
        .read_to_string(&mut yaml)?;
    Ok(yaml)
}

/// Map file extension to ast-grep SupportLang.
/// JS/JSX/MJS/CJS map to TypeScript (ast-grep uses TS grammar for JS).
/// TSX maps to Tsx (separate grammar in ast-grep).
pub fn ext_to_language(ext: &str) -> Option<SupportLang> {
    match ext {
        "ts" | "js" | "jsx" | "mjs" | "cjs" => Some(SupportLang::TypeScript),
        "tsx" => Some(SupportLang::Tsx),
        "py" => Some(SupportLang::Python),
        "rs" => Some(SupportLang::Rust),
        "yaml" | "yml" => Some(SupportLang::Yaml),
        "sh" | "bash" | "zsh" => Some(SupportLang::Bash),
        "tf" => Some(SupportLang::Hcl),
        "go" => Some(SupportLang::Go),
        _ => None,
    }
}

/// The paths in `dir`. With `strict`, an entry that cannot be read is an
/// error; otherwise it is skipped (bundled and project roots).
fn dir_entries(dir: &Path, strict: bool) -> std::io::Result<Vec<std::path::PathBuf>> {
    let entries = std::fs::read_dir(dir)?;
    if strict {
        entries.map(|e| e.map(|e| e.path())).collect()
    } else {
        Ok(entries.flatten().map(|e| e.path()).collect())
    }
}

/// Say on stderr, once per file per process, that a user rule is skipped
/// because a bundled or project rule already has its id (#145, #758).
/// `load_rules` runs once per reviewed file, so without the once this would
/// repeat for every file.
fn note_shadowed_user_rule(path: &Path, id: &str) {
    static NOTED: std::sync::Mutex<Option<HashSet<std::path::PathBuf>>> =
        std::sync::Mutex::new(None);
    let mut noted = NOTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if noted
        .get_or_insert_with(HashSet::new)
        .insert(path.to_path_buf())
    {
        eprintln!(
            "note: user rule {} is skipped: a bundled or project rule already uses id `{id}`. \
             Give it a different id to run both.",
            path.display()
        );
    }
}

/// The rules [`load_rules`] found, with each rule's metadata keyed by id.
pub type LoadedRules = (Vec<RuleConfig<SupportLang>>, HashMap<String, RuleMetadata>);

/// `BUNDLED_RULES`: every `rules/<language>/*.yml` in the source tree,
/// compiled in by `build.rs` (#604).
mod bundled {
    include!(concat!(env!("OUT_DIR"), "/bundled_rules.rs"));
}

/// The rules loaded so far, across every source [`load_rules`] reads.
#[derive(Default)]
struct RuleAccumulator {
    rules: Vec<RuleConfig<SupportLang>>,
    metadata_map: HashMap<String, RuleMetadata>,
    /// Dedup key is `(language, id)` — bundled rules legitimately reuse ids
    /// across grammars (e.g. `bind-all-interfaces` in both python and
    /// javascript). Within a single grammar, a duplicate id is the bug:
    /// ast-grep would double-fire and the user-vs-bundled override semantics
    /// would be ambiguous (#145).
    seen_ids: HashSet<(SupportLang, String)>,
    /// #758: ids loaded from the user root alone. A user rule reusing a
    /// bundled or project id keeps the #145 outcome (first seen wins, with a
    /// note); two user rules with one id is an error.
    user_ids: HashSet<(SupportLang, String)>,
    globals: GlobalRules,
}

impl RuleAccumulator {
    /// Add every rule in one rule file, `yaml`, read from `rule_path`.
    ///
    /// # Errors
    ///
    /// Only under the user root (`is_user_root`, #758): a rule that does not
    /// parse, an invalid metadata block, or an id another user rule uses.
    fn add_file(&mut self, rule_path: &Path, yaml: &str, is_user_root: bool) -> anyhow::Result<()> {
        let refuse = |why: &dyn std::fmt::Display| {
            anyhow::anyhow!(
                "cannot load user rules from {}: {why}. Fix or remove it.",
                rule_path.display()
            )
        };
        // Each document's rule and metadata come from one parse and stay
        // paired through the dedupe below (Codex on #779). #758 (CodeRabbit
        // on #779): under the user root an invalid metadata block is an
        // error; defaulting it loaded the rule without the judge requirement
        // it asked for.
        match parse_rule_documents(yaml, &self.globals) {
            Ok(parsed) => {
                for (rule, meta) in parsed {
                    // #145: dedupe by rule id across bundled+user trees.
                    // Bundled rules are added first, so a user rule colliding
                    // with a bundled id is dropped here and a note surfaces the
                    // shadow attempt. This prevents both silent-shadow bugs and
                    // double-fire on every match (one finding per duplicate
                    // rule).
                    let key = (rule.language, rule.id.clone());
                    // #758: two user rules with one id is an error; only one
                    // of them could ever run.
                    if is_user_root && !self.user_ids.insert(key.clone()) {
                        return Err(refuse(&format!(
                            "rule id `{}` is used by another user rule for {}; \
                             give one of them a different id",
                            rule.id,
                            lang_name(&rule.language)
                        )));
                    }
                    if !self.seen_ids.insert(key) {
                        // #758: a user copy of a bundled or project rule keeps
                        // the #145 outcome, but is said out loud: a
                        // tracing::warn is hidden.
                        if is_user_root {
                            note_shadowed_user_rule(rule_path, &rule.id);
                            continue;
                        }
                        tracing::warn!(
                            rule_id = %rule.id,
                            language = ?rule.language,
                            path = %rule_path.display(),
                            "ast-grep: skipping duplicate rule id within language (already loaded from another file)"
                        );
                        continue;
                    }
                    let meta_key = format!("ast-grep:{}/{}", lang_name(&rule.language), rule.id);
                    self.metadata_map.insert(meta_key, meta);
                    self.rules.push(rule);
                }
            }
            Err(RuleFileError::Metadata(e)) => {
                return Err(refuse(&format!("its metadata block is invalid: {e}")));
            }
            Err(RuleFileError::Yaml(e)) => {
                return Err(refuse(&format!("it is not valid YAML: {e}")));
            }
            Err(RuleFileError::Rule(e)) if is_user_root => {
                return Err(refuse(&format!("the rule does not parse: {e}")));
            }
            Err(RuleFileError::Rule(e)) => {
                eprintln!(
                    "ast-grep: skipping malformed rule {}: {}",
                    rule_path.display(),
                    e
                );
            }
        }
        Ok(())
    }
}

/// Load ast-grep rules from the bundled set, the project's `rules/<lang>/`,
/// and the user rules root `<user_rules_dir>/<lang>/`, in that order.
///
/// The bundled set is the source tree's `rules/<lang>/*.yml`, compiled into
/// the binary (#604); nothing reads the build checkout at runtime. The project
/// and user roots are read from disk on every call.
///
/// `user_rules_dir` is passed in rather than derived from `HOME` (#558,
/// #716): the CLI resolves it from the state dir (`QUORUM_HOME`, else
/// `~/.quorum`) via `state_dir::user_rules_dir`, and tests pass a temp dir or
/// `None`. `None` loads no user rules.
///
/// Returns the rules sorted by id, for deterministic ordering.
///
/// Bundled and project roots are lenient: a rule file that cannot be read, a
/// symlink, or a duplicate id is skipped (a malformed rule with a note on
/// stderr).
///
/// # Errors
///
/// In every root, a rule whose metadata block is invalid (an unknown
/// `precision` or `judge` value, a non-bool `skip_test_files`) is an error
/// naming the file and the value (#820).
///
/// The user rules root is strict (#758): it is the user's configuration, so
/// anything under it that would be skipped is an error naming the path. That
/// covers a root that is a symlink, not a directory, or unreadable; a
/// language directory that is a symlink or unreadable; and a rule file that
/// cannot be read (symlink, non-regular file, over the size cap), does not
/// parse, or reuses the id of another user rule. A missing root is fine and
/// loads no user rules.
///
/// A user rule that reuses a bundled or project rule's id is not an error:
/// the first-seen rule wins (#145) and a note on stderr names the skipped
/// file. A directory that is both the project's `rules/` and the user root
/// is loaded once.
pub fn load_rules(
    project_dir: &Path,
    user_rules_dir: Option<&Path>,
) -> anyhow::Result<LoadedRules> {
    load_rules_with_bundled(bundled::BUNDLED_RULES, project_dir, user_rules_dir)
}

/// [`load_rules`] with the bundled table passed in, so a test can tell the
/// embedded set apart from an empty one.
fn load_rules_with_bundled(
    bundled_rules: &[(&str, &str)],
    project_dir: &Path,
    user_rules_dir: Option<&Path>,
) -> anyhow::Result<LoadedRules> {
    let mut loaded = RuleAccumulator::default();
    // Roots already loaded, by canonical path: project `rules/` and the user
    // root can be one directory (QUORUM_HOME inside the project), and loading
    // it twice made every rule in it a "duplicate" of itself.
    let mut loaded_roots: HashSet<std::path::PathBuf> = HashSet::new();

    // #604: the bundled rules are compiled in, and come first, so they win
    // every (language, id) collision exactly as the bundled directory did
    // when it was the first root read. Lenient, as that root was.
    for (rel, yaml) in bundled_rules {
        loaded.add_file(&Path::new("<bundled>/rules").join(rel), yaml, false)?;
    }

    let project_dir_rules = project_dir.join("rules");
    let roots: Vec<&Path> = std::iter::once(project_dir_rules.as_path())
        .chain(user_rules_dir)
        .collect();

    // Strictness is decided before roots are deduplicated (Codex on #779):
    // when the project's `rules/` is the user root under another spelling
    // (QUORUM_HOME at the project, reviewed as `src/x.rs`), the project pass
    // comes first and the user pass is then skipped as already loaded, so
    // that directory must be loaded as the user root. A root that is itself
    // a symlink is never matched this way; the symlink checks below decide it.
    let is_symlink =
        |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    let user_canonical = user_rules_dir
        .filter(|u| !is_symlink(u))
        .and_then(|u| std::fs::canonicalize(u).ok());

    for rules_dir in roots {
        let is_user_root = user_rules_dir == Some(rules_dir)
            || (user_canonical.is_some()
                && !is_symlink(rules_dir)
                && std::fs::canonicalize(rules_dir).ok() == user_canonical);
        let unreadable = |e: std::io::Error| {
            anyhow::anyhow!(
                "cannot read the user rules directory {}: {e}. Fix its permissions, \
                 or move it aside to review without user rules.",
                rules_dir.display()
            )
        };
        // #120: top-level rules-root check. symlink_metadata does NOT follow
        // symlinks, unlike is_dir(). Without this, a symlink at the rules
        // root itself (e.g. ~/.quorum/rules -> /etc/) bypasses every other
        // guard. Codex review of the #120 plan flagged this gap.
        let rules_meta = match std::fs::symlink_metadata(rules_dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // #758: any other error on the user root (permission denied, a
            // path component that is a file) dropped every user rule silently.
            Err(e) if is_user_root => return Err(unreadable(e)),
            Err(_) => continue,
        };
        if rules_meta.file_type().is_symlink() {
            // #758: the #120 guard still refuses to descend, but for the
            // user root it says so and fails rather than dropping every
            // user rule behind a hidden tracing::warn.
            if is_user_root {
                anyhow::bail!(
                    "refusing the user rules directory {}: it is a symlink, and user rules \
                     are read only from a real directory (#120). Replace it with a directory.",
                    rules_dir.display()
                );
            }
            tracing::warn!(
                path = %rules_dir.display(),
                "ast-grep: skipping symlinked rules root"
            );
            continue;
        }
        if !rules_meta.file_type().is_dir() {
            if is_user_root {
                anyhow::bail!(
                    "the user rules path {} is not a directory. Replace it with a directory \
                     of <language>/*.yml rules, or remove it.",
                    rules_dir.display()
                );
            }
            continue;
        }
        // After the symlink check, so a symlinked user root is still refused
        // rather than matched to the directory it points at.
        if let Ok(canonical) = std::fs::canonicalize(rules_dir)
            && !loaded_roots.insert(canonical)
        {
            continue;
        }
        let lang_dirs = match dir_entries(rules_dir, is_user_root) {
            Ok(entries) => entries,
            // #758: a root that stats but cannot be listed (mode 000) is the
            // common form of "unreadable".
            Err(e) if is_user_root => return Err(unreadable(e)),
            Err(_) => continue,
        };
        // #758: under the user root, everything that would be skipped is an
        // error naming the path. Those are the user's rules; a hidden
        // tracing::warn dropped them with no signal.
        let refuse = |path: &Path, why: &dyn std::fmt::Display| {
            anyhow::anyhow!(
                "cannot load user rules from {}: {why}. Fix or remove it.",
                path.display()
            )
        };
        for lang_dir in lang_dirs {
            // #120: per-lang-dir symlink check. Same threat model: a symlink
            // at ~/.quorum/rules/python -> /etc/ssh/ would let read_to_string
            // exfiltrate target content if we naively descended.
            let lang_meta = match std::fs::symlink_metadata(&lang_dir) {
                Ok(m) => m,
                Err(e) if is_user_root => return Err(refuse(&lang_dir, &e)),
                Err(e) => {
                    tracing::warn!(
                        path = %lang_dir.display(),
                        error = %e,
                        "ast-grep: failed to stat lang dir; skipping"
                    );
                    continue;
                }
            };
            if lang_meta.file_type().is_symlink() {
                if is_user_root {
                    return Err(refuse(
                        &lang_dir,
                        &"it is a symlink, and user rules are read only from real directories (#120)",
                    ));
                }
                tracing::warn!(
                    path = %lang_dir.display(),
                    "ast-grep: skipping symlinked lang directory"
                );
                continue;
            }
            // A plain file beside the language dirs (README, .DS_Store) is
            // not a rule and is ignored under every root.
            if !lang_meta.file_type().is_dir() {
                continue;
            }
            let rule_entries = match dir_entries(&lang_dir, is_user_root) {
                Ok(entries) => entries,
                Err(e) if is_user_root => return Err(refuse(&lang_dir, &e)),
                Err(_) => continue,
            };
            let mut rule_files: Vec<_> = rule_entries
                .into_iter()
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e == "yml" || e == "yaml")
                        .unwrap_or(false)
                })
                .collect();
            rule_files.sort();

            for rule_path in rule_files {
                let yaml = match read_rule_file(&rule_path) {
                    Ok(y) => y,
                    Err(e) if is_user_root => return Err(refuse(&rule_path, &e)),
                    Err(e) => {
                        tracing::warn!(
                            path = %rule_path.display(),
                            error = %e,
                            "ast-grep: skipping rule file"
                        );
                        continue;
                    }
                };
                loaded.add_file(&rule_path, &yaml, is_user_root)?;
            }
        }
    }

    let RuleAccumulator {
        mut rules,
        metadata_map,
        ..
    } = loaded;
    rules.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((rules, metadata_map))
}

/// Returns the set of ast-grep languages compatible with a file extension.
/// JS/JSX/MJS/CJS are compatible with both JavaScript and TypeScript rules.
fn compatible_languages(ext: &str) -> Vec<SupportLang> {
    match ext {
        "ts" => vec![SupportLang::TypeScript],
        "tsx" => vec![SupportLang::Tsx],
        "js" | "jsx" | "mjs" | "cjs" => vec![SupportLang::JavaScript, SupportLang::TypeScript],
        "py" => vec![SupportLang::Python],
        "rs" => vec![SupportLang::Rust],
        "yaml" | "yml" => vec![SupportLang::Yaml],
        "sh" | "bash" | "zsh" => vec![SupportLang::Bash],
        "tf" => vec![SupportLang::Hcl],
        "go" => vec![SupportLang::Go],
        _ => vec![],
    }
}

/// The language names a file at `path` is scanned as, in scan order: the
/// `<lang>` of the `ast-grep:<lang>/<rule>` ids its findings carry. Empty
/// when ast-grep does not scan the extension. `stats --by-rule` uses it to
/// give a rule row without a recorded id the language a scan would have
/// recorded (#852).
pub fn rule_languages_for_path(path: &str) -> Vec<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    compatible_languages(&ext).iter().map(lang_name).collect()
}

/// Map `SupportLang` to a stable lowercase string for rule_id construction.
fn lang_name(lang: &SupportLang) -> &'static str {
    match lang {
        SupportLang::Python => "python",
        SupportLang::TypeScript => "typescript",
        SupportLang::Tsx => "tsx",
        SupportLang::JavaScript => "javascript",
        SupportLang::Rust => "rust",
        SupportLang::Bash => "bash",
        SupportLang::Yaml => "yaml",
        SupportLang::Hcl => "hcl",
        SupportLang::Go => "go",
    }
}

/// Scan source code with the given rules. Per-rule isolation: one bad rule doesn't block others.
/// Returns findings with normalized line numbers (1-indexed) and Source::Linter("ast-grep").
pub fn scan_file(
    source: &str,
    ext: &str,
    rules: &[RuleConfig<SupportLang>],
    metadata: &HashMap<String, RuleMetadata>,
    file_path: &str,
) -> Vec<Finding> {
    if source.is_empty() {
        return Vec::new();
    }

    let langs = compatible_languages(ext);
    if langs.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();

    // Group rules by language, parse once per language
    for lang in &langs {
        let lang_rules: Vec<_> = rules
            .iter()
            .filter(|r| &r.language == lang && !matches!(r.severity, AstSeverity::Off))
            .collect();
        if lang_rules.is_empty() {
            continue;
        }
        let root = lang.ast_grep(source);
        for rule in lang_rules {
            let meta_key = format!("ast-grep:{}/{}", lang_name(lang), rule.id);
            let meta = metadata.get(meta_key.as_str()).cloned().unwrap_or_default();
            if meta.skip_test_files && crate::calibrate::is_test_file_path(file_path) {
                continue;
            }
            let matches: Vec<_> = root.root().find_all(&rule.matcher).collect();
            for m in matches {
                let start_line = m.start_pos().line() as u32 + 1;
                let end_line = m.end_pos().line() as u32 + 1;
                let message = rule.get_message(&m);
                let severity = match rule.severity {
                    AstSeverity::Error => Severity::High,
                    AstSeverity::Warning => Severity::Medium,
                    AstSeverity::Info | AstSeverity::Hint => Severity::Low,
                    AstSeverity::Off => Severity::Low,
                };
                findings.push(Finding {
                    id: crate::finding::new_finding_ulid(),
                    title: format!("{}: {}", rule.id, message),
                    description: message,
                    severity,
                    category: "ast-pattern".into(),
                    source: Source::Linter("ast-grep".into()),
                    line_start: start_line,
                    line_end: end_line,
                    evidence: vec![m.text().to_string()],
                    calibrator_action: None,
                    similar_precedent: vec![],
                    canonical_pattern: None,
                    suggested_fix: None,
                    based_on_excerpt: None,
                    reasoning: None,
                    llm_confidence: None,
                    confidence: None,
                    cited_lines: None,
                    grounding_status: None,
                    grounding_confidence: None,
                    model_agreement: None,
                    rule_id: Some(meta_key.clone()),
                    judge_verdict: None,
                    judge_confidence: None,
                    precision_tier: Some(meta.precision.clone()),
                    in_diff: None,
                    originating_skill: None,
                    skill_version: None,
                    manifest_sha256: None,
                    prompt_family: None,
                    skill_run_id: None,
                    clamped_from_severity: None,
                    verify_verdict: None,
                    folded: vec![],
                });
            }
        }
    }

    findings
}

#[cfg(test)]
mod tests {
    /// The tests below predate #558 and lay user rules out as
    /// `<home>/.quorum/rules`; this keeps that layout without the loader
    /// itself knowing about `HOME`.
    fn load_with_home(
        project_dir: &Path,
        home: &Path,
    ) -> (Vec<RuleConfig<SupportLang>>, HashMap<String, RuleMetadata>) {
        let user = home.join(".quorum").join("rules");
        load_rules(project_dir, Some(&user)).expect("load_rules in a test")
    }

    /// The error `load_rules` returns for `user_root`, which must name it.
    fn user_rules_error(project_dir: &Path, user_root: &Path) -> String {
        let Err(e) = load_rules(project_dir, Some(user_root)) else {
            panic!("load_rules must fail for {}", user_root.display());
        };
        let msg = format!("{e:#}");
        assert!(
            msg.contains(&user_root.display().to_string()),
            "the error must name the user rules path; got: {msg}"
        );
        msg
    }

    use super::*;
    use ast_grep_config::from_yaml_string;

    /// The metadata of the single rule in `yaml`, parsed strictly.
    fn metadata_of(yaml: &str) -> RuleMetadata {
        let Ok(mut docs) = parse_rule_documents(yaml, &GlobalRules::default()) else {
            panic!("the rule and its metadata must parse");
        };
        assert_eq!(docs.len(), 1);
        docs.remove(0).1
    }

    /// #758: only NotFound on the user rules root means "no user rules".
    /// A root under a regular file fails `symlink_metadata` with ENOTDIR,
    /// which used to drop every user rule with no signal.
    #[test]
    fn user_rules_root_stat_error_other_than_not_found_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        let root = file.join("rules");

        let Err(err) = load_rules(tmp.path(), Some(&root)) else {
            panic!("an unreadable user rules root must be an error");
        };
        assert!(
            err.to_string()
                .contains("cannot read the user rules directory"),
            "got: {err}"
        );

        let missing = tmp.path().join("no-such-rules");
        assert!(
            load_rules(tmp.path(), Some(&missing)).is_ok(),
            "a missing user rules root loads no user rules"
        );
    }

    /// The silent-failure candidates of #759/#760. Recall rules: the judge
    /// decides whether a discarded error matters, so each is speculative.
    const SILENT_FAILURE_RUST_RULES: [&str; 6] = [
        "err-arm-swallowed",
        "err-arm-warn-only",
        "filter-map-ok",
        "if-let-ok-no-else",
        "let-underscore-result",
        "unwrap-or-default-on-fallible",
    ];

    /// Prod-only rules must not fire in test files. `assert-in-prod-code`
    /// produced 26 of 26 surfaced findings on one real Python diff, every one
    /// against `tests/test_*.py`. Precision that bad trains skimming and feeds
    /// junk FP verdicts into the calibrator.
    #[test]
    fn skip_test_files_suppresses_prod_only_rule_in_tests() {
        let yaml = r#"
id: assert-in-prod-code
language: Python
severity: hint
message: "assert is stripped by python -O"
rule:
  kind: assert_statement
"#;
        let rules = vec![
            from_yaml_string::<SupportLang>(yaml, &Default::default())
                .unwrap()
                .pop()
                .unwrap(),
        ];
        let mut metadata = HashMap::new();
        metadata.insert(
            "ast-grep:python/assert-in-prod-code".to_owned(),
            RuleMetadata {
                skip_test_files: true,
                ..Default::default()
            },
        );
        let src = "def f():\n    assert True\n";

        let in_tests = scan_file(src, "py", &rules, &metadata, "tests/test_thing.py");
        assert!(
            in_tests.is_empty(),
            "prod-only rule must not fire in a test file, got {in_tests:?}"
        );

        let in_prod = scan_file(src, "py", &rules, &metadata, "src/thing.py");
        assert_eq!(
            in_prod.len(),
            1,
            "the same rule must still fire in production code"
        );
    }

    /// Without the flag, behaviour is unchanged -- rules fire everywhere.
    #[test]
    fn rules_without_skip_test_files_still_fire_in_tests() {
        let yaml = r#"
id: assert-in-prod-code
language: Python
severity: hint
message: "assert is stripped by python -O"
rule:
  kind: assert_statement
"#;
        let rules = vec![
            from_yaml_string::<SupportLang>(yaml, &Default::default())
                .unwrap()
                .pop()
                .unwrap(),
        ];
        let findings = scan_file(
            "def f():\n    assert True\n",
            "py",
            &rules,
            &HashMap::new(),
            "tests/test_thing.py",
        );
        assert_eq!(findings.len(), 1, "default must be unchanged");
    }

    // ── Smoke tests: verify crate API works ──

    #[test]
    fn smoke_load_bundled_rule_from_yaml() {
        let yaml = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/as-any-cast.yml"
        ))
        .unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, "as-any-cast");
    }

    #[test]
    fn smoke_js_parses_as_typescript() {
        let lang: SupportLang = "typescript".parse().unwrap();
        let root = lang.ast_grep("const x = 1 as any;");
        let node = root.root();
        assert!(node.text().contains("as any"));
    }

    #[test]
    fn smoke_rule_matches_source() {
        let yaml = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/as-any-cast.yml"
        ))
        .unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();
        let lang: SupportLang = "typescript".parse().unwrap();
        let root = lang.ast_grep("const x = 1 as any;");
        let matches: Vec<_> = root.root().find_all(&rules[0].matcher).collect();
        assert!(
            !matches.is_empty(),
            "as-any-cast rule should match `1 as any`"
        );
    }

    #[test]
    fn smoke_rule_no_match() {
        let yaml = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/as-any-cast.yml"
        ))
        .unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();
        let lang: SupportLang = "typescript".parse().unwrap();
        let root = lang.ast_grep("const x: number = 1;");
        let matches: Vec<_> = root.root().find_all(&rules[0].matcher).collect();
        assert!(
            matches.is_empty(),
            "as-any-cast should NOT match clean code"
        );
    }

    // ── ext_to_language tests (ported from linter.rs) ──

    #[test]
    fn ext_to_language_typescript_variants() {
        assert_eq!(ext_to_language("ts"), Some(SupportLang::TypeScript));
        assert_eq!(ext_to_language("tsx"), Some(SupportLang::Tsx));
        assert_eq!(ext_to_language("js"), Some(SupportLang::TypeScript));
        assert_eq!(ext_to_language("jsx"), Some(SupportLang::TypeScript));
        assert_eq!(ext_to_language("mjs"), Some(SupportLang::TypeScript));
        assert_eq!(ext_to_language("cjs"), Some(SupportLang::TypeScript));
    }

    #[test]
    fn ext_to_language_other_languages() {
        assert_eq!(ext_to_language("py"), Some(SupportLang::Python));
        assert_eq!(ext_to_language("rs"), Some(SupportLang::Rust));
        assert_eq!(ext_to_language("yaml"), Some(SupportLang::Yaml));
        assert_eq!(ext_to_language("yml"), Some(SupportLang::Yaml));
        assert_eq!(ext_to_language("sh"), Some(SupportLang::Bash));
        assert_eq!(ext_to_language("bash"), Some(SupportLang::Bash));
        assert_eq!(ext_to_language("zsh"), Some(SupportLang::Bash));
    }

    #[test]
    fn ext_to_language_hcl() {
        assert_eq!(ext_to_language("tf"), Some(SupportLang::Hcl));
    }

    /// #694: `.go` had no mapping, so all 18 bundled Go rules loaded and never
    /// ran.
    #[test]
    fn ext_to_language_go() {
        assert_eq!(ext_to_language("go"), Some(SupportLang::Go));
        assert_eq!(compatible_languages("go"), vec![SupportLang::Go]);
        assert_eq!(lang_name(&SupportLang::Go), "go");
    }

    #[test]
    fn ext_to_language_unsupported() {
        assert_eq!(ext_to_language("c"), None);
        assert_eq!(ext_to_language(""), None);
    }

    // ── load_rules tests ──

    #[test]
    fn load_rules_from_bundled_dir() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, _metadata) = load_with_home(&project_dir, fake_home.path());
        assert!(!rules.is_empty(), "should load bundled rules from rules/");
    }

    /// The `(language, id)` keys of every rule in the source tree's
    /// `rules/<lang>/*.yml`, read from disk: what the embedded set must equal.
    fn on_disk_bundled_rule_keys() -> std::collections::BTreeSet<String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("rules");
        let mut keys = std::collections::BTreeSet::new();
        for lang in std::fs::read_dir(&root).unwrap() {
            let lang = lang.unwrap().path();
            if !lang.is_dir() {
                continue;
            }
            for file in std::fs::read_dir(&lang).unwrap() {
                let file = file.unwrap().path();
                if !file.is_file() || file.extension().is_none_or(|e| e != "yml" && e != "yaml") {
                    continue;
                }
                let yaml = std::fs::read_to_string(&file).unwrap();
                // Lenient, as the loader reads bundled rules: one bundled rule
                // (`unwrap-after-infallible`, `judge: suppress_if_matched`)
                // has a metadata block that only parses leniently.
                let Ok(docs) = parse_rule_documents(&yaml, &GlobalRules::default()) else {
                    panic!("bundled rule {} must parse", file.display());
                };
                for (rule, _) in docs {
                    keys.insert(format!(
                        "ast-grep:{}/{}",
                        lang_name(&rule.language),
                        rule.id
                    ));
                }
            }
        }
        keys
    }

    /// #604: with no project `rules/` and no user rules, the loader still has
    /// the whole bundled set, and it is exactly the source tree's: same count,
    /// same `(language, id)` keys. The expected set is read from `rules/` at
    /// test time, so it cannot go stale.
    #[test]
    fn bundled_rules_load_with_no_rules_on_disk_and_match_the_source_tree() {
        let empty_project = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_rules(empty_project.path(), None).unwrap();
        let expected = on_disk_bundled_rule_keys();
        let loaded: std::collections::BTreeSet<String> = metadata.keys().cloned().collect();
        assert_eq!(loaded, expected, "embedded rules differ from rules/");
        assert_eq!(rules.len(), expected.len(), "one loaded rule per key");
        assert!(
            !expected.is_empty(),
            "the source tree must have bundled rules"
        );
    }

    /// #604: the bundled set still wins a `(language, id)` collision with a
    /// user rule (#145), now that it is compiled in rather than a root on
    /// disk, and a user rule with a new id still loads beside it.
    #[test]
    fn user_rules_still_dedup_against_the_embedded_set() {
        let empty_project = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let user_ts = user.path().join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        std::fs::write(
            user_ts.join("shadow.yml"),
            ts_rule("bare-catch", "metadata:\n  precision: speculative\n"),
        )
        .unwrap();
        std::fs::write(user_ts.join("extra.yml"), ts_rule("user-only-604", "")).unwrap();

        let (rules, metadata) = load_rules(empty_project.path(), Some(user.path())).unwrap();
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids.iter().filter(|id| **id == "bare-catch").count(), 1);
        assert!(
            ids.contains(&"user-only-604"),
            "a new user rule still loads"
        );
        assert_eq!(
            metadata["ast-grep:typescript/bare-catch"].precision,
            PrecisionTier::default(),
            "the bundled rule, not the user copy, must win the id"
        );
    }

    #[test]
    fn load_rules_from_user_dir() {
        let empty_project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_rules_dir = home.path().join(".quorum").join("rules").join("typescript");
        std::fs::create_dir_all(&user_rules_dir).unwrap();
        let rule_yaml = r#"id: user-test-rule
language: TypeScript
severity: warning
message: test rule
rule:
  pattern: console.log($$$ARGS)
"#;
        std::fs::write(user_rules_dir.join("user-test.yml"), rule_yaml).unwrap();
        let (rules, _metadata) = load_with_home(empty_project.path(), home.path());
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"user-test-rule"), "should include user rule");
        assert!(rules.len() > 1, "should also include bundled rules");
    }

    #[test]
    fn load_rules_additive_bundled_and_user() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let home = tempfile::tempdir().unwrap();
        let user_rules_dir = home.path().join(".quorum").join("rules").join("typescript");
        std::fs::create_dir_all(&user_rules_dir).unwrap();
        let rule_yaml = r#"id: user-extra-rule
language: TypeScript
severity: warning
message: extra rule
rule:
  pattern: console.log($$$ARGS)
"#;
        std::fs::write(user_rules_dir.join("extra.yml"), rule_yaml).unwrap();
        let (rules, _metadata) = load_with_home(&project_dir, home.path());
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"as-any-cast"), "should include bundled rule");
        assert!(ids.contains(&"user-extra-rule"), "should include user rule");
    }

    #[test]
    fn load_rules_malformed_yaml_skipped() {
        let project = tempfile::tempdir().unwrap();
        let rules_dir = project.path().join("rules").join("typescript");
        std::fs::create_dir_all(&rules_dir).unwrap();
        // Valid YAML that is not an ast-grep rule (a semgrep rule file has
        // this shape): skipped, so a repository's unrelated `rules/` folder
        // does not stop its review.
        std::fs::write(
            rules_dir.join("bad.yml"),
            "rules:\n  - id: semgrep-shaped\n    pattern: foo($X)\n",
        )
        .unwrap();
        let good_yaml = r#"id: good-rule
language: TypeScript
severity: warning
message: good rule
rule:
  pattern: console.log($$$ARGS)
"#;
        std::fs::write(rules_dir.join("good.yml"), good_yaml).unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, _metadata) = load_with_home(project.path(), fake_home.path());
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"good-rule"), "should keep good rule");
        assert!(!ids.contains(&"bad"), "should skip bad rule");
    }

    /// #758: under the user root a rule that does not parse is the user's
    /// configuration failing, not something to skip.
    #[test]
    fn load_rules_refuses_malformed_user_rule() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        std::fs::write(user_ts.join("bad.yml"), "not: valid: yaml: rule:").unwrap();

        let err = user_rules_error(project.path(), &home.path().join("rules"));
        assert!(err.contains("bad.yml"), "got: {err}");
    }

    /// A project rule file that is not valid YAML fails the load in every
    /// root (#925). ast-grep 0.51's parser returns one error for the whole
    /// file, so a duplicate key inside `metadata`, or invalid metadata beside
    /// a syntax error in another document, could no longer be told apart
    /// from "not a rule" and was skipped with a stderr line.
    #[test]
    fn load_rules_refuses_project_rule_file_that_is_not_yaml() {
        for (file, yaml) in [
            ("syntax.yml", "not: valid: yaml: rule:".to_string()),
            (
                "dup-meta.yml",
                ts_rule(
                    "dup-meta",
                    "metadata:\n  precision: speculative\n  precision: high\n",
                ),
            ),
            (
                "meta-and-syntax.yml",
                format!(
                    "{}---\nid: b\nrule: {{ pattern: [unclosed\n",
                    ts_rule("meta-a", "metadata:\n  precision: sometimes\n")
                ),
            ),
        ] {
            let project = tempfile::tempdir().unwrap();
            let project_ts = project.path().join("rules").join("typescript");
            std::fs::create_dir_all(&project_ts).unwrap();
            std::fs::write(project_ts.join(file), yaml).unwrap();
            let Err(e) = load_rules(project.path(), None) else {
                panic!("{file}: a rule file that is not valid YAML must fail the load");
            };
            let msg = format!("{e:#}");
            assert!(msg.contains(file), "must name the file: {msg}");
        }
    }

    fn ts_rule(id: &str, metadata: &str) -> String {
        format!(
            "id: {id}\nlanguage: TypeScript\nseverity: warning\nmessage: m\n\
             rule:\n  pattern: eval($$$A)\n{metadata}"
        )
    }

    /// CodeRabbit on #779: a user rule whose metadata block is invalid had
    /// the whole block defaulted (precision high, judge skip), so it loaded
    /// without the judge requirement it asked for. Under the user root that
    /// is an error naming the file.
    #[test]
    fn load_rules_refuses_user_rule_with_invalid_metadata() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        std::fs::write(
            user_ts.join("odd.yml"),
            ts_rule(
                "odd-meta",
                "metadata:\n  precision: nonsense\n  judge: required\n",
            ),
        )
        .unwrap();

        let err = user_rules_error(project.path(), &home.path().join("rules"));
        assert!(
            err.contains("odd.yml") && err.contains("metadata"),
            "got: {err}"
        );
    }

    /// #820: outside the user root an invalid metadata block used to be
    /// defaulted (judge skip), which hid `judge: suppress_if_matched` in a
    /// bundled rule. A project rule with an unknown `judge` or `precision`
    /// value is now a load error naming the file and the value.
    #[test]
    fn load_rules_refuses_project_rule_with_unknown_metadata_value() {
        for (file, block, value) in [
            (
                "odd-judge.yml",
                "metadata:\n  judge: suppress_if_matched\n",
                "suppress_if_matched",
            ),
            (
                "odd-tier.yml",
                "metadata:\n  precision: sometimes\n",
                "sometimes",
            ),
        ] {
            let project = tempfile::tempdir().unwrap();
            let project_ts = project.path().join("rules").join("typescript");
            std::fs::create_dir_all(&project_ts).unwrap();
            std::fs::write(project_ts.join(file), ts_rule("project-odd", block)).unwrap();
            let Err(e) = load_rules(project.path(), None) else {
                panic!("{file}: an unknown metadata value must fail the load");
            };
            let msg = format!("{e:#}");
            assert!(msg.contains(file), "must name the file: {msg}");
            assert!(msg.contains(value), "must name the value: {msg}");
        }
    }

    /// #820: every bundled rule's metadata parses strictly, and every key in
    /// it is one `RuleMetadata` reads, so nothing a bundled rule declares is
    /// silently defaulted (serde ignores an unknown key).
    #[test]
    fn every_bundled_rule_metadata_parses_with_no_defaulting() {
        use serde::Deserialize;
        const KNOWN: &[&str] = &["precision", "judge", "skip_test_files"];
        let rules_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("rules");
        let mut with_metadata = 0;
        for lang in std::fs::read_dir(&rules_dir).unwrap() {
            let lang = lang.unwrap().path();
            if !lang.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(&lang).unwrap() {
                let path = entry.unwrap().path();
                if !matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("yml" | "yaml")
                ) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                if let Err(RuleFileError::Metadata(e)) =
                    parse_rule_documents(&text, &GlobalRules::default())
                {
                    panic!("{}: invalid metadata: {e}", path.display());
                }
                for doc in serde_yaml::Deserializer::from_str(&text) {
                    let v = serde_yaml::Value::deserialize(doc).unwrap();
                    let Some(meta) = v.get("metadata") else {
                        continue;
                    };
                    with_metadata += 1;
                    // Independent of the loader: the block itself deserializes.
                    if let Err(e) = serde_yaml::from_value::<RuleMetadata>(meta.clone()) {
                        panic!("{}: invalid metadata: {e}", path.display());
                    }
                    let Some(map) = meta.as_mapping() else {
                        panic!("{}: metadata is not a mapping", path.display());
                    };
                    for key in map.keys() {
                        let key = key.as_str().unwrap_or_default();
                        assert!(
                            KNOWN.contains(&key),
                            "{}: metadata key `{key}` is not read by RuleMetadata",
                            path.display()
                        );
                    }
                }
            }
        }
        assert!(
            with_metadata >= 16,
            "only {with_metadata} bundled rules carry metadata"
        );
    }

    /// Valid user metadata is applied; absent metadata keeps the defaults.
    #[test]
    fn rule_metadata_is_applied_or_defaulted_when_absent() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        std::fs::write(
            user_ts.join("judged.yml"),
            ts_rule(
                "user-judged",
                "metadata:\n  precision: speculative\n  judge: required\n",
            ),
        )
        .unwrap();
        std::fs::write(user_ts.join("plain.yml"), ts_rule("user-plain", "")).unwrap();

        let Ok((_, meta)) = load_rules(project.path(), Some(&home.path().join("rules"))) else {
            panic!("valid and absent metadata must load");
        };
        let judged = &meta["ast-grep:typescript/user-judged"];
        assert_eq!(judged.judge, JudgeRequirement::Required);
        assert_eq!(judged.precision, PrecisionTier::Speculative);
        let plain = &meta["ast-grep:typescript/user-plain"];
        assert_eq!(plain.judge, JudgeRequirement::Skip);
        assert_eq!(plain.precision, PrecisionTier::High);
    }

    /// Codex on #779: rules are built by ast-grep's own deserializer, so its
    /// scalar coercion is unchanged. Going through `serde_yaml::Value` first
    /// rejected an unquoted numeric id (`id: 123`), which ast-grep reads as
    /// the string "123": project rules were skipped, user rules exited 3.
    #[test]
    fn a_numeric_rule_id_loads_as_ast_grep_reads_it() {
        let rule = |id: &str| {
            format!(
                "id: {id}\nlanguage: TypeScript\nseverity: warning\nmessage: m\n\
                 rule:\n  pattern: eval($$$A)\nmetadata:\n  skip_test_files: true\n"
            )
        };
        let project = tempfile::tempdir().unwrap();
        let project_ts = project.path().join("rules").join("typescript");
        std::fs::create_dir_all(&project_ts).unwrap();
        std::fs::write(project_ts.join("num.yml"), rule("123")).unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        std::fs::write(user_ts.join("num.yml"), rule("456")).unwrap();

        let Ok((rules, meta)) = load_rules(project.path(), Some(&home.path().join("rules"))) else {
            panic!("a numeric rule id must load, as it does in ast-grep");
        };
        for id in ["123", "456"] {
            assert!(rules.iter().any(|r| r.id == id), "rule {id} must load");
            assert!(
                meta[&format!("ast-grep:typescript/{id}")].skip_test_files,
                "rule {id} keeps its own metadata"
            );
        }
    }

    /// A TypeScript rule document with `extra` appended, for the rule-file
    /// edge tests below.
    fn ts_rule_document(id: &str, extra: &str) -> String {
        format!(
            "id: {id}\nlanguage: TypeScript\nseverity: warning\nmessage: m\n\
             rule:\n  pattern: eval($$$A)\n{extra}"
        )
    }

    /// The rule-file error for `yaml`, which must be a [`RuleFileError::Rule`].
    fn rule_error(yaml: &str) -> String {
        match parse_rule_documents(yaml, &GlobalRules::default()) {
            Err(RuleFileError::Rule(e)) => e,
            Err(RuleFileError::Metadata(e)) => panic!("expected a rule error, got metadata: {e}"),
            Err(RuleFileError::Yaml(e)) => panic!("expected a rule error, got not-YAML: {e}"),
            Ok(rules) => panic!("expected a rule error, got {} rule(s)", rules.len()),
        }
    }

    /// Part of #922: what ast-grep 0.51 rejects in a rule file that 0.45
    /// loaded. These are upstream's rules, pinned so the next engine bump
    /// cannot move them unseen. Each error names what is wrong.
    #[test]
    fn ast_grep_0_51_rejects_what_it_cannot_honour_in_a_rule_file() {
        // A top-level key no field reads: 0.45 ignored it, so a misspelt
        // `constraints` loaded as a rule with no constraints.
        let e = rule_error(&ts_rule_document("r", "constrants:\n  A:\n    regex: x\n"));
        assert!(e.contains("unknown field `constrants`"), "{e}");
        // A language this build has no grammar for: 0.45 panicked on it.
        let e = rule_error(&ts_rule_document("r", "").replace("TypeScript", "Java"));
        assert!(e.contains("Java is not supported"), "{e}");
        // A null where a string is required: 0.45 read `~` as the text "~".
        let e = rule_error(&ts_rule_document("~", ""));
        assert!(e.contains("cannot deserialize null into string"), "{e}");
        // A YAML tag ast-grep does not know: 0.45 dropped the tag. The
        // parser rejects it, so it is the not-YAML error, fatal in every
        // root (#925).
        match parse_rule_documents(
            &ts_rule_document("r", "note: !secret x\n"),
            &GlobalRules::default(),
        ) {
            Err(RuleFileError::Yaml(e)) => assert!(e.contains("unsupported tag `!secret`"), "{e}"),
            other => panic!("expected the not-YAML error, got {:?}", other.err()),
        }
    }

    /// Part of #922: what 0.51 reads that 0.45 refused. An empty document
    /// (a trailing `---`, a comment between two separators) is skipped, as
    /// the ast-grep CLI does, and a byte-order mark is not part of the text.
    #[test]
    fn empty_documents_and_a_byte_order_mark_do_not_cost_a_file_its_rules() {
        let ids = |yaml: &str| -> Vec<String> {
            match parse_rule_documents(yaml, &GlobalRules::default()) {
                Ok(rules) => rules.into_iter().map(|(rule, _)| rule.id.clone()).collect(),
                Err(e) => panic!("must load: {e:?}\n{yaml}"),
            }
        };
        let (a, b) = (ts_rule_document("a", ""), ts_rule_document("b", ""));
        assert_eq!(ids(&format!("{a}---\n")), ["a"]);
        assert_eq!(
            ids(&format!("{a}---\n# nothing here\n---\n{b}")),
            ["a", "b"]
        );
        assert_eq!(ids(&format!("{}{a}", '\u{feff}')), ["a"]);
    }

    /// A rule file that holds no rule at all (empty, or only comments) is an
    /// error, as it was before 0.51: `from_multiple` returns no documents for
    /// it, and loading "zero rules" from a user's rule file without a word
    /// would hide a file that was truncated or never filled in.
    #[test]
    fn a_rule_file_with_no_rule_in_it_is_an_error() {
        for yaml in ["", "\n", "# to do\n", "---\n", "---\n# to do\n---\n"] {
            let e = rule_error(yaml);
            assert!(e.contains("no rule"), "{yaml:?}: {e}");
        }
    }

    /// #820 holds across the engine bump: an invalid metadata value is a
    /// metadata error (fatal in every root) even when another document of the
    /// file is not a rule at all. `from_multiple` fails the whole stream on
    /// that document, so the metadata is read in a second, untyped pass.
    #[test]
    fn invalid_metadata_is_a_metadata_error_even_beside_a_document_that_is_not_a_rule() {
        let bad_metadata = ts_rule_document("r", "metadata:\n  precision: odd\n");
        for yaml in [
            format!("{bad_metadata}---\njust: text\n"),
            format!("just: text\n---\n{bad_metadata}"),
            // CodeRabbit on #925: a sibling that is not even a mapping.
            format!("{bad_metadata}---\n42\n"),
            format!("- a\n- b\n---\n{bad_metadata}"),
        ] {
            match parse_rule_documents(&yaml, &GlobalRules::default()) {
                Err(RuleFileError::Metadata(e)) => assert!(e.contains("odd"), "{e}"),
                other => panic!(
                    "expected a metadata error, got {:?}",
                    other.map(|v| v.len())
                ),
            }
        }
        // A block that is not a mapping is invalid metadata, not a bad rule.
        let not_a_mapping = ts_rule_document("r", "metadata: text\n");
        assert!(matches!(
            parse_rule_documents(&not_a_mapping, &GlobalRules::default()),
            Err(RuleFileError::Metadata(_))
        ));
        // With valid metadata the same file is a rule error, as before.
        let fine = ts_rule_document("r", "metadata:\n  precision: high\n");
        let e = rule_error(&format!("{fine}---\njust: text\n"));
        assert!(e.contains("missing field `language`"), "{e}");
        // So is one with an empty metadata block, which is the default.
        let empty = ts_rule_document("r", "metadata:\n");
        rule_error(&format!("{empty}---\n42\n"));
    }

    /// Codex on #779: with the same (language, id) twice in one file, the
    /// first rule is kept (#145) but metadata parsed in a second pass and
    /// joined back by key came from the last document, so the discarded
    /// duplicate's `skip_test_files: true` silenced the rule that won. Each
    /// document is parsed once into its (rule, metadata) pair.
    #[test]
    fn a_duplicate_rule_in_one_file_does_not_lend_its_metadata_to_the_winner() {
        let project = tempfile::tempdir().unwrap();
        let ts = project.path().join("rules").join("typescript");
        std::fs::create_dir_all(&ts).unwrap();
        let first = ts_rule("twice-in-file", "");
        let second = ts_rule("twice-in-file", "metadata:\n  skip_test_files: true\n");
        std::fs::write(ts.join("dup.yml"), format!("{first}---\n{second}")).unwrap();
        let home = tempfile::tempdir().unwrap();

        let (rules, meta) = load_with_home(project.path(), home.path());

        assert_eq!(rules.iter().filter(|r| r.id == "twice-in-file").count(), 1);
        assert!(
            !meta["ast-grep:typescript/twice-in-file"].skip_test_files,
            "the first document's rule won, so its (absent) metadata applies"
        );
        let findings = scan_file("eval(x);\n", "ts", &rules, &meta, "tests/a.test.ts");
        assert!(
            findings.iter().any(|f| f.title.contains("twice-in-file")),
            "the winning rule still fires in test files"
        );
    }

    /// Codex on #779: one id may name a rule per language (#145 dedupes by
    /// language and id), so metadata keyed by id alone let the last document
    /// overwrite the first, and both rules got it. Each keeps its own, under
    /// the lenient (project) and strict (user) parsers alike.
    #[test]
    fn same_id_rules_in_two_languages_keep_their_own_metadata() {
        let file = |id: &str| {
            format!(
                "id: {id}\nlanguage: JavaScript\nseverity: warning\nmessage: m\n\
                 rule:\n  pattern: eval($$$A)\n\
                 ---\n\
                 id: {id}\nlanguage: TypeScript\nseverity: warning\nmessage: m\n\
                 rule:\n  pattern: eval($$$A)\nmetadata:\n  skip_test_files: true\n"
            )
        };
        let project = tempfile::tempdir().unwrap();
        let project_js = project.path().join("rules").join("javascript");
        std::fs::create_dir_all(&project_js).unwrap();
        std::fs::write(project_js.join("both.yml"), file("shared-proj")).unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_js = home.path().join("rules").join("javascript");
        std::fs::create_dir_all(&user_js).unwrap();
        std::fs::write(user_js.join("both.yml"), file("shared-user")).unwrap();

        let Ok((_, meta)) = load_rules(project.path(), Some(&home.path().join("rules"))) else {
            panic!("same-id rules in two languages must load");
        };
        for id in ["shared-proj", "shared-user"] {
            assert!(
                !meta[&format!("ast-grep:javascript/{id}")].skip_test_files,
                "{id}: the JavaScript rule has no metadata and must not get TypeScript's"
            );
            assert!(
                meta[&format!("ast-grep:typescript/{id}")].skip_test_files,
                "{id}: the TypeScript rule keeps its own metadata"
            );
        }
    }

    /// Codex on #779: a rule file may hold several rules separated by `---`
    /// (ast-grep reads every document). Metadata was parsed as one document,
    /// so such a user file failed with exit 3 even with no metadata at all.
    /// Each document's metadata belongs to its own rule.
    #[test]
    fn a_multi_document_user_rule_file_loads_each_rule_with_its_own_metadata() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        let first = ts_rule("multi-eval", "metadata:\n  judge: required\n");
        let second = "id: multi-alert\nlanguage: TypeScript\nseverity: warning\nmessage: m\n\
                      rule:\n  pattern: alert($$$A)\n";
        std::fs::write(user_ts.join("two.yml"), format!("{first}---\n{second}")).unwrap();

        let Ok((rules, meta)) = load_rules(project.path(), Some(&home.path().join("rules"))) else {
            panic!("a multi-document user rule file must load");
        };
        assert_eq!(
            meta["ast-grep:typescript/multi-eval"].judge,
            JudgeRequirement::Required,
            "the first document's metadata belongs to the first rule"
        );
        assert_eq!(
            meta["ast-grep:typescript/multi-alert"].judge,
            JudgeRequirement::Skip,
            "the second rule has no metadata of its own"
        );
        let findings = scan_file("eval(x);\nalert(y);\n", "ts", &rules, &meta, "src/a.ts");
        for id in ["multi-eval", "multi-alert"] {
            assert!(
                findings.iter().any(|f| f.title.contains(id)),
                "{id} must fire; got {:?}",
                findings.iter().map(|f| &f.title).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn load_rules_missing_rules_dir_returns_empty_project_and_user() {
        let empty = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, _metadata) = load_with_home(empty.path(), fake_home.path());
        let bundled_count = rules.len();
        assert!(bundled_count > 0, "bundled rules should always load");
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let (baseline, _) = load_with_home(&project_dir, fake_home.path());
        assert_eq!(rules.len(), baseline.len(), "no extra rules beyond bundled");
    }

    #[test]
    fn load_rules_deterministic_order() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules1, _meta1) = load_with_home(&project_dir, fake_home.path());
        let (rules2, _meta2) = load_with_home(&project_dir, fake_home.path());
        let ids1: Vec<&str> = rules1.iter().map(|r| r.id.as_str()).collect();
        let ids2: Vec<&str> = rules2.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids1, ids2, "rule ordering should be deterministic");
    }

    // ── scan_file tests ──

    #[test]
    fn scan_file_finds_match() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let findings = scan_file("const x = 1 as any;", "ts", &rules, &metadata, "src/lib.rs");
        assert!(!findings.is_empty(), "should find as-any-cast");
        let f = &findings[0];
        assert!(f.title.contains("as-any-cast"));
        assert_eq!(f.source, Source::Linter("ast-grep".into()));
        assert_eq!(f.category, "maintainability");
    }

    #[test]
    fn scan_file_severity_mapping() {
        let yaml = r#"id: hint-rule
language: TypeScript
severity: hint
message: just a hint
rule:
  pattern: console.log($$$ARGS)
"#;
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(yaml, &GlobalRules::default()).unwrap();
        let findings = scan_file(
            "console.log('hello');",
            "ts",
            &rules,
            &HashMap::new(),
            "src/lib.rs",
        );
        assert_eq!(findings[0].severity, Severity::Low);
    }

    #[test]
    fn scan_file_error_severity() {
        let yaml = r#"id: error-rule
language: TypeScript
severity: error
message: critical issue
rule:
  pattern: eval($$$ARGS)
"#;
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(yaml, &GlobalRules::default()).unwrap();
        let findings = scan_file("eval('code');", "ts", &rules, &HashMap::new(), "src/lib.rs");
        assert_eq!(findings[0].severity, Severity::High);
    }

    #[test]
    fn scan_file_line_numbers_one_indexed() {
        let yaml = r#"id: line-test
language: TypeScript
severity: warning
message: found it
rule:
  pattern: eval($$$ARGS)
"#;
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(yaml, &GlobalRules::default()).unwrap();
        let source = "const a = 1;\nconst b = 2;\neval('code');\n";
        let findings = scan_file(source, "ts", &rules, &HashMap::new(), "src/lib.rs");
        assert_eq!(
            findings[0].line_start, 3,
            "line numbers should be 1-indexed"
        );
    }

    #[test]
    fn scan_file_unsupported_extension_returns_empty() {
        let rules = vec![];
        let findings = scan_file("some code", "go", &rules, &HashMap::new(), "src/lib.rs");
        assert!(findings.is_empty());
    }

    #[test]
    fn scan_file_empty_source_returns_empty() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let findings = scan_file("", "ts", &rules, &metadata, "src/lib.rs");
        assert!(findings.is_empty());
    }

    #[test]
    fn scan_file_finding_has_evidence() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let findings = scan_file("const x = 1 as any;", "ts", &rules, &metadata, "src/lib.rs");
        assert!(!findings.is_empty());
        assert!(
            !findings[0].evidence.is_empty(),
            "findings should include evidence text"
        );
    }

    #[test]
    fn scan_file_source_is_ast_grep_linter() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let findings = scan_file("const x = 1 as any;", "ts", &rules, &metadata, "src/lib.rs");
        for f in &findings {
            assert_eq!(f.source, Source::Linter("ast-grep".into()));
        }
    }

    // ── sync-in-async rule regression test ──

    #[test]
    fn sync_in_async_rule_loads_and_matches() {
        let yaml = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/sync-in-async.yml"
        ))
        .unwrap();
        let rules: Vec<RuleConfig<SupportLang>> = from_yaml_string(&yaml, &GlobalRules::default())
            .expect("sync-in-async rule should parse without errors");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, "sync-in-async");

        // Should match: readFileSync inside async function
        let source = "async function foo() { fs.readFileSync('x'); }";
        let lang: SupportLang = "typescript".parse().unwrap();
        let root = lang.ast_grep(source);
        let matches: Vec<_> = root.root().find_all(&rules[0].matcher).collect();
        assert!(
            !matches.is_empty(),
            "sync-in-async should match readFileSync inside async function"
        );

        // Should match: writeFileSync inside async arrow function
        let source2 = "const f = async () => { fs.writeFileSync('x', 'y'); };";
        let root2 = lang.ast_grep(source2);
        let matches2: Vec<_> = root2.root().find_all(&rules[0].matcher).collect();
        assert!(
            !matches2.is_empty(),
            "sync-in-async should match writeFileSync inside async arrow function"
        );

        // Should NOT match: readFileSync inside sync function
        let source3 = "function foo() { fs.readFileSync('x'); }";
        let root3 = lang.ast_grep(source3);
        let matches3: Vec<_> = root3.root().find_all(&rules[0].matcher).collect();
        assert!(
            matches3.is_empty(),
            "sync-in-async should NOT match readFileSync in non-async function"
        );
    }

    // ── block-on-in-async (Rust) ──

    #[test]
    fn block_on_in_async_rule_parses_cleanly() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/rust/block-on-in-async.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let parsed: Result<Vec<RuleConfig<SupportLang>>, _> =
            from_yaml_string(&yaml, &GlobalRules::default());
        parsed.expect("block-on-in-async.yml must parse without errors");
    }

    #[test]
    fn block_on_in_async_matches_block_on_inside_async_fn() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/rust/block-on-in-async.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();
        let findings = scan_file(
            "async fn run() { runtime.block_on(async { 1 }); }",
            "rs",
            &rules,
            &HashMap::new(),
            "src/lib.rs",
        );
        assert!(!findings.is_empty(), "should flag block_on inside async fn");
    }

    #[test]
    fn block_on_in_async_does_not_match_in_sync_fn() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/rust/block-on-in-async.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();
        let findings = scan_file(
            "fn run() { runtime.block_on(async { 1 }); }",
            "rs",
            &rules,
            &HashMap::new(),
            "src/lib.rs",
        );
        assert!(findings.is_empty(), "must NOT flag in sync fn");
    }

    // ── ha-template-none-fallback rule ──

    fn load_yaml_rule(name: &str) -> Vec<RuleConfig<SupportLang>> {
        let path = format!("{}/rules/yaml/{}.yml", env!("CARGO_MANIFEST_DIR"), name);
        let yaml = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("rule file missing: {}: {}", path, e));
        from_yaml_string(&yaml, &GlobalRules::default())
            .unwrap_or_else(|e| panic!("rule {} failed to parse: {}", name, e))
    }

    fn yaml_matches(source: &str, rules: &[RuleConfig<SupportLang>]) -> usize {
        let lang: SupportLang = "yaml".parse().unwrap();
        let root = lang.ast_grep(source);
        root.root().find_all(&rules[0].matcher).count()
    }

    #[test]
    fn ha_template_none_fallback_matches_percent_unit() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo_battery') }}%\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            1,
            "percent suffix w/o default should match"
        );
    }

    #[test]
    fn ha_template_none_fallback_matches_kelvin_unit() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo_temperature') }} K\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            1,
            "K suffix w/o default should match"
        );
    }

    #[test]
    fn ha_template_none_fallback_matches_single_quoted() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: '{{ states(\"sensor.foo\") }}%'\n";
        assert_eq!(yaml_matches(src, &rules), 1);
    }

    #[test]
    fn ha_template_none_fallback_negative_has_default() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo') | float(0) | default(0) }}%\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            0,
            "default() filter must suppress"
        );
    }

    #[test]
    fn ha_template_none_fallback_negative_default_after_other_filter() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo') | round(1) | default(0) }}%\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            0,
            "default after round should still suppress"
        );
    }

    #[test]
    fn ha_template_none_fallback_negative_no_unit_suffix() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo') }}\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            0,
            "no unit suffix is not the risk pattern"
        );
    }

    #[test]
    fn ha_template_none_fallback_negative_plain_string() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"Battery at 80%\"\n";
        assert_eq!(yaml_matches(src, &rules), 0);
    }

    #[test]
    fn ha_template_none_fallback_matches_despite_unrelated_default_call() {
        // A filter like `my_default(0)` should NOT suppress the finding --
        // only the real `| default(...)` filter should. Anchor to pipe.
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo') | my_default(0) }}%\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            1,
            "my_default() is not the Jinja default filter"
        );
    }

    #[test]
    fn ha_template_none_fallback_negative_default_with_spaces() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.foo') |  default (0) }}%\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            0,
            "spaced `| default (` is still the default filter"
        );
    }

    #[test]
    fn ha_template_none_fallback_matches_celsius_suffix() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.temp') }} C\"\n";
        assert_eq!(yaml_matches(src, &rules), 1);
    }

    #[test]
    fn ha_template_none_fallback_matches_degree_c() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.temp') }}°C\"\n";
        assert_eq!(
            yaml_matches(src, &rules),
            1,
            "°C suffix is a common HA unit"
        );
    }

    #[test]
    fn ha_template_none_fallback_matches_watt_unit() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.power') }} W\"\n";
        assert_eq!(yaml_matches(src, &rules), 1);
    }

    #[test]
    fn ha_template_none_fallback_matches_kilowatt_unit() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        let src = "state: \"{{ states('sensor.load') }} kW\"\n";
        assert_eq!(yaml_matches(src, &rules), 1);
    }

    #[test]
    fn ha_template_none_fallback_matches_block_scalar() {
        let rules = load_yaml_rule("ha-template-none-fallback");
        // Multi-line block scalar: common in HA for templates.
        let src = "state: |\n  {{ states('sensor.foo') }}%\n";
        assert_eq!(
            yaml_matches(src, &rules),
            1,
            "block scalar template must match"
        );
    }

    // ── Parity: all bundled rules match their test fixtures ──

    /// #536: each fixture must be matched by ITS OWN rule.
    ///
    /// This used to assert only that a fixture produced *some* finding, which
    /// any unrelated bundled rule could satisfy. The gap is not theoretical:
    /// #520 part 2 deleted six rules, orphaning their six fixtures, and only
    /// one of the six went red -- the other five kept passing on neighbouring
    /// rules while the rule each was written for no longer existed at all.
    ///
    /// The more interesting case it now catches is a rule edit that stops the
    /// pattern matching its own fixture while a neighbour keeps the assertion
    /// green.
    ///
    /// The convention is `rules/<lang>/tests/<rule-id>.<ext>`. Verified: all
    /// 75 fixtures follow it and every stem maps to a rule of the same name.
    /// Matching on the `/<stem>` suffix rather than the full id keeps this
    /// independent of how the language prefix is derived.
    #[test]
    fn all_bundled_rules_match_their_own_fixtures() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let rules_dir = project_dir.join("rules");
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());

        let mut tested = 0;
        for lang_entry in std::fs::read_dir(&rules_dir).unwrap() {
            let lang_dir = lang_entry.unwrap().path();
            if !lang_dir.is_dir() {
                continue;
            }
            let lang_name = lang_dir.file_name().unwrap().to_str().unwrap();
            // #694: an unknown directory used to `continue`, which skipped all
            // of Go's fixtures while its rules never ran. A new language must
            // be mapped here (and in `ext_to_language`) to pass.
            let ext = match lang_name {
                "typescript" => "ts",
                "javascript" => "js",
                "python" => "py",
                "rust" => "rs",
                "yaml" => "yaml",
                "bash" => "sh",
                "hcl" => "tf",
                "go" => "go",
                other => panic!(
                    "rules/{other} has no file extension mapped in this test, so its \
                     fixtures would never run; add it here and in ext_to_language"
                ),
            };
            let test_dir = lang_dir.join("tests");
            if !test_dir.is_dir() {
                continue;
            }

            for fixture in std::fs::read_dir(&test_dir).unwrap() {
                let fixture_path = fixture.unwrap().path();
                if fixture_path.extension().and_then(|e| e.to_str()) == Some("txt") {
                    continue;
                }
                let stem = fixture_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .expect("fixture has a stem");
                assert!(
                    lang_dir.join(format!("{stem}.yml")).is_file(),
                    "orphaned fixture: {} has no rules/{lang_name}/{stem}.yml",
                    fixture_path.display()
                );

                let source = std::fs::read_to_string(&fixture_path).unwrap();
                let findings = scan_file(&source, ext, &rules, &metadata, "src/lib.rs");
                // Exact, not a suffix: `compatible_languages("js")` returns
                // both JavaScript and TypeScript, so a `.js` fixture is scanned
                // with TypeScript rules too. No stem is shared across those two
                // today, but a suffix match would silently accept the wrong
                // language's rule the day one is.
                let expected = format!("ast-grep:{lang_name}/{stem}");
                assert!(
                    findings
                        .iter()
                        .any(|f| f.rule_id.as_deref() == Some(expected.as_str())),
                    "fixture {} matched no finding from `{expected}`; it produced {:?}",
                    fixture_path.display(),
                    findings
                        .iter()
                        .filter_map(|f| f.rule_id.as_deref())
                        .collect::<Vec<_>>()
                );
                tested += 1;
            }
        }
        assert!(tested > 0, "should have tested at least one fixture");
    }

    /// #694 from the other side: a bundled rule whose language no reviewed
    /// extension maps to loads and never runs. Every language with a bundled
    /// rule must be in `compatible_languages` for some extension.
    #[test]
    fn every_bundled_rule_language_is_reachable_from_an_extension() {
        const EXTS: &[&str] = &[
            "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "rs", "yaml", "yml", "sh", "bash", "zsh",
            "tf", "go",
        ];
        let empty_project = tempfile::tempdir().unwrap();
        let (rules, _) = load_rules(empty_project.path(), None).unwrap();
        let unreachable: Vec<String> = rules
            .iter()
            .filter(|r| {
                !EXTS
                    .iter()
                    .any(|e| compatible_languages(e).contains(&r.language))
            })
            .map(|r| format!("{:?}/{}", r.language, r.id))
            .collect();
        assert!(
            unreachable.is_empty(),
            "bundled rules no extension reaches: {unreachable:?}"
        );
    }

    /// The parity test above only proves a fixture fires its rule *somewhere*,
    /// so the `# ok:` lines in a fixture are documentation, not assertions.
    /// For the rules listed here the annotations are the contract: every match
    /// must be annotated and every annotation matched, one for one.
    ///
    /// `# ruleid: <id>` expects one match starting on that line whose text
    /// begins with `except` (a whole clause). `# ruleid: <id> A B` expects
    /// exactly one match per listed name on that line, and no other: a rule
    /// that reports single names can wrongly flag one tuple member on a line
    /// that also has a correct hit, and comparing bare line numbers would hide
    /// it. A negative that starts matching goes red (#712), and so does a
    /// positive that stops.
    #[test]
    fn python_except_rules_match_exactly_their_annotated_lines() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let python: SupportLang = "python".parse().unwrap();

        for stem in [
            "bare-except-pass",
            "bare-except-with-logic",
            "unreachable-except-clause",
        ] {
            let rule_path = project_dir.join(format!("rules/python/{stem}.yml"));
            let yaml = std::fs::read_to_string(&rule_path).unwrap();
            let rules: Vec<RuleConfig<SupportLang>> =
                from_yaml_string(&yaml, &GlobalRules::default()).unwrap();

            let path = project_dir.join(format!("rules/python/tests/{stem}.py"));
            let source = std::fs::read_to_string(&path).unwrap();
            let marker = format!("# ruleid: {stem}");
            let mut expected: Vec<(usize, String)> = Vec::new();
            for (i, line) in source.lines().enumerate() {
                let Some((_, rest)) = line.split_once(&marker) else {
                    continue;
                };
                let names: Vec<&str> = rest.split_whitespace().collect();
                if names.is_empty() {
                    expected.push((i + 1, "except".to_string()));
                } else {
                    expected.extend(names.iter().map(|n| (i + 1, n.to_string())));
                }
            }
            assert!(!expected.is_empty(), "{stem}: fixture has no positives");

            // Label a match by its first token, so a clause reads `except` and
            // a reported name reads as itself.
            let root = python.ast_grep(&source);
            let mut actual: Vec<(usize, String)> = root
                .root()
                .find_all(&rules[0].matcher)
                .map(|m| {
                    let text = m.text();
                    let first = text.split_whitespace().next().unwrap_or("");
                    (
                        m.start_pos().line() + 1,
                        first.trim_end_matches(':').to_string(),
                    )
                })
                .collect();
            actual.sort();
            expected.sort();
            assert_eq!(
                actual, expected,
                "{stem}: matches (left) differ from `# ruleid:` annotations (right)"
            );
        }
    }

    /// The silent-failure rules of #760, measured over quorum's own `src/`,
    /// and narrowed because the broad prototypes were about 10 real in 108.
    /// The narrowing lives in the `// ok:` cases (best-effort flush, a
    /// NotFound-only arm, an `Option` default, code under `#[cfg(test)]`), so
    /// they are assertions here and not documentation: every match must start
    /// on a `// ruleid: <id>` line and every such line must be matched. A
    /// benign shape that starts matching goes red, and so does a positive
    /// that stops.
    #[test]
    fn rust_silent_failure_rules_match_exactly_their_annotated_lines() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let rust: SupportLang = "rust".parse().unwrap();

        for stem in SILENT_FAILURE_RUST_RULES {
            let rule_path = project_dir.join(format!("rules/rust/{stem}.yml"));
            let yaml = std::fs::read_to_string(&rule_path)
                .unwrap_or_else(|e| panic!("{}: {e}", rule_path.display()));
            let rules: Vec<RuleConfig<SupportLang>> =
                from_yaml_string(&yaml, &GlobalRules::default()).unwrap();

            let path = project_dir.join(format!("rules/rust/tests/{stem}.rs"));
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let positive = format!("// ruleid: {stem}");
            let negative = format!("// ok: {stem}");
            let mut expected: Vec<usize> = Vec::new();
            let mut negatives = 0;
            for (i, line) in source.lines().enumerate() {
                if line.contains(&positive) {
                    expected.push(i + 1);
                } else if line.contains(&negative) {
                    negatives += 1;
                }
            }
            assert!(!expected.is_empty(), "{stem}: fixture has no positives");
            assert!(negatives > 0, "{stem}: fixture has no `// ok:` cases");

            let root = rust.ast_grep(&source);
            let mut actual: Vec<usize> = root
                .root()
                .find_all(&rules[0].matcher)
                .map(|m| m.start_pos().line() + 1)
                .collect();
            actual.sort_unstable();
            assert_eq!(
                actual, expected,
                "{stem}: matched lines (left) differ from `// ruleid:` annotations (right)"
            );
        }
    }

    fn bundled_rust_rule_yaml(stem: &str) -> serde_yaml::Value {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("rules/rust/{stem}.yml"));
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// Three #760 rules skip what silent-error-conversion already reports, via a
    /// local util that copies that rule's `rule:` block (rules are loaded one
    /// file at a time, so there is no shared util to reference). If either side
    /// is edited alone, a shape is reported twice or by neither rule.
    #[test]
    fn silent_failure_rules_dedupe_against_silent_error_conversion_verbatim() {
        let source = bundled_rust_rule_yaml("silent-error-conversion");
        let expected = &source["rule"];
        assert!(expected.is_mapping(), "silent-error-conversion has no rule");
        for stem in [
            "unwrap-or-default-on-fallible",
            "let-underscore-result",
            "filter-map-ok",
        ] {
            let copy = &bundled_rust_rule_yaml(stem)["utils"]["covered-by-silent-error-conversion"];
            assert_eq!(
                copy, expected,
                "{stem}: utils.covered-by-silent-error-conversion differs from \
                 silent-error-conversion.yml's rule"
            );
        }
    }

    /// The six #760 rules each carry the same `in-test-code` util (no shared
    /// util registry for bundled rules). One copy fixed and five not would make
    /// the rules disagree about what counts as test code.
    #[test]
    fn silent_failure_rules_share_one_in_test_code_util() {
        let first = SILENT_FAILURE_RUST_RULES[0];
        let reference = bundled_rust_rule_yaml(first)["utils"]["in-test-code"].clone();
        assert!(reference.is_mapping(), "{first}: no utils.in-test-code");
        for stem in &SILENT_FAILURE_RUST_RULES[1..] {
            assert_eq!(
                bundled_rust_rule_yaml(stem)["utils"]["in-test-code"],
                reference,
                "{stem}: utils.in-test-code differs from {first}'s"
            );
        }
    }

    /// A bare handler may be split with an explicit line continuation
    /// (`except \` then `:`). The fixture convention cannot annotate it (a
    /// comment after `\` is a syntax error), so it is checked inline. A typed
    /// header split the same way must still not match.
    #[test]
    fn bare_except_rules_match_a_line_continued_bare_header() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let python: SupportLang = "python".parse().unwrap();
        for (stem, body) in [
            ("bare-except-pass", "pass"),
            ("bare-except-with-logic", "log()"),
        ] {
            let yaml =
                std::fs::read_to_string(project_dir.join(format!("rules/python/{stem}.yml")))
                    .unwrap();
            let rules: Vec<RuleConfig<SupportLang>> =
                from_yaml_string(&yaml, &GlobalRules::default()).unwrap();
            let count = |src: &str| {
                python
                    .ast_grep(src)
                    .root()
                    .find_all(&rules[0].matcher)
                    .count()
            };
            let bare = format!("try:\n    f()\nexcept \\\n:\n    {body}\n");
            let typed = format!("try:\n    f()\nexcept \\\nValueError:\n    {body}\n");
            assert_eq!(count(&bare), 1, "{stem}: line-continued bare header");
            assert_eq!(count(&typed), 0, "{stem}: line-continued typed header");
        }
    }

    // ── cors-wildcard-origin (TypeScript/JavaScript) ──
    //
    // Setting Access-Control-Allow-Origin to '*' is almost always wrong on an
    // authenticated API — per CORS spec it's incompatible with credentials, and
    // even without credentials it leaks same-origin trust. Frequent finding on
    // home-assistant-mcp; previously miscategorized as "style" by calibrator.

    #[test]
    fn cors_wildcard_origin_rule_parses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/cors-wildcard-origin.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let parsed: Result<Vec<RuleConfig<SupportLang>>, _> =
            from_yaml_string(&yaml, &GlobalRules::default());
        parsed.expect("cors-wildcard-origin.yml must parse without errors");
    }

    #[test]
    fn cors_wildcard_origin_flags_wildcard_acao() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/cors-wildcard-origin.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();

        let setheader = "res.setHeader('Access-Control-Allow-Origin', '*');";
        let findings = scan_file(setheader, "ts", &rules, &HashMap::new(), "src/lib.rs");
        assert!(
            !findings.is_empty(),
            "should flag setHeader('Access-Control-Allow-Origin', '*')"
        );
        assert!(
            findings.iter().all(|f| !f.id.is_empty()),
            "ast-grep findings must carry a non-empty id for linkage"
        );

        let header_fn = "res.header('Access-Control-Allow-Origin', '*');";
        let findings2 = scan_file(header_fn, "ts", &rules, &HashMap::new(), "src/lib.rs");
        assert!(
            !findings2.is_empty(),
            "should flag res.header('Access-Control-Allow-Origin', '*')"
        );
    }

    #[test]
    fn cors_wildcard_origin_ignores_unrelated() {
        // Dynamic/echoed origin is a different vulnerability (still reviewable by LLM),
        // but this rule targets only the unambiguous literal '*' case.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/cors-wildcard-origin.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();

        let unrelated = "res.setHeader('X-Custom-Flag', '*');";
        let findings = scan_file(unrelated, "ts", &rules, &HashMap::new(), "src/lib.rs");
        assert!(
            findings.is_empty(),
            "should NOT flag unrelated header with '*' value"
        );
    }

    #[test]
    fn cors_wildcard_origin_matches_case_insensitively() {
        // HTTP header names are case-insensitive. setHeader('access-control-allow-origin', '*')
        // and setHeader('Access-Control-Allow-Origin', '*') are equivalent on the wire.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/cors-wildcard-origin.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();

        for lowered in &[
            "res.setHeader('access-control-allow-origin', '*');",
            "res.setHeader(\"ACCESS-CONTROL-ALLOW-ORIGIN\", \"*\");",
            "res.setHeader('Access-control-allow-Origin', '*');",
        ] {
            let findings = scan_file(lowered, "ts", &rules, &HashMap::new(), "src/lib.rs");
            assert!(
                !findings.is_empty(),
                "should flag case variant: {}",
                lowered
            );
        }
    }

    #[test]
    fn cors_wildcard_origin_covers_writehead_and_next_style() {
        // Node's response.writeHead(code, {headers}) and Next.js-style
        // headers.set(...) are just as common as setHeader/header.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/rules/typescript/cors-wildcard-origin.yml"
        );
        let yaml = std::fs::read_to_string(path).unwrap();
        let rules: Vec<RuleConfig<SupportLang>> =
            from_yaml_string(&yaml, &GlobalRules::default()).unwrap();

        let next_style = "response.headers.set('Access-Control-Allow-Origin', '*');";
        let findings = scan_file(next_style, "ts", &rules, &HashMap::new(), "src/lib.rs");
        assert!(
            !findings.is_empty(),
            "should flag Next.js/Fetch-style headers.set(..., '*')"
        );
    }

    /// Test harness for new rules added in 2026-04 mining push.
    /// Each entry: (fixture path, file ext, rule id, expected match count).
    /// Fixture files embed both positive and negative cases; this asserts the
    /// positive cases fire and the negatives don't.
    #[test]
    fn mining_2026_04_rules_scan_correctly() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());

        let cases: &[(&str, &str, &str, usize)] = &[
            (
                "rules/python/tests/bind-all-interfaces.py",
                "py",
                "bind-all-interfaces",
                2,
            ),
            (
                "rules/python/tests/eval-exec-non-literal.py",
                "py",
                "eval-exec-non-literal",
                3,
            ),
            (
                "rules/python/tests/flask-debug-true.py",
                "py",
                "flask-debug-true",
                2,
            ),
            (
                "rules/python/tests/blocking-call-in-async.py",
                "py",
                "blocking-call-in-async",
                3,
            ),
            (
                "rules/python/tests/fastapi-unbounded-pagination.py",
                "py",
                "fastapi-unbounded-pagination",
                2,
            ),
            (
                "rules/typescript/tests/sql-template-injection.ts",
                "ts",
                "sql-template-injection",
                2,
            ),
            (
                "rules/typescript/tests/tls-reject-unauthorized-false.ts",
                "ts",
                "tls-reject-unauthorized-false",
                2,
            ),
            (
                "rules/typescript/tests/eval-non-literal.ts",
                "ts",
                "eval-non-literal",
                3,
            ),
            (
                "rules/typescript/tests/json-parse-as-type.ts",
                "ts",
                "json-parse-as-type",
                1,
            ),
            (
                "rules/typescript/tests/unsafe-url-concat.ts",
                "ts",
                "unsafe-url-concat",
                2,
            ),
            (
                "rules/javascript/tests/bind-all-interfaces.js",
                "js",
                "bind-all-interfaces",
                2,
            ),
            (
                "rules/yaml/tests/ha-jinja-loop-scoped-reassignment.yaml",
                "yaml",
                "ha-jinja-loop-scoped-reassignment",
                1,
            ),
            (
                "rules/bash/tests/unsafe-grep-variable.sh",
                "sh",
                "unsafe-grep-variable",
                2,
            ),
            (
                "rules/bash/tests/toctou-lock-touch.sh",
                "sh",
                "toctou-lock-touch",
                1,
            ),
            (
                "rules/rust/tests/ignored-io-result.rs",
                "rs",
                "ignored-io-result",
                2,
            ),
            (
                "rules/rust/tests/silent-error-conversion.rs",
                "rs",
                "silent-error-conversion",
                2,
            ),
            (
                "rules/hcl/tests/iam-wildcard-action.tf",
                "tf",
                "iam-wildcard-action",
                1,
            ),
            (
                "rules/hcl/tests/iam-wildcard-resource.tf",
                "tf",
                "iam-wildcard-resource",
                1,
            ),
            // merged rule: bind-in-event-listener replaces bind-in-add-event-listener
            (
                "rules/javascript/tests/bind-in-event-listener.js",
                "js",
                "bind-in-event-listener",
                2,
            ),
            (
                "rules/python/tests/db-connection-no-context-manager.py",
                "py",
                "db-connection-no-context-manager",
                3,
            ),
            (
                "rules/python/tests/flask-unsafe-form-access.py",
                "py",
                "flask-unsafe-form-access",
                2,
            ),
            (
                "rules/python/tests/bare-except-with-logic.py",
                "py",
                "bare-except-with-logic",
                3,
            ),
            (
                "rules/python/tests/use-sys-exit.py",
                "py",
                "use-sys-exit",
                1,
            ),
            (
                "rules/rust/tests/unwrap-on-duration-since.rs",
                "rs",
                "unwrap-on-duration-since",
                1,
            ),
            (
                "rules/typescript/tests/ts-test-fixed-wait.ts",
                "ts",
                "ts-test-fixed-wait",
                3,
            ),
            (
                "rules/typescript/tests/ts-weak-crypto-random.ts",
                "ts",
                "ts-weak-crypto-random",
                3,
            ),
            (
                "rules/typescript/tests/ts-regex-word-merge.ts",
                "ts",
                "ts-regex-word-merge",
                2,
            ),
            (
                "rules/typescript/tests/console-log-non-test.ts",
                "ts",
                "console-log-non-test",
                3,
            ),
            // #854: casts to `any`; not to `unknown` or a named type.
            (
                "rules/typescript/tests/as-any-cast.ts",
                "ts",
                "as-any-cast",
                2,
            ),
            // #846: member and bare calls in async functions and methods; not
            // a sync callback inside one, nor a sync function.
            (
                "rules/typescript/tests/sync-in-async.ts",
                "ts",
                "sync-in-async",
                3,
            ),
            (
                "rules/rust/tests/unwrap-after-infallible.rs",
                "rs",
                "unwrap-after-infallible",
                3,
            ),
        ];

        let mut failures = Vec::new();
        for (path, ext, rule_id, expected) in cases {
            let src_path = project_dir.join(path);
            let source = std::fs::read_to_string(&src_path)
                .unwrap_or_else(|e| panic!("read {}: {e}", src_path.display()));
            let findings = scan_file(&source, ext, &rules, &metadata, "src/lib.rs");
            let matches = findings
                .iter()
                .filter(|f| f.title.contains(rule_id))
                .count();
            if matches != *expected {
                failures.push(format!(
                    "{rule_id} [{path}]: expected {expected} matches, got {matches}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} rule(s) failed expected-match assertion:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    // ── Issue #120 hardening: user rules trust boundary ──

    #[test]
    fn load_rules_still_loads_bundled_rules_after_120_hardening() {
        // Regression guard: the symlink + size guards added for #120 must
        // NOT break the bundled-rules path. Invoke load_rules against the
        // actual repo's rules/ directory and assert at least one bundled
        // rule loads.
        let project_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let empty_home = tempfile::tempdir().expect("empty home for test");
        let (rules, _metadata) = load_with_home(project_dir, empty_home.path());
        assert!(
            !rules.is_empty(),
            "bundled rules must still load after #120 hardening"
        );
        let ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        let has_known = ids.iter().any(|id| {
            id.starts_with("md5") || id.starts_with("eval-") || id.starts_with("subprocess")
        });
        assert!(has_known, "expected a known bundled rule id; got {ids:?}");
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_refuses_symlinked_user_lang_directory() {
        // Adversarial: ~/.quorum/rules is a regular directory, but
        // ~/.quorum/rules/<lang> is a symlink to an arbitrary tree.
        // Per-lang-dir symlink_metadata gate must reject; #758: loudly.
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        // Adversarial: lang dir is a symlink.
        let user_rules = home.path().join(".quorum").join("rules");
        std::fs::create_dir_all(&user_rules).unwrap();
        let evil_target = home.path().join("evil_target");
        std::fs::create_dir_all(&evil_target).unwrap();
        std::fs::write(
            evil_target.join("evil.yml"),
            "id: evil-langlink\nmessage: evil\nseverity: warning\nlanguage: python\nrule:\n  pattern: open($X)\n",
        ).unwrap();
        symlink(&evil_target, user_rules.join("python")).expect("symlink");

        let err = user_rules_error(project.path(), &user_rules);
        assert!(
            err.contains(&user_rules.join("python").display().to_string())
                && err.contains("is a symlink"),
            "got: {err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_refuses_symlinked_user_rule_file() {
        // Adversarial: rules tree + lang dir are real, but a single rule
        // file inside is a symlink to content outside the rules tree.
        // O_NOFOLLOW open must reject (raw_os_error == ELOOP).
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        let user_python = home.path().join(".quorum").join("rules").join("python");
        std::fs::create_dir_all(&user_python).unwrap();

        // Real rule directly in user dir — must load.
        std::fs::write(
            user_python.join("real.yml"),
            "id: real-rule\nmessage: real\nseverity: warning\nlanguage: python\nrule:\n  pattern: print($X)\n",
        ).unwrap();

        // Symlinked rule file pointing at content outside the rules tree.
        let outside = home.path().join("outside.yml");
        std::fs::write(
            &outside,
            "id: smuggled-rule\nmessage: smuggled\nseverity: warning\nlanguage: python\nrule:\n  pattern: eval($X)\n",
        ).unwrap();
        symlink(&outside, user_python.join("smuggled.yml")).expect("symlink");

        // O_NOFOLLOW rejects it; #758: the rejection fails the load.
        let err = user_rules_error(project.path(), &home.path().join(".quorum").join("rules"));
        assert!(err.contains("smuggled.yml"), "got: {err}");
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_refuses_non_regular_user_rule_file() {
        // Adversarial: a Unix socket file at the rule path. open() with
        // O_NOFOLLOW + O_NONBLOCK succeeds (sockets are not symlinks and
        // O_NONBLOCK prevents the open from hanging on FIFOs/devices) —
        // but file.metadata().file_type().is_file() returns false for
        // sockets, so the handle-validate step rejects.
        //
        // This test exercises the same defense surface that protects against
        // FIFO hang-on-open. Unix sockets are convenient to fixture (no
        // mkfifo dep) and trigger the same is_file() == false rejection.
        use std::os::unix::net::UnixListener;
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        let user_python = home.path().join(".quorum").join("rules").join("python");
        std::fs::create_dir_all(&user_python).unwrap();

        // Real rule that must load.
        std::fs::write(
            user_python.join("real.yml"),
            "id: real-rule\nmessage: real\nseverity: warning\nlanguage: python\nrule:\n  pattern: print($X)\n",
        ).unwrap();

        // Bind a Unix socket at a .yml path. The listener stays in scope
        // for the test duration so the socket file exists when load_rules
        // walks the directory.
        let socket_path = user_python.join("evil.yml");
        let _listener = UnixListener::bind(&socket_path).expect("bind unix socket");

        // load_rules must complete (no hang on open) AND not load any
        // rule from the socket file; #758: it refuses, naming the file. The
        // other assertion is that load_rules RETURNS within the test
        // timeout, demonstrating no FIFO-class hang.
        let err = user_rules_error(project.path(), &home.path().join(".quorum").join("rules"));
        // The reason varies by platform: macOS fails the open itself
        // (EOPNOTSUPP), Linux opens it and the is_file() check rejects it.
        assert!(err.contains("evil.yml"), "got: {err}");
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_refuses_oversized_user_rule_file() {
        // Adversarial: a 2 MiB YAML file that PARSES (block scalar with
        // x...x padding). If the size cap is removed, this loads as a real
        // rule. With the cap, read_rule_file rejects it before parse and
        // the rule never enters the corpus.
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        let user_python = home.path().join(".quorum").join("rules").join("python");
        std::fs::create_dir_all(&user_python).unwrap();

        // Small, well-formed rule that must load.
        std::fs::write(
            user_python.join("small.yml"),
            "id: small-rule\nmessage: small\nseverity: warning\nlanguage: python\nrule:\n  pattern: print($X)\n",
        ).unwrap();

        // 2 MiB padded YAML (block scalar in description so it still parses
        // if the size gate were removed — distinguishes size-skip from
        // parse-skip).
        let prefix = "id: oversized-rule\nmessage: huge\nseverity: warning\nlanguage: python\nrule:\n  pattern: open($X)\nnote: |\n";
        let padding = "x".repeat(2 * 1024 * 1024);
        let oversized = format!("{prefix}  {padding}\n");
        std::fs::write(user_python.join("oversized.yml"), oversized).unwrap();

        // The size cap rejects it before parse; #758: the rejection fails
        // the load rather than dropping the rule behind a tracing::warn.
        let err = user_rules_error(project.path(), &home.path().join(".quorum").join("rules"));
        assert!(
            err.contains("oversized.yml") && err.contains("exceeds cap"),
            "got: {err}"
        );
    }

    // ── #145: duplicate rule IDs across bundled+user dirs ──

    #[test]
    fn load_rules_keeps_the_bundled_rule_when_a_user_rule_reuses_its_id() {
        // Adversarial: a user rule shares its `id` with a bundled rule.
        // Before #145 the loader emitted both and `scan_file` double-fired.
        // #145: the first-seen rule wins and the user's copy is skipped.
        // #758 keeps that (a user who copied a bundled rule must not start
        // failing every review) but says so on stderr, once per file.
        let project = tempfile::tempdir().unwrap();
        let bundled_ts = project.path().join("rules").join("typescript");
        std::fs::create_dir_all(&bundled_ts).unwrap();
        let bundled_yaml = r#"id: shared-id
language: TypeScript
severity: warning
message: bundled
rule:
  pattern: console.log($$$ARGS)
"#;
        std::fs::write(bundled_ts.join("shared.yml"), bundled_yaml).unwrap();

        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join(".quorum").join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        let user_yaml = r#"id: shared-id
language: TypeScript
severity: error
message: user-override
rule:
  pattern: console.log($$$ARGS)
"#;
        std::fs::write(user_ts.join("shared.yml"), user_yaml).unwrap();

        let (rules, _metadata) = load_with_home(project.path(), home.path());
        let kept: Vec<_> = rules.iter().filter(|r| r.id == "shared-id").collect();
        assert_eq!(kept.len(), 1, "duplicate rule id must be deduplicated");
        assert!(
            matches!(kept[0].severity, AstSeverity::Warning),
            "the first-seen (bundled) rule wins, not the user copy"
        );
    }

    /// #758: two user rules with one id is the user's configuration
    /// contradicting itself; only one could ever run.
    #[test]
    fn load_rules_refuses_a_duplicate_id_within_the_user_root() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        let yaml = "id: twice\nlanguage: TypeScript\nseverity: warning\nmessage: m\nrule:\n  pattern: eval($$$A)\n";
        std::fs::write(user_ts.join("a.yml"), yaml).unwrap();
        std::fs::write(user_ts.join("b.yml"), yaml).unwrap();

        let err = user_rules_error(project.path(), &home.path().join("rules"));
        assert!(err.contains("b.yml") && err.contains("twice"), "got: {err}");
    }

    /// Quorum review of #758: when the project's `rules/` and the user rules
    /// root are the same directory (QUORUM_HOME pointed at the project), its
    /// rules were loaded twice and the second pass rejected every one of them
    /// as a duplicate within the user root. A root already loaded is skipped.
    #[test]
    fn load_rules_loads_a_directory_shared_by_project_and_user_roots_once() {
        let project = tempfile::tempdir().unwrap();
        let ts = project.path().join("rules").join("typescript");
        std::fs::create_dir_all(&ts).unwrap();
        std::fs::write(
            ts.join("one.yml"),
            "id: shared-root\nlanguage: TypeScript\nseverity: warning\nmessage: m\nrule:\n  pattern: eval($$$A)\n",
        )
        .unwrap();

        // The same directory, spelled differently.
        let user_root = project.path().join(".").join("rules");
        let Ok((rules, _)) = load_rules(project.path(), Some(&user_root)) else {
            panic!("a root shared by project and user must load");
        };
        assert_eq!(rules.iter().filter(|r| r.id == "shared-root").count(), 1);
    }

    #[test]
    fn load_rules_no_double_fire_on_duplicate_rule_id() {
        // Behavioral consequence of dedup: scan_file must produce exactly one
        // finding per match site, not N where N = number of rule copies.
        // Both copies sit outside the user root, where a duplicate is still
        // skipped (a user duplicate is an error, see above).
        let project = tempfile::tempdir().unwrap();
        let bundled_ts = project.path().join("rules").join("typescript");
        std::fs::create_dir_all(&bundled_ts).unwrap();
        let yaml = r#"id: dup-rule
language: TypeScript
severity: warning
message: dup
rule:
  pattern: eval($$$ARGS)
"#;
        std::fs::write(bundled_ts.join("a.yml"), yaml).unwrap();
        std::fs::write(bundled_ts.join("b.yml"), yaml).unwrap();

        let home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(project.path(), home.path());
        let findings = scan_file("eval('x');", "ts", &rules, &metadata, "src/lib.rs");
        let dup_findings = findings
            .iter()
            .filter(|f| f.title.contains("dup-rule"))
            .count();
        assert_eq!(
            dup_findings, 1,
            "duplicate rule id must not double-fire on the same match; got {dup_findings}"
        );
    }

    // ── rule_id population tests ──

    #[test]
    fn scan_file_populates_rule_id_with_language_and_rule_name() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let source = "const x = foo as any;";
        let findings = scan_file(source, "ts", &rules, &metadata, "src/lib.rs");
        assert!(!findings.is_empty());
        assert_eq!(
            findings[0].rule_id.as_deref(),
            Some("ast-grep:typescript/as-any-cast")
        );
    }

    #[test]
    fn scan_file_python_rule_id_uses_python_prefix() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let source = "try:\n    x()\nexcept:\n    pass\n";
        let findings = scan_file(source, "py", &rules, &metadata, "src/lib.rs");
        // Should find bare-except-pass rule
        let bep = findings
            .iter()
            .find(|f| f.title.contains("bare-except-pass"));
        assert!(bep.is_some(), "should find bare-except-pass rule");
        assert_eq!(
            bep.unwrap().rule_id.as_deref(),
            Some("ast-grep:python/bare-except-pass")
        );
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_refuses_symlinked_user_rules_root() {
        // Adversarial: ~/.quorum/rules itself is a symlink to /etc/. The
        // top-level rules-root check must reject the whole tree before
        // descending — without it, every subsequent guard is moot.
        // (Codex review of #120 plan flagged this gap.)
        // #758: refused out loud. It used to be skipped behind a
        // tracing::warn, which dropped every user rule with no signal.
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        // Adversarial: ~/.quorum/rules is itself a symlink pointing at a
        // fully populated rules tree elsewhere. The loader must NOT descend.
        let evil_root = home.path().join("evil_rules_root");
        let evil_lang = evil_root.join("python");
        std::fs::create_dir_all(&evil_lang).unwrap();
        std::fs::write(
            evil_lang.join("evil.yml"),
            "id: evil-toplevel\nmessage: evil\nseverity: warning\nlanguage: python\nrule:\n  pattern: open($X)\n",
        ).unwrap();
        let user_quorum = home.path().join(".quorum");
        std::fs::create_dir_all(&user_quorum).unwrap();
        symlink(&evil_root, user_quorum.join("rules")).expect("symlink");

        let err = user_rules_error(project.path(), &user_quorum.join("rules"));
        assert!(err.contains("is a symlink"), "got: {err}");
    }

    /// #758: a regular file where the user rules directory should be was
    /// skipped silently.
    #[test]
    fn load_rules_refuses_user_rules_root_that_is_a_file() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("rules");
        std::fs::write(&root, "not a directory").unwrap();

        let err = user_rules_error(project.path(), &root);
        assert!(err.contains("is not a directory"), "got: {err}");
    }

    // ── Rule metadata parsing tests ──

    #[test]
    fn parse_metadata_from_yaml_with_metadata_block() {
        let yaml = r#"
id: test-rule
language: Python
severity: warning
message: "test"
rule:
  pattern: "eval($X)"
metadata:
  precision: speculative
  judge: required
"#;
        let meta = metadata_of(yaml);
        assert_eq!(meta.precision, PrecisionTier::Speculative);
        assert_eq!(meta.judge, JudgeRequirement::Required);
    }

    #[test]
    fn parse_metadata_defaults_when_no_metadata_block() {
        let yaml = r#"
id: test-rule
language: Python
severity: warning
message: "test"
rule:
  pattern: "eval($X)"
"#;
        let meta = metadata_of(yaml);
        assert_eq!(meta.precision, PrecisionTier::High);
        assert_eq!(meta.judge, JudgeRequirement::Skip);
    }

    #[test]
    fn parse_metadata_partial_fields_default() {
        let yaml = r#"
id: test-rule
language: Python
severity: warning
message: "test"
rule:
  pattern: "eval($X)"
metadata:
  precision: medium
"#;
        let meta = metadata_of(yaml);
        assert_eq!(meta.precision, PrecisionTier::Medium);
        assert_eq!(meta.judge, JudgeRequirement::Skip);
    }

    #[test]
    fn scan_file_sets_precision_tier_from_metadata() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let source = "declare const code: string;\neval(code);\nconst x = foo as any;\n";
        let findings = scan_file(source, "ts", &rules, &metadata, "src/lib.rs");
        let tier = |id: &str| {
            findings
                .iter()
                .find(|f| f.rule_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("{id} did not fire: {findings:#?}"))
                .precision_tier
                .clone()
        };
        // Default rules (no metadata block) should have precision High
        assert_eq!(
            tier("ast-grep:typescript/eval-non-literal"),
            Some(PrecisionTier::High)
        );
        // and a tagged rule carries its tag (#846).
        assert_eq!(
            tier("ast-grep:typescript/as-any-cast"),
            Some(PrecisionTier::Speculative)
        );
    }

    #[test]
    fn load_rules_populates_metadata_map() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        // Every loaded rule should have a metadata entry
        for rule in &rules {
            let key = format!("ast-grep:{}/{}", lang_name(&rule.language), rule.id);
            assert!(
                metadata.contains_key(&key),
                "metadata map missing entry for rule key: {}",
                key
            );
        }
    }

    /// TypeScript rules that were 0 for 38 on eval/real (#846: as-any-cast
    /// 0/29, sync-in-async 0/5, console-log-non-test 0/4) are withheld unless
    /// a judge confirms them. `console-log-non-test` was already tagged
    /// `precision: speculative`, but only `judge: required` withholds, so it
    /// had been emitted unjudged all along. The two whose noise is test code
    /// also skip test files, so they do not spend judge calls there.
    #[test]
    fn low_precision_typescript_rules_require_a_judge() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (_rules, metadata) = load_with_home(&project_dir, fake_home.path());
        for (id, skips_tests) in [
            ("as-any-cast", true),
            ("sync-in-async", false),
            ("console-log-non-test", true),
        ] {
            let key = format!("ast-grep:typescript/{id}");
            let meta = metadata
                .get(&key)
                .unwrap_or_else(|| panic!("bundled rule {key} not loaded"));
            assert_eq!(meta.precision, PrecisionTier::Speculative, "{key}");
            assert_eq!(meta.judge, JudgeRequirement::Required, "{key}");
            assert_eq!(meta.skip_test_files, skips_tests, "{key} skip_test_files");
        }
    }

    /// #854: a local-AST check is never judged, so one that reports what a
    /// `precision: speculative` rule reports shows the finding the tag was
    /// meant to withhold (#853 deleted two such duplicates, #854 two more).
    ///
    /// "The same pattern" is decided by running the code, not by a table of
    /// names: every bundled speculative rule is enumerated from the loaded
    /// metadata, its fixture `rules/<lang>/tests/<id>.*` is required, and the
    /// local-AST checks run over that fixture. A local check that fires on
    /// every line the rule matches there duplicates it. A new speculative
    /// rule is covered as soon as it exists (a missing fixture is a failure),
    /// and so is a new local check, on every fixture.
    #[test]
    fn no_local_ast_check_duplicates_a_speculative_rule() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());

        let mut speculative: Vec<&String> = metadata
            .iter()
            .filter(|(_, m)| m.precision == PrecisionTier::Speculative)
            .map(|(key, _)| key)
            .collect();
        speculative.sort();
        assert!(
            speculative
                .iter()
                .any(|k| *k == "ast-grep:typescript/non-null-assertion"),
            "positive control: the speculative set must load: {speculative:?}"
        );

        let mut failures = Vec::new();
        for key in speculative {
            let (lang, id) = key
                .strip_prefix("ast-grep:")
                .and_then(|rest| rest.split_once('/'))
                .unwrap_or_else(|| panic!("unexpected metadata key {key}"));
            let tests_dir = project_dir.join("rules").join(lang).join("tests");
            let fixture = std::fs::read_dir(&tests_dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id));
            let Some(fixture) = fixture else {
                failures.push(format!("{key}: no fixture rules/{lang}/tests/{id}.*"));
                continue;
            };
            let ext = fixture.extension().and_then(|e| e.to_str()).unwrap_or("");
            let source = std::fs::read_to_string(&fixture).unwrap();
            let rule_lines: HashSet<u32> =
                scan_file(&source, ext, &rules, &metadata, &format!("src/lib.{ext}"))
                    .iter()
                    .filter(|f| f.rule_id.as_deref() == Some(key.as_str()))
                    .map(|f| f.line_start)
                    .collect();
            if rule_lines.is_empty() {
                failures.push(format!("{key}: matched nothing in {}", fixture.display()));
                continue;
            }
            let language = crate::parser::Language::from_extension(ext)
                .unwrap_or_else(|| panic!("no parser for {}", fixture.display()));
            let tree = crate::parser::parse(&source, language).unwrap();
            let local = crate::analysis::analyze_insecure_patterns_at(
                &tree,
                &source,
                language,
                &format!("src/lib.{ext}"),
            );
            let mut local_lines: HashMap<String, HashSet<u32>> = HashMap::new();
            for f in &local {
                if let Some(id) = &f.rule_id {
                    local_lines
                        .entry(id.clone())
                        .or_default()
                        .insert(f.line_start);
                }
            }
            for (local_id, lines) in local_lines {
                if rule_lines.is_subset(&lines) {
                    failures.push(format!(
                        "{local_id} fires on every line {key} matches in {} (lines {:?}): \
                         an unjudged duplicate of a speculative rule",
                        fixture.display(),
                        {
                            let mut v: Vec<_> = rule_lines.iter().collect();
                            v.sort();
                            v
                        }
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Rust rules with low corpus precision (2026-09-14: 1/49 and 2/44;
    /// 2026-12-08: string-byte-slice 0 tp / 14 fp since September) are withheld unless a judge confirms them. CI runs
    /// without a feedback corpus, so the calibrator cannot suppress them
    /// there; the rule tag is the only lever that works everywhere. Pinned
    /// so a YAML edit cannot quietly put them back on every PR.
    #[test]
    fn low_precision_rust_rules_require_a_judge() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (_rules, metadata) = load_with_home(&project_dir, fake_home.path());
        for id in [
            "silent-error-conversion",
            "expect-empty-message",
            "string-byte-slice",
        ]
        .into_iter()
        .chain(SILENT_FAILURE_RUST_RULES)
        {
            let key = format!("ast-grep:rust/{id}");
            let meta = metadata
                .get(&key)
                .unwrap_or_else(|| panic!("bundled rule {key} not loaded"));
            assert_eq!(
                meta.precision,
                PrecisionTier::Speculative,
                "{key} must be tagged precision: speculative"
            );
            assert_eq!(
                meta.judge,
                JudgeRequirement::Required,
                "{key} must be tagged judge: required"
            );
        }
    }
}
