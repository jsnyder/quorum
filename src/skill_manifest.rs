//! Skill manifest schema and two-tier loader.
//!
//! A skill manifest is a TOML file describing a review axis (security,
//! performance, correctness, ...) along with its prompts, calibration
//! namespace, severity cap, and capability mode. Manifests are loaded from
//! two directories:
//!
//! 1. **Bundled** — `skills/*.toml` compiled in, plus `<exe dir>/skills/*.toml` (new skills or identical copies only).
//! 2. **User**   — `$QUORUM_HOME/skills/*.toml` (`$HOME/.quorum/skills/` when unset).
//!
//! On name collision the user manifest wins, mirroring the ast-grep two-tier
//! loader in `src/ast_grep.rs`. Calibration namespace collisions between
//! tiers are a hard reject to prevent accidental (or malicious) score
//! pollution.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::finding::Severity;

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// The review axis this skill covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Axis {
    Correctness,
    Security,
    Performance,
    Testing,
    Architecture,
    Readability,
    Docs,
    MlOps,
    Scalability,
    Simplicity,
    Custom,
}

/// The runtime capability required by the skill.
///
/// v1 only supports `Pure` (prompt-only, no tool use). The remaining
/// variants are reserved for future issues and rejected at load time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapabilityMode {
    Pure,
    Indexed,
    Toolful,
    BinaryAnalyzer,
    BinaryToolServer,
}

/// Trust tier assigned at load time based on where the manifest was found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustTier {
    Bundled,
    User,
    Untrusted,
}

// ---------------------------------------------------------------------------
// Manifest schema
// ---------------------------------------------------------------------------

/// Provider-specific prompt override block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPrompt {
    #[serde(rename = "override")]
    pub override_prompt: Option<String>,
}

/// The `[prompts]` table in a skill manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompts {
    pub primary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<ProviderPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<ProviderPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google: Option<ProviderPrompt>,
}

/// A single checklist item embedded in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub id: String,
    pub prompt: String,
}

/// The `[capability]` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub mode: CapabilityMode,
}

/// The `[context7]` table (#843): the question this axis asks Context7's
/// search API about the libraries a file uses. Strict: an unknown key is a
/// load error, so a typo cannot silently fall back to the general question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context7Question {
    /// A natural-language question with placeholders from
    /// [`CONTEXT7_PLACEHOLDERS`]. Context7 reranks documentation with an LLM
    /// against it, so it reads as a reviewer's question, not keywords.
    pub question: String,
}

/// The placeholders a `[context7] question` may use (#843).
pub const CONTEXT7_PLACEHOLDERS: &[&str] = &["{libraries}", "{symbols}", "{language}"];

/// The question asked for an axis whose manifest has no `[context7]` table
/// (an override or a new axis), and by the single-prompt review (#843).
pub const GENERAL_CONTEXT7_QUESTION: &str = "What should a code reviewer know about using {symbols} from {libraries} in {language}: correct usage, error handling and security pitfalls?";

/// The full TOML-deserializable skill manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillManifest {
    pub name: String,
    pub version: String,
    pub display_name: String,
    pub description: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_models: Option<Vec<String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_namespace: Option<String>,
    pub axis: Axis,
    pub max_severity: Severity,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_findings: Option<u32>,
    /// The axis reviews only test code (#631). A file that is not a test
    /// file by path or by markers gets no cell at all: no call, no audit
    /// row, so `stats --skills` does not read the axis's designed silence
    /// as the #491 blackout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test_files_only: bool,

    pub capability: Capability,
    pub prompts: Prompts,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checklist: Vec<ChecklistItem>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ast_rules: Vec<String>,

    /// What this axis asks Context7 about the file's libraries (#843).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context7: Option<Context7Question>,
}

impl SkillManifest {
    /// The Context7 question template for this axis: its own, else
    /// [`GENERAL_CONTEXT7_QUESTION`].
    pub fn context7_question(&self) -> &str {
        self.context7
            .as_ref()
            .map_or(GENERAL_CONTEXT7_QUESTION, |c| c.question.as_str())
    }

    /// The effective calibration namespace: explicit `calibration_namespace`
    /// if set, otherwise falls back to `name`.
    pub fn effective_namespace(&self) -> &str {
        self.calibration_namespace.as_deref().unwrap_or(&self.name)
    }
}

// ---------------------------------------------------------------------------
// Loaded skill (manifest + metadata)
// ---------------------------------------------------------------------------

/// Where a loaded manifest came from (see [`load_skills`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillOrigin {
    /// Compiled into the binary.
    Embedded,
    /// `skills/` in the binary's own directory: identical copies of a
    /// built-in, or skills the build does not have.
    BesideBinary,
    /// `<state dir>/skills/`: the deliberate override.
    User,
}

/// A fully loaded and validated skill manifest with provenance metadata.
#[derive(Debug, Clone)]
pub struct LoadedSkill {
    pub manifest: SkillManifest,
    pub trust_tier: TrustTier,
    pub origin: SkillOrigin,
    pub source_path: PathBuf,
    pub manifest_sha256: String,
}

// ---------------------------------------------------------------------------
// Canonical hashing
// ---------------------------------------------------------------------------

/// Serialize a `SkillManifest` to a canonical TOML form (sorted keys via
/// `toml::to_string`) and SHA-256 hash it. Two manifests with identical
/// logical content but differing whitespace produce identical hashes because
/// the `toml` crate's `to_string` always produces a deterministic output
/// from the same `Serialize` impl.
fn canonical_sha256(manifest: &SkillManifest) -> anyhow::Result<String> {
    // `toml::to_string` serializes in field-declaration order (which is
    // stable across runs for a given struct layout). This is sufficient for
    // content-identity: two SkillManifest values that are `PartialEq` will
    // produce identical TOML strings and therefore identical hashes.
    let canonical = toml::to_string(manifest)
        .context("failed to serialize manifest to canonical TOML for hashing")?;
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hasher.finalize();
    Ok(hex::encode(digest))
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Validate a parsed manifest. Returns an error describing the first
/// violation found so the user gets an actionable message.
fn validate_manifest(manifest: &SkillManifest, path: &Path) -> anyhow::Result<()> {
    let ctx = || format!("in skill manifest {}", path.display());

    // Required non-empty fields.
    if manifest.name.trim().is_empty() {
        bail!("missing required field `name` {}", ctx());
    }
    if manifest.version.trim().is_empty() {
        bail!("missing required field `version` {}", ctx());
    }
    if !is_valid_semver(&manifest.version) {
        bail!(
            "field `version` is not valid semver (got {:?}) {}",
            manifest.version,
            ctx()
        );
    }
    if manifest.display_name.trim().is_empty() {
        bail!("missing required field `display_name` {}", ctx());
    }
    if manifest.description.trim().is_empty() {
        bail!("missing required field `description` {}", ctx());
    }
    if manifest.prompts.primary.trim().is_empty() {
        bail!("missing required field `prompts.primary` {}", ctx());
    }

    // An explicit but empty `calibration_namespace` is almost certainly a
    // mistake: `effective_namespace()` would return "" (not the `name`
    // fallback), silently pooling this skill's calibration data with every
    // other empty-namespace skill. Reject it so the author picks a real value.
    if let Some(ns) = manifest.calibration_namespace.as_deref()
        && ns.trim().is_empty()
    {
        bail!(
            "field `calibration_namespace`, if set, must not be empty {}",
            ctx()
        );
    }

    // `--axes default` and `--axes audit` name sets (#631); a skill with
    // either name could never be selected, so refuse it where the author
    // can see why.
    if RESERVED_AXIS_NAMES.contains(&manifest.name.to_ascii_lowercase().as_str()) {
        bail!(
            "skill name `{}` is reserved: `--axes {}` names a set of axes {}",
            manifest.name,
            manifest.name.to_ascii_lowercase(),
            ctx()
        );
    }

    // Capability mode: only `pure` is supported in v1.
    if manifest.capability.mode != CapabilityMode::Pure {
        bail!(
            "capability mode {:?} is reserved for future use; \
             only `pure` is supported in v1 {}",
            manifest.capability.mode,
            ctx()
        );
    }

    // preferred_model, if set, must be non-empty.
    if let Some(ref model) = manifest.preferred_model
        && model.trim().is_empty()
    {
        bail!("field `preferred_model` is set but empty {}", ctx());
    }

    // #843: a question with a misspelt placeholder would reach Context7
    // with the braces in it; refuse it where the author can see why.
    if let Some(c7) = &manifest.context7 {
        if c7.question.trim().is_empty() {
            bail!(
                "field `context7.question`, if set, must not be empty {}",
                ctx()
            );
        }
        if let Some(bad) = unknown_placeholder(&c7.question) {
            bail!(
                "field `context7.question` uses unknown placeholder `{bad}`; \
                 the known ones are {} {}",
                CONTEXT7_PLACEHOLDERS.join(", "),
                ctx()
            );
        }
    }

    Ok(())
}

/// The first `{...}` (or a lone brace) in `question` that is not one of
/// [`CONTEXT7_PLACEHOLDERS`].
fn unknown_placeholder(question: &str) -> Option<String> {
    let mut rest = question;
    while let Some(open) = rest.find(['{', '}']) {
        let tail = &rest[open..];
        if tail.starts_with('}') {
            return Some("}".to_owned());
        }
        let Some(close) = tail.find('}') else {
            return Some(tail.chars().take(20).collect());
        };
        let candidate = &tail[..=close];
        if !CONTEXT7_PLACEHOLDERS.contains(&candidate) {
            return Some(candidate.to_owned());
        }
        rest = &tail[close + 1..];
    }
    None
}

/// Minimal semver validation: `MAJOR.MINOR.PATCH` where each component is a
/// non-negative integer. We intentionally skip pre-release / build-metadata
/// parsing to avoid pulling in the `semver` crate for a validation-only use.
fn is_valid_semver(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.parse::<u64>().is_ok() && (p == &"0" || !p.starts_with('0')))
}

// ---------------------------------------------------------------------------
// Two-tier loader
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Embedded (compile-time) skill manifests
// ---------------------------------------------------------------------------

/// Names `--axes` interprets as sets rather than skills (#631).
pub const RESERVED_AXIS_NAMES: &[&str] = &["default", "audit"];

/// The `name` of every embedded skill manifest, so a caller listing "all
/// bundled axes" can be checked against what is actually shipped.
pub fn embedded_skill_names() -> Vec<String> {
    manifest_names(EMBEDDED_SKILLS)
}

/// Embedded manifests are compiled in, so one that does not parse is a build
/// defect, not a runtime condition (#758). Dropping it made "all bundled
/// axes" quietly one short; panic with the file instead.
fn manifest_names(manifests: &[(&str, &str)]) -> Vec<String> {
    manifests
        .iter()
        .map(|(file, body)| parse_embedded(file, body).name)
        .collect()
}

fn parse_embedded(file: &str, body: &str) -> SkillManifest {
    toml::from_str(body)
        .unwrap_or_else(|e| panic!("embedded skill manifest {file} does not parse: {e}"))
}

const EMBEDDED_SKILLS: &[(&str, &str)] = &[
    (
        "correctness.toml",
        include_str!("../skills/correctness.toml"),
    ),
    ("security.toml", include_str!("../skills/security.toml")),
    (
        "testing-antipatterns.toml",
        include_str!("../skills/testing-antipatterns.toml"),
    ),
    ("simplicity.toml", include_str!("../skills/simplicity.toml")),
    (
        "performance.toml",
        include_str!("../skills/performance.toml"),
    ),
    (
        "architecture.toml",
        include_str!("../skills/architecture.toml"),
    ),
];

fn load_embedded_skills(
    skills_by_name: &mut HashMap<String, LoadedSkill>,
    bundled_namespaces: &mut HashMap<String, String>,
) {
    for (filename, content) in EMBEDDED_SKILLS {
        let manifest = parse_embedded(filename, content);
        let sha = canonical_sha256(&manifest).expect("embedded skill must hash");
        let name = manifest.name.clone();
        // The effective namespace, as a bundled directory claims it: with
        // only explicit ones claimed, a user copy of a built-in under its
        // default namespace loaded and calibrated against the built-in's
        // verdicts (#780).
        bundled_namespaces.insert(manifest.effective_namespace().to_owned(), name.clone());
        skills_by_name.insert(
            name,
            LoadedSkill {
                manifest,
                trust_tier: TrustTier::Bundled,
                origin: SkillOrigin::Embedded,
                source_path: PathBuf::from(format!("<embedded>/{filename}")),
                manifest_sha256: sha,
            },
        );
    }
}

/// Load skill manifests from embedded defaults, bundled directory, and user directory.
///
/// Phase 0: embedded skills compiled into the binary (always available).
/// Phase 1: `bundled_dir/skills/*.toml`, the directory beside the binary. May
///          add skills; a file that differs from the embedded manifest of the
///          same name is an error, not an override (a stale copy there
///          replaced three axes with their June prompts and dropped #631's
///          `test_files_only` gate). Deliberate overrides go in Phase 2.
/// Phase 2: `user_dir/skills/*.toml` (overrides bundled on name collision).
///
/// Calibration namespace collisions across tiers are a hard error: if a user
/// skill claims a namespace already owned by a bundled skill, the load fails
/// with an actionable message. An override of a built-in therefore sets its
/// own `calibration_namespace`.
///
/// Fail fast (#780): a manifest that cannot be read, does not parse or fails
/// validation, and a `skills` path that is not a plain directory, fail the
/// load with the path. They were skipped with a `tracing::warn`, so a broken
/// override silently fell back to the built-in. A missing directory is fine.
pub fn load_skills(bundled_dir: &Path, user_dir: &Path) -> anyhow::Result<Vec<LoadedSkill>> {
    load_skills_impl(Some(bundled_dir), user_dir, true)
}

/// [`load_skills`] when the binary's directory is unknown (#781): the
/// built-in and user skills only, with no directory standing in for it.
pub fn load_skills_without_beside_binary(user_dir: &Path) -> anyhow::Result<Vec<LoadedSkill>> {
    load_skills_impl(None, user_dir, true)
}

/// Test/introspection seam: loads only filesystem skills, excluding
/// compile-time embedded defaults.
///
/// Identical to [`load_skills`] except Phase 0 (embedded skills) is skipped,
/// so the returned set reflects exactly what lives in `bundled_dir` and
/// `user_dir`. Used by tests that assert on precise directory contents.
// Currently only exercised by tests; kept available for non-test introspection.
#[allow(dead_code)]
pub(crate) fn load_skills_dirs_only(
    bundled_dir: &Path,
    user_dir: &Path,
) -> anyhow::Result<Vec<LoadedSkill>> {
    load_skills_impl(Some(bundled_dir), user_dir, false)
}

fn load_skills_impl(
    bundled_dir: Option<&Path>,
    user_dir: &Path,
    include_embedded: bool,
) -> anyhow::Result<Vec<LoadedSkill>> {
    let mut skills_by_name: HashMap<String, LoadedSkill> = HashMap::new();
    let mut bundled_namespaces: HashMap<String, String> = HashMap::new();

    // Phase 0: embedded skills (compiled into the binary). Skipped for the
    // dirs-only test seam.
    if include_embedded {
        load_embedded_skills(&mut skills_by_name, &mut bundled_namespaces);
    }

    // Phase 1: the directory beside the binary. Adds skills; may not replace
    // an embedded one with different content.
    if let Some(bundled_dir) = bundled_dir {
        load_from_dir(
            bundled_dir,
            SkillOrigin::BesideBinary,
            &mut skills_by_name,
            &mut bundled_namespaces,
            None,
        )?;
    }

    // Phase 2: user skills. Check namespace collisions against bundled.
    load_from_dir(
        user_dir,
        SkillOrigin::User,
        &mut skills_by_name,
        &mut HashMap::new(),
        Some(&bundled_namespaces),
    )?;

    let mut skills: Vec<LoadedSkill> = skills_by_name.into_values().collect();
    skills.sort_by(|a, b| a.manifest.name.cmp(&b.manifest.name));
    Ok(skills)
}

/// Maximum skill manifest file size in bytes (256 KiB). Defends against
/// accidental or malicious multi-megabyte files in user-writable dirs.
const MAX_MANIFEST_FILE_BYTES: u64 = 256 * 1024;

/// Read a skill manifest file with symlink and size guards.
///
/// Mirrors the `read_rule_file` pattern from `ast_grep.rs` (#120):
/// on Unix, opens with `O_NOFOLLOW | O_NONBLOCK` so symlinks and FIFOs
/// are rejected atomically at open time (no TOCTOU). On non-Unix
/// platforms, falls back to `symlink_metadata` pre-check.
fn read_manifest_file(path: &Path) -> std::io::Result<String> {
    use std::fs::OpenOptions;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    #[cfg(not(unix))]
    {
        // Fallback: pre-check with symlink_metadata (has a TOCTOU window,
        // but acceptable on platforms that lack O_NOFOLLOW).
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "skill manifest path is a symlink",
            ));
        }
    }

    let file = opts.open(path)?;

    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "skill manifest path is not a regular file",
        ));
    }
    if meta.len() > MAX_MANIFEST_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "skill manifest size {} exceeds cap {}",
                meta.len(),
                MAX_MANIFEST_FILE_BYTES
            ),
        ));
    }

    let mut content = String::new();
    file.take(MAX_MANIFEST_FILE_BYTES + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > MAX_MANIFEST_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "skill manifest read {} bytes, exceeds cap {}",
                content.len(),
                MAX_MANIFEST_FILE_BYTES
            ),
        ));
    }
    Ok(content)
}

/// Scan a single directory for `*.toml` skill manifests.
fn load_from_dir(
    base_dir: &Path,
    origin: SkillOrigin,
    skills: &mut HashMap<String, LoadedSkill>,
    own_namespaces: &mut HashMap<String, String>,
    bundled_namespaces: Option<&HashMap<String, String>>,
) -> anyhow::Result<()> {
    let tier = match origin {
        SkillOrigin::Embedded | SkillOrigin::BesideBinary => TrustTier::Bundled,
        SkillOrigin::User => TrustTier::User,
    };
    let dir = base_dir.join("skills");

    // Symlink guard on the skills directory itself — mirrors ast-grep #120.
    // `symlink_metadata` does NOT follow symlinks, unlike `is_dir()`. Only a
    // missing directory is "no skills"; anything else there that cannot be
    // read as one fails the load (#780).
    let dir_meta = match std::fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => bail!("cannot read skills directory {}: {e}", dir.display()),
    };
    if dir_meta.file_type().is_symlink() {
        bail!(
            "skills directory {} is a symlink, which is not followed; \
             replace it with a directory",
            dir.display()
        );
    }
    if !dir_meta.file_type().is_dir() {
        bail!("{} is not a directory", dir.display());
    }

    let mut entries: Vec<PathBuf> = Vec::new();
    let read = std::fs::read_dir(&dir)
        .map_err(|e| anyhow::anyhow!("cannot read skills directory {}: {e}", dir.display()))?;
    for entry in read {
        let path = entry
            .map_err(|e| anyhow::anyhow!("cannot read skills directory {}: {e}", dir.display()))?
            .path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            entries.push(path);
        }
    }
    entries.sort();

    // Two manifests in the same directory sharing a `name` would otherwise
    // silently overwrite each other in `skills` (last file wins). Track names
    // seen in this tier and surface the collision instead.
    let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();

    for path in entries {
        let toml_str = read_manifest_file(&path)
            .map_err(|e| anyhow::anyhow!("cannot read skill manifest {}: {e}", path.display()))?;
        let manifest: SkillManifest = toml::from_str(&toml_str).map_err(|e| {
            anyhow::anyhow!("skill manifest {} does not parse: {e}", path.display())
        })?;
        validate_manifest(&manifest, &path)?;

        // Same-tier duplicate skill name: would silently overwrite on insert.
        if !seen_names.insert(manifest.name.clone()) {
            bail!(
                "duplicate skill name {:?} (at {}) in {}; \
                 skill names must be unique within a tier",
                manifest.name,
                path.display(),
                dir.display(),
            );
        }

        let ns = manifest.effective_namespace().to_owned();

        // Same-tier namespace collision: two skills in the same directory
        // must not share a calibration namespace.
        if let Some(existing) = own_namespaces.get(&ns)
            && existing != &manifest.name
        {
            bail!(
                "skill {:?} (at {}) uses calibration namespace {:?} \
                 already claimed by {:?} in the same tier",
                manifest.name,
                path.display(),
                ns,
                existing
            );
        }

        // Namespace collision: user skill must not claim a bundled namespace.
        if let Some(bundled_ns) = bundled_namespaces
            && let Some(bundled_skill) = bundled_ns.get(&ns)
        {
            bail!(
                "user skill {:?} (at {}) uses calibration namespace {:?} \
                 which is already claimed by bundled skill {:?}; \
                 choose a different `calibration_namespace` to avoid \
                 polluting bundled calibration data",
                manifest.name,
                path.display(),
                ns,
                bundled_skill,
            );
        }

        let sha = canonical_sha256(&manifest)?;

        // Nothing ships manifests beside the binary since they were compiled
        // in (June 2026), so a file there that differs from the built-in of
        // the same name is a stale copy; replacing the built-in quietly is
        // what let `target/release` run June's prompts without
        // `test_files_only`. Identical copies are harmless. "The same name"
        // ignores case, as axis selection does (#782).
        if origin == SkillOrigin::BesideBinary
            && let Some(built_in) = skills
                .values()
                .find(|s| s.manifest.name.eq_ignore_ascii_case(&manifest.name))
            && built_in.origin == SkillOrigin::Embedded
            && built_in.manifest_sha256 != sha
        {
            bail!(
                "{} differs from the built-in {:?} skill (stale copy?). Delete it; \
                 to override, put it in $QUORUM_HOME/skills with its own calibration_namespace",
                path.display(),
                built_in.manifest.name,
            );
        }

        // Axis selection ignores case and takes the first match, so two
        // skills whose names differ only in case are one axis with two
        // definitions, and which one runs depends on sort order (#782). An
        // exact-name match is an override, handled above and by `insert`.
        if let Some(alias) = skills.values().find(|s| {
            s.manifest.name != manifest.name && s.manifest.name.eq_ignore_ascii_case(&manifest.name)
        }) {
            bail!(
                "skills {:?} ({}) and {:?} ({}) differ only in case; axis names \
                 ignore case. Rename or delete one",
                manifest.name,
                path.display(),
                alias.manifest.name,
                alias.source_path.display(),
            );
        }

        own_namespaces.insert(ns, manifest.name.clone());

        skills.insert(
            manifest.name.clone(),
            LoadedSkill {
                manifest,
                trust_tier: tier.clone(),
                origin,
                source_path: path,
                manifest_sha256: sha,
            },
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Helper: write a minimal valid skill TOML and return the parent dir.
    fn write_skill(dir: &Path, filename: &str, toml_content: &str) {
        let skills_dir = dir.join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();
        std::fs::write(skills_dir.join(filename), toml_content).unwrap();
    }

    /// The load error for directories holding a manifest that cannot be
    /// used. Such a file used to be skipped with a `tracing::warn`, so a
    /// broken override quietly fell back to the built-in (#780).
    fn load_error(bundled: &Path, user: &Path) -> String {
        format!(
            "{:#}",
            load_skills_dirs_only(bundled, user)
                .expect_err("a manifest that cannot be used must fail the load")
        )
    }

    fn minimal_toml(name: &str) -> String {
        format!(
            r#"
name = "{name}"
version = "1.0.0"
display_name = "Test Skill"
description = "A test skill for unit tests."
axis = "security"
max_severity = "critical"

[capability]
mode = "pure"

[prompts]
primary = "Review the code for security issues."
"#
        )
    }

    // ── Loading valid bundled + user skill set, user wins on collision ──

    #[test]
    fn load_bundled_and_user_skills_merged() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        write_skill(bundled.path(), "security.toml", &minimal_toml("security"));
        write_skill(
            user.path(),
            "performance.toml",
            &minimal_toml("performance"),
        );

        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        assert_eq!(skills.len(), 2);
        let names: Vec<&str> = skills.iter().map(|s| s.manifest.name.as_str()).collect();
        assert!(names.contains(&"security"));
        assert!(names.contains(&"performance"));
    }

    #[test]
    fn user_skill_overrides_bundled_on_name_collision() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        // Bundled skill with namespace "alpha".
        let bundled_toml = r#"
name = "security"
version = "1.0.0"
display_name = "Bundled Security"
description = "Bundled version."
axis = "security"
max_severity = "high"
calibration_namespace = "alpha"

[capability]
mode = "pure"

[prompts]
primary = "Bundled prompt."
"#;
        // User skill with SAME name but DIFFERENT namespace to avoid collision.
        let user_toml = r#"
name = "security"
version = "2.0.0"
display_name = "User Security"
description = "User version."
axis = "security"
max_severity = "critical"
calibration_namespace = "user-security"

[capability]
mode = "pure"

[prompts]
primary = "User prompt."
"#;
        write_skill(bundled.path(), "security.toml", bundled_toml);
        write_skill(user.path(), "security.toml", user_toml);

        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].manifest.display_name, "User Security");
        assert_eq!(skills[0].manifest.version, "2.0.0");
        assert_eq!(skills[0].trust_tier, TrustTier::User);
    }

    // ── Empty explicit calibration_namespace is rejected ──

    #[test]
    fn empty_calibration_namespace_rejected() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "test"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"
calibration_namespace = ""

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    // ── Duplicate skill name in the same directory is a hard error ──

    #[test]
    fn duplicate_skill_name_same_dir_errors() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        // Two distinct files, same `name`, distinct namespaces to bypass the
        // namespace-collision guard and reach the duplicate-name guard.
        let a = r#"
name = "dup"
version = "1.0.0"
display_name = "A"
description = "First."
axis = "security"
max_severity = "high"
calibration_namespace = "ns-a"

[capability]
mode = "pure"

[prompts]
primary = "prompt a"
"#;
        let b = r#"
name = "dup"
version = "1.0.0"
display_name = "B"
description = "Second."
axis = "security"
max_severity = "high"
calibration_namespace = "ns-b"

[capability]
mode = "pure"

[prompts]
primary = "prompt b"
"#;
        write_skill(bundled.path(), "a.toml", a);
        write_skill(bundled.path(), "b.toml", b);
        let result = load_skills(bundled.path(), user.path());
        assert!(
            result.is_err(),
            "duplicate skill name in same dir must be a hard error, not a silent overwrite"
        );
    }

    // ── Missing required field fails with actionable error ──

    #[test]
    fn missing_name_fails() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    #[test]
    fn missing_prompts_primary_fails() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "test"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = ""
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    // ── Unknown axis value fails ──

    #[test]
    fn unknown_axis_value_fails_parse() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "test"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "telepathy"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    // ── Non-pure capability mode fails ──

    #[test]
    fn non_pure_capability_mode_rejected() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "test"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"

[capability]
mode = "indexed"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    /// #656: every non-testing bundled axis opens each prompt variant with a
    /// lane gate, once, ahead of the trailing "Do NOT report" list. The gate
    /// is what keeps an axis from reporting another axis's defects under its
    /// own name; a prompt edit that drops it would be invisible to every
    /// other test.
    #[test]
    fn every_non_testing_axis_variant_opens_with_one_lane_gate() {
        for (file, body) in EMBEDDED_SKILLS {
            let m: SkillManifest = toml::from_str(body).unwrap();
            if m.axis == Axis::Testing {
                continue;
            }
            let variants = [
                ("primary", Some(m.prompts.primary.as_str())),
                (
                    "anthropic",
                    m.prompts
                        .anthropic
                        .as_ref()
                        .and_then(|p| p.override_prompt.as_deref()),
                ),
                (
                    "openai",
                    m.prompts
                        .openai
                        .as_ref()
                        .and_then(|p| p.override_prompt.as_deref()),
                ),
                (
                    "google",
                    m.prompts
                        .google
                        .as_ref()
                        .and_then(|p| p.override_prompt.as_deref()),
                ),
            ];
            for (name, text) in variants {
                let text = text.unwrap_or_else(|| panic!("{file}: {name} variant missing"));
                assert_eq!(
                    text.matches("LANE GATE:").count(),
                    1,
                    "{file}: {name} variant must carry exactly one lane gate"
                );
                // #888: the gate opens with the placeholder the executor
                // fills with the lanes that have a reviewer on the file. A
                // variant that names the lanes itself defers to axes that
                // may not be running.
                assert_eq!(
                    text.matches("LANE GATE: {lane_scope} Before reporting anything")
                        .count(),
                    1,
                    "{file}: {name} gate must open with the lane placeholder"
                );
                assert_eq!(
                    text.matches("{lane_scope}").count(),
                    1,
                    "{file}: {name} variant must use the placeholder once"
                );
                let gate = text.find("LANE GATE:").unwrap();
                let fence = text.find("Do NOT report").unwrap_or(usize::MAX);
                assert!(
                    gate < fence,
                    "{file}: {name} gate must precede the Do NOT report list"
                );
            }
        }
    }

    /// #631: `default` and `audit` are set names inside `--axes`; a skill
    /// carrying either would load and never be selectable.
    #[test]
    fn a_skill_named_after_an_axis_selection_is_rejected() {
        let bundled = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        for name in ["default", "Audit"] {
            let toml = format!(
                r#"name = "{name}"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#
            );
            write_skill(user.path(), &format!("{name}.toml"), &toml);
        }
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("Audit.toml"),
            "the error must name the file: {err}"
        );
    }

    #[test]
    fn test_files_only_parses_and_defaults_off() {
        let base = r#"name = "x"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        let m: SkillManifest = toml::from_str(base).unwrap();
        assert!(!m.test_files_only);
        let m: SkillManifest = toml::from_str(&format!("test_files_only = true\n{base}")).unwrap();
        assert!(m.test_files_only);
        assert!(
            embedded_skill_names().contains(&"testing-antipatterns".to_string()),
            "{:?}",
            embedded_skill_names()
        );
    }

    // ── AST rules field parses correctly ──

    #[test]
    fn ast_rules_field_parses() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "security"
version = "1.0.0"
display_name = "Security"
description = "Desc."
axis = "security"
max_severity = "critical"
ast_rules = ["sql-template-injection", "eval-non-literal"]

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "security.toml", toml);
        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(
            skills[0].manifest.ast_rules,
            vec!["sql-template-injection", "eval-non-literal"]
        );
    }

    // ── Calibration namespace collision: user skill using bundled namespace ──

    #[test]
    fn namespace_collision_hard_reject() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        // Bundled skill claims namespace "security" (via default = name).
        write_skill(bundled.path(), "security.toml", &minimal_toml("security"));
        // User skill with a DIFFERENT name but same effective namespace.
        let user_toml = r#"
name = "my-security"
version = "1.0.0"
display_name = "My Security"
description = "Desc."
axis = "security"
max_severity = "high"
calibration_namespace = "security"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(user.path(), "my-security.toml", user_toml);
        // Dirs only: with the embedded set loaded, a `security` in the
        // bundled dir that differs from the built-in is its own error.
        let result = load_skills_dirs_only(bundled.path(), user.path());
        assert!(result.is_err(), "namespace collision must be a hard error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("calibration namespace"),
            "error should mention calibration namespace: {err_msg}"
        );
        assert!(
            err_msg.contains("security"),
            "error should mention the colliding namespace: {err_msg}"
        );
    }

    // ── Manifest canonicalization: identical content, different whitespace ──

    #[test]
    fn canonical_sha256_identical_for_equivalent_toml() {
        let toml_compact = r#"name = "sec"
version = "1.0.0"
display_name = "Sec"
description = "D"
axis = "security"
max_severity = "critical"

[capability]
mode = "pure"

[prompts]
primary = "p"
"#;
        let toml_spacey = r#"
name    =   "sec"
version   =    "1.0.0"
display_name    =    "Sec"
description   =    "D"
axis   =   "security"
max_severity   =   "critical"

[capability]
mode   =   "pure"

[prompts]
primary   =   "p"
"#;
        let m1: SkillManifest = toml::from_str(toml_compact).unwrap();
        let m2: SkillManifest = toml::from_str(toml_spacey).unwrap();
        assert_eq!(m1, m2, "parsed manifests should be equal");

        let h1 = canonical_sha256(&m1).unwrap();
        let h2 = canonical_sha256(&m2).unwrap();
        assert_eq!(
            h1, h2,
            "canonical SHA-256 must be identical for equivalent TOML"
        );
        assert_eq!(h1.len(), 64, "SHA-256 hex digest is 64 chars");
    }

    // ── Empty skills directories produce empty vec ──

    #[test]
    fn empty_dirs_produce_empty_vec() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();
        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        assert!(skills.is_empty());
    }

    #[test]
    fn nonexistent_dirs_produce_empty_vec() {
        let skills =
            load_skills_dirs_only(Path::new("/nonexistent/a"), Path::new("/nonexistent/b"))
                .unwrap();
        assert!(skills.is_empty());
    }

    // ── #843: the [context7] table is strict ──

    #[test]
    fn context7_table_rejects_unknown_keys_and_placeholders() {
        let with_context7 = |table: &str| format!("{}\n[context7]\n{table}\n", minimal_toml("x"));

        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();
        write_skill(
            user.path(),
            "typo.toml",
            &with_context7("question = \"How do {symbols} behave?\"\ntopic = \"errors\""),
        );
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("typo.toml") && err.contains("topic"),
            "an unknown [context7] key must fail the load, naming file and key: {err}"
        );

        let user = tempdir().unwrap();
        write_skill(
            user.path(),
            "placeholder.toml",
            &with_context7("question = \"How do {symbol} in {libraries} behave?\""),
        );
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("placeholder.toml") && err.contains("{symbol}"),
            "an unknown placeholder must fail the load, naming file and placeholder: {err}"
        );

        let user = tempdir().unwrap();
        write_skill(
            user.path(),
            "fine.toml",
            &with_context7("question = \"How do {symbols} in {libraries} behave in {language}?\""),
        );
        load_skills_dirs_only(bundled.path(), user.path()).expect("known placeholders load");
    }

    // ── Malformed TOML fails the load, naming the file ──

    #[test]
    fn malformed_toml_fails_the_load() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        write_skill(bundled.path(), "bad.toml", "this is not {{ valid toml");
        write_skill(bundled.path(), "good.toml", &minimal_toml("good-skill"));

        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    // ── Full schema round-trip ──

    #[test]
    fn full_schema_round_trip() {
        let toml_str = r#"
name = "security"
version = "1.0.0"
display_name = "Security"
description = "Comprehensive security review."
preferred_model = "claude-opus-4-7"
fallback_models = ["gpt-5.4"]
calibration_namespace = "security"
axis = "security"
max_severity = "critical"
target_findings = 10
ast_rules = ["sql-template-injection", "eval-non-literal"]

[capability]
mode = "pure"

[prompts]
primary = "Review the code for security issues."

[prompts.anthropic]
override = "Anthropic-specific prompt."

[prompts.google]
override = "Google-specific prompt."

[[checklist]]
id = "input-validation"
prompt = "Are all external inputs validated before use?"

[[checklist]]
id = "auth-check"
prompt = "Are authorization checks in place?"
"#;
        let manifest: SkillManifest = toml::from_str(toml_str).unwrap();
        assert_eq!(manifest.name, "security");
        assert_eq!(manifest.version, "1.0.0");
        assert_eq!(manifest.preferred_model.as_deref(), Some("claude-opus-4-7"));
        assert_eq!(
            manifest.fallback_models.as_deref(),
            Some(&["gpt-5.4".to_string()][..])
        );
        assert_eq!(manifest.calibration_namespace.as_deref(), Some("security"));
        assert_eq!(manifest.axis, Axis::Security);
        assert_eq!(manifest.max_severity, Severity::Critical);
        assert_eq!(manifest.target_findings, Some(10));
        assert_eq!(manifest.capability.mode, CapabilityMode::Pure);
        assert_eq!(manifest.checklist.len(), 2);
        assert_eq!(manifest.checklist[0].id, "input-validation");
        assert_eq!(manifest.ast_rules.len(), 2);
        assert_eq!(
            manifest
                .prompts
                .anthropic
                .as_ref()
                .unwrap()
                .override_prompt
                .as_deref(),
            Some("Anthropic-specific prompt.")
        );
        assert!(manifest.prompts.openai.is_none());

        // Validate passes.
        validate_manifest(&manifest, Path::new("test.toml")).unwrap();
    }

    // ── effective_namespace defaults to name ──

    #[test]
    fn effective_namespace_defaults_to_name() {
        let toml_str = &minimal_toml("my-skill");
        let manifest: SkillManifest = toml::from_str(toml_str).unwrap();
        assert_eq!(manifest.effective_namespace(), "my-skill");
    }

    #[test]
    fn effective_namespace_uses_explicit_when_set() {
        let toml_str = r#"
name = "my-skill"
version = "1.0.0"
display_name = "My Skill"
description = "Desc."
calibration_namespace = "custom-ns"
axis = "security"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        let manifest: SkillManifest = toml::from_str(toml_str).unwrap();
        assert_eq!(manifest.effective_namespace(), "custom-ns");
    }

    // ── Trust tier assignment ──

    #[test]
    fn trust_tier_assigned_correctly() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        write_skill(
            bundled.path(),
            "bundled.toml",
            &minimal_toml("bundled-skill"),
        );
        let user_toml = r#"
name = "user-skill"
version = "1.0.0"
display_name = "User Skill"
description = "Desc."
axis = "performance"
max_severity = "medium"
calibration_namespace = "user-perf"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(user.path(), "user.toml", user_toml);

        let skills = load_skills(bundled.path(), user.path()).unwrap();
        let bundled_skill = skills.iter().find(|s| s.manifest.name == "bundled-skill");
        let user_skill = skills.iter().find(|s| s.manifest.name == "user-skill");
        assert_eq!(bundled_skill.unwrap().trust_tier, TrustTier::Bundled);
        assert_eq!(user_skill.unwrap().trust_tier, TrustTier::User);
    }

    // ── Version validation ──

    #[test]
    fn invalid_version_rejected() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "test"
version = "not-semver"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    // ── Semver validation unit tests ──

    #[test]
    fn semver_validation() {
        assert!(is_valid_semver("1.0.0"));
        assert!(is_valid_semver("0.1.0"));
        assert!(is_valid_semver("123.456.789"));
        assert!(!is_valid_semver("1.0"));
        assert!(!is_valid_semver("1.0.0.0"));
        assert!(!is_valid_semver("not-semver"));
        assert!(!is_valid_semver(""));
        assert!(!is_valid_semver("1..0"));
        assert!(!is_valid_semver(".1.0"));
        assert!(!is_valid_semver("01.0.0"), "leading zeros rejected");
        assert!(!is_valid_semver("1.00.0"), "leading zeros rejected");
        assert!(!is_valid_semver("1.0.00"), "leading zeros rejected");
    }

    // ── Deterministic ordering ──

    #[test]
    fn skills_returned_in_sorted_order() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        write_skill(bundled.path(), "zzz.toml", &minimal_toml("zzz"));

        let toml_aaa = r#"
name = "aaa"
version = "1.0.0"
display_name = "AAA"
description = "Desc."
axis = "performance"
max_severity = "low"
calibration_namespace = "aaa-ns"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "aaa.toml", toml_aaa);

        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        let names: Vec<&str> = skills.iter().map(|s| s.manifest.name.as_str()).collect();
        assert_eq!(names, vec!["aaa", "zzz"]);
    }

    // ── sha256 is populated ──

    #[test]
    fn loaded_skill_has_sha256() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        write_skill(bundled.path(), "test.toml", &minimal_toml("test"));
        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(
            skills[0].manifest_sha256.len(),
            64,
            "SHA-256 hex digest should be 64 chars"
        );
    }

    // ── All axis variants parse ──

    #[test]
    fn all_axis_variants_deserialize() {
        let axes = [
            "correctness",
            "security",
            "performance",
            "testing",
            "architecture",
            "readability",
            "docs",
            "ml-ops",
            "scalability",
            "custom",
        ];
        for axis_str in axes {
            let toml_str = format!(
                r#"
name = "test-{axis_str}"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "{axis_str}"
max_severity = "info"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#
            );
            let result: Result<SkillManifest, _> = toml::from_str(&toml_str);
            assert!(
                result.is_ok(),
                "axis variant {axis_str:?} should deserialize: {:?}",
                result.err()
            );
        }
    }

    // ── All severity variants work as max_severity ──

    #[test]
    fn all_severity_variants_deserialize_as_max_severity() {
        for sev in ["critical", "high", "medium", "low", "info"] {
            let toml_str = format!(
                r#"
name = "test-{sev}"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "{sev}"

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#
            );
            let result: Result<SkillManifest, _> = toml::from_str(&toml_str);
            assert!(
                result.is_ok(),
                "severity {sev:?} should deserialize: {:?}",
                result.err()
            );
        }
    }

    // ── Capability mode variants ──

    #[test]
    fn all_capability_modes_deserialize() {
        let modes = [
            "pure",
            "indexed",
            "toolful",
            "binary-analyzer",
            "binary-tool-server",
        ];
        for mode in modes {
            let toml_str = format!(
                r#"
name = "test"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "info"

[capability]
mode = "{mode}"

[prompts]
primary = "prompt"
"#
            );
            let result: Result<SkillManifest, _> = toml::from_str(&toml_str);
            assert!(
                result.is_ok(),
                "capability mode {mode:?} should deserialize: {:?}",
                result.err()
            );
        }
    }

    // ── Empty preferred_model rejected ──

    #[test]
    fn empty_preferred_model_rejected() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let toml = r#"
name = "test"
version = "1.0.0"
display_name = "Test"
description = "Desc."
axis = "security"
max_severity = "high"
preferred_model = ""

[capability]
mode = "pure"

[prompts]
primary = "prompt"
"#;
        write_skill(bundled.path(), "bad.toml", toml);
        let err = load_error(bundled.path(), user.path());
        assert!(
            err.contains("bad.toml"),
            "the error must name the file: {err}"
        );
    }

    // ── Bundled skill TOML files parse correctly ──

    #[test]
    fn bundled_correctness_skill_loads() {
        let content = include_str!("../skills/correctness.toml");
        let manifest: SkillManifest = toml::from_str(content).unwrap();
        assert_eq!(manifest.name, "correctness");
        assert_eq!(manifest.version, "1.2.0");
        assert_eq!(manifest.display_name, "Correctness");
        assert_eq!(manifest.axis, Axis::Correctness);
        assert_eq!(manifest.max_severity, Severity::Critical);
        assert_eq!(manifest.target_findings, Some(10));
        assert_eq!(manifest.capability.mode, CapabilityMode::Pure);
        assert!(manifest.preferred_model.is_none());
        assert!(manifest.prompts.anthropic.is_some());
        assert!(manifest.prompts.openai.is_some());
        assert!(manifest.prompts.google.is_some());
        validate_manifest(&manifest, Path::new("skills/correctness.toml")).unwrap();
    }

    #[test]
    fn bundled_security_skill_loads() {
        let content = include_str!("../skills/security.toml");
        let manifest: SkillManifest = toml::from_str(content).unwrap();
        assert_eq!(manifest.name, "security");
        assert_eq!(manifest.version, "1.2.0");
        assert_eq!(manifest.display_name, "Security");
        assert_eq!(manifest.axis, Axis::Security);
        assert_eq!(manifest.max_severity, Severity::Critical);
        assert_eq!(manifest.target_findings, Some(10));
        assert_eq!(manifest.capability.mode, CapabilityMode::Pure);
        assert!(manifest.preferred_model.is_none());
        assert!(manifest.prompts.anthropic.is_some());
        assert!(manifest.prompts.openai.is_some());
        assert!(manifest.prompts.google.is_some());
        validate_manifest(&manifest, Path::new("skills/security.toml")).unwrap();
    }

    #[test]
    fn bundled_testing_antipatterns_skill_loads() {
        let content = include_str!("../skills/testing-antipatterns.toml");
        let manifest: SkillManifest = toml::from_str(content).unwrap();
        assert_eq!(manifest.name, "testing-antipatterns");
        assert_eq!(manifest.version, "1.0.0");
        assert_eq!(manifest.display_name, "Testing Antipatterns");
        assert_eq!(manifest.axis, Axis::Testing);
        assert_eq!(manifest.max_severity, Severity::High);
        assert_eq!(manifest.target_findings, Some(8));
        assert_eq!(manifest.capability.mode, CapabilityMode::Pure);
        assert!(manifest.preferred_model.is_none());
        assert!(manifest.prompts.anthropic.is_some());
        assert!(manifest.prompts.openai.is_some());
        assert!(manifest.prompts.google.is_some());
        validate_manifest(&manifest, Path::new("skills/testing-antipatterns.toml")).unwrap();
    }

    // ── Source path is recorded ──

    #[test]
    fn source_path_recorded() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        write_skill(bundled.path(), "test.toml", &minimal_toml("test"));
        let skills = load_skills_dirs_only(bundled.path(), user.path()).unwrap();
        assert!(
            skills[0].source_path.ends_with("skills/test.toml"),
            "source_path should end with skills/test.toml: {:?}",
            skills[0].source_path
        );
    }

    // ── Public loader always includes compile-time embedded defaults ──

    #[test]
    fn load_skills_includes_embedded_defaults() {
        // Empty temp dirs: any result must come from the embedded set.
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();

        let skills = load_skills(bundled.path(), user.path()).unwrap();
        assert!(
            !skills.is_empty(),
            "public load_skills must surface embedded defaults even with empty dirs"
        );

        // Derive the expected skill names straight from EMBEDDED_SKILLS so this
        // test tracks the const and cannot be masked by the dirs-only seam.
        let expected: Vec<String> = EMBEDDED_SKILLS
            .iter()
            .map(|(_, content)| {
                toml::from_str::<SkillManifest>(content)
                    .expect("embedded skill must parse")
                    .name
            })
            .collect();
        assert!(!expected.is_empty(), "EMBEDDED_SKILLS must not be empty");

        let loaded_names: Vec<&str> = skills.iter().map(|s| s.manifest.name.as_str()).collect();
        for name in &expected {
            assert!(
                loaded_names.contains(&name.as_str()),
                "embedded skill {name:?} missing from load_skills output: {loaded_names:?}"
            );
        }
    }

    /// A copy of a built-in manifest beside the binary that differs from it
    /// (here: `testing-antipatterns` from before #631, with no
    /// `test_files_only`) is an error naming the file, not a silent
    /// replacement. An identical copy loads, and the built-in keeps its gate.
    #[test]
    fn a_differing_bundled_copy_of_a_built_in_skill_is_an_error() {
        let shipped = include_str!("../skills/testing-antipatterns.toml");
        let user = tempdir().unwrap();

        let stale = tempdir().unwrap();
        write_skill(
            stale.path(),
            "testing-antipatterns.toml",
            &shipped_testing_manifest_with("\ntest_files_only = true\n", "\n"),
        );
        let err = load_skills(stale.path(), user.path())
            .expect_err("a differing copy must not replace the built-in")
            .to_string();
        assert!(
            err.contains("testing-antipatterns.toml") && err.contains("built-in"),
            "{err}"
        );

        let same = tempdir().unwrap();
        write_skill(same.path(), "testing-antipatterns.toml", shipped);
        let skills = load_skills(same.path(), user.path()).unwrap();
        let ta = skills
            .iter()
            .find(|s| s.manifest.name == "testing-antipatterns")
            .unwrap();
        assert!(ta.manifest.test_files_only);
    }

    /// The shipped `testing-antipatterns` manifest with one edit. Panics
    /// unless `from` occurs exactly once, so a reformatted manifest breaks
    /// the fixture loudly instead of yielding an identical "edited" copy.
    fn shipped_testing_manifest_with(from: &str, to: &str) -> String {
        let shipped = include_str!("../skills/testing-antipatterns.toml");
        assert_eq!(
            shipped.matches(from).count(),
            1,
            "fixture edit {from:?} must match the shipped manifest exactly once"
        );
        shipped.replace(from, to)
    }

    /// #780: no two embedded skills may share an effective calibration
    /// namespace. The embedded loader claims each in a map, so a duplicate
    /// would silently hand one skill's verdicts to the other.
    #[test]
    fn embedded_skill_namespaces_are_unique() {
        let mut seen = HashMap::new();
        for (file, body) in EMBEDDED_SKILLS {
            let m = parse_embedded(file, body);
            if let Some(other) = seen.insert(m.effective_namespace().to_owned(), *file) {
                panic!(
                    "{file} and {other} share calibration namespace {:?}",
                    m.effective_namespace()
                );
            }
        }
    }

    /// #780: the stale-copy error's advice must work as stated. A user copy
    /// that keeps the built-in's namespace collides with it (here, as
    /// registered by an identical copy beside the binary); with its own
    /// `calibration_namespace` it loads and replaces the built-in.
    #[test]
    fn the_stale_copy_advice_works_as_stated() {
        let shipped = include_str!("../skills/testing-antipatterns.toml");
        let stale = tempdir().unwrap();
        write_skill(
            stale.path(),
            "testing-antipatterns.toml",
            &shipped_testing_manifest_with("\ntest_files_only = true\n", "\n"),
        );
        let empty = tempdir().unwrap();
        let advice = load_skills(stale.path(), empty.path())
            .expect_err("a differing copy must not replace the built-in")
            .to_string();
        assert!(advice.contains("calibration_namespace"), "{advice}");
        assert!(
            advice.len() - stale.path().display().to_string().len() < 220,
            "cause and one fix, not a paragraph: {advice}"
        );

        let beside = tempdir().unwrap();
        write_skill(beside.path(), "testing-antipatterns.toml", shipped);
        let edited =
            shipped_testing_manifest_with("\nversion = \"1.0.0\"\n", "\nversion = \"9.0.0\"\n");
        let same_ns = tempdir().unwrap();
        write_skill(same_ns.path(), "testing-antipatterns.toml", &edited);
        let err = format!(
            "{:#}",
            load_skills(beside.path(), same_ns.path()).expect_err("namespace collision")
        );
        assert!(err.contains("calibration namespace"), "{err}");
        // The same with no copy beside the binary: the built-in's own
        // namespace is claimed too, or the override's verdicts would
        // calibrate the built-in.
        let err = format!(
            "{:#}",
            load_skills(empty.path(), same_ns.path()).expect_err("collides with the built-in")
        );
        assert!(err.contains("calibration namespace"), "{err}");

        let own_ns = tempdir().unwrap();
        write_skill(
            own_ns.path(),
            "testing-antipatterns.toml",
            &format!("calibration_namespace = \"my-testing\"\n{edited}"),
        );
        let skills = load_skills(beside.path(), own_ns.path()).unwrap();
        let ta = skills
            .iter()
            .find(|s| s.manifest.name == "testing-antipatterns")
            .unwrap();
        assert_eq!(ta.manifest.version, "9.0.0");
        assert_eq!(ta.origin, SkillOrigin::User);
    }

    /// #780: a user override that cannot be used must fail the load. It was
    /// skipped with a `tracing::warn`, so the built-in quietly ran instead.
    #[test]
    fn a_broken_user_override_fails_instead_of_falling_back() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();
        write_skill(
            user.path(),
            "testing-antipatterns.toml",
            "name = \"testing-antipatterns\"\nversion = [",
        );
        let err = format!(
            "{:#}",
            load_skills(bundled.path(), user.path()).expect_err("broken override")
        );
        assert!(err.contains("testing-antipatterns.toml"), "{err}");
    }

    /// #782: axis selection ignores case, so two loaded skills whose names
    /// differ only in case are one axis with two definitions. A user
    /// `Testing-Antipatterns` (its own namespace, so nothing else objects)
    /// next to the built-in, or two such names in one directory, is an
    /// error naming both files.
    #[test]
    fn skill_names_that_differ_only_in_case_are_an_error() {
        let bundled = tempdir().unwrap();
        let user = tempdir().unwrap();
        write_skill(
            user.path(),
            "mine.toml",
            &shipped_testing_manifest_with(
                "name = \"testing-antipatterns\"\n",
                "name = \"Testing-Antipatterns\"\ncalibration_namespace = \"mine\"\n",
            ),
        );
        let err = format!(
            "{:#}",
            load_skills(bundled.path(), user.path()).expect_err("a case alias of a built-in")
        );
        assert!(
            err.contains("mine.toml") && err.contains("<embedded>/testing-antipatterns.toml"),
            "{err}"
        );

        let same_dir = tempdir().unwrap();
        write_skill(same_dir.path(), "a.toml", &minimal_toml("probe"));
        write_skill(
            same_dir.path(),
            "b.toml",
            &minimal_toml("Probe").replace(
                "max_severity",
                "calibration_namespace = \"b\"\nmax_severity",
            ),
        );
        let err = load_error(bundled.path(), same_dir.path());
        assert!(err.contains("a.toml") && err.contains("b.toml"), "{err}");
    }

    /// #780: a `skills` path the loader cannot read as a directory of
    /// manifests (a file, a symlinked directory, a symlinked manifest) is an
    /// error naming it, not a directory with nothing in it.
    #[cfg(unix)]
    #[test]
    fn an_unusable_skills_path_fails_the_load() {
        let bundled = tempdir().unwrap();

        let file = tempdir().unwrap();
        std::fs::write(file.path().join("skills"), "").unwrap();
        let err = load_error(bundled.path(), file.path());
        assert!(err.contains("skills"), "a file named skills: {err}");

        let target = tempdir().unwrap();
        write_skill(target.path(), "x.toml", &minimal_toml("x"));
        let linked_dir = tempdir().unwrap();
        std::os::unix::fs::symlink(
            target.path().join("skills"),
            linked_dir.path().join("skills"),
        )
        .unwrap();
        let err = load_error(bundled.path(), linked_dir.path());
        assert!(err.contains("symlink"), "a symlinked skills dir: {err}");

        let linked_file = tempdir().unwrap();
        std::fs::create_dir(linked_file.path().join("skills")).unwrap();
        std::os::unix::fs::symlink(
            target.path().join("skills/x.toml"),
            linked_file.path().join("skills/x.toml"),
        )
        .unwrap();
        let err = load_error(bundled.path(), linked_file.path());
        assert!(err.contains("x.toml"), "a symlinked manifest: {err}");
    }

    /// #758: an embedded manifest that does not parse is a build defect. It
    /// used to vanish from `embedded_skill_names`, so "all bundled axes"
    /// silently lost an axis; it must stop the program and name the file.
    #[test]
    #[should_panic(expected = "broken.toml")]
    fn embedded_skill_names_panics_naming_a_manifest_that_does_not_parse() {
        let manifests: &[(&str, &str)] = &[
            ("correctness.toml", EMBEDDED_SKILLS[0].1),
            ("broken.toml", "name = [unterminated"),
        ];
        let _ = manifest_names(manifests);
    }

    /// #758: the invariant itself. Every embedded manifest parses as a
    /// `SkillManifest` and contributes exactly one name.
    #[test]
    fn every_embedded_skill_manifest_parses_and_is_named() {
        for (file, body) in EMBEDDED_SKILLS {
            if let Err(e) = toml::from_str::<SkillManifest>(body) {
                panic!("embedded skill manifest {file} does not parse: {e}");
            }
        }
        assert_eq!(embedded_skill_names().len(), EMBEDDED_SKILLS.len());
    }
}
