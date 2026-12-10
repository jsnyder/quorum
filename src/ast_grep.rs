use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use ast_grep_config::{GlobalRules, RuleConfig, Severity as AstSeverity, from_yaml_string};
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

#[derive(serde::Deserialize)]
struct YamlWithMetadata {
    #[serde(default)]
    metadata: Option<RuleMetadata>,
}

/// Parse the optional `metadata` block from an ast-grep YAML rule string.
/// Returns `RuleMetadata::default()` when the block is absent or unparseable.
pub fn parse_rule_metadata(yaml_str: &str) -> RuleMetadata {
    match serde_yaml::from_str::<YamlWithMetadata>(yaml_str) {
        Ok(y) => y.metadata.unwrap_or_default(),
        Err(e) => {
            tracing::warn!(error = %e, "ast-grep: failed to parse rule metadata block");
            RuleMetadata::default()
        }
    }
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
        _ => None,
    }
}

/// Load ast-grep rules from bundled `rules/<lang>/`, the project's
/// `rules/<lang>/`, and the user rules root `<user_rules_dir>/<lang>/`.
///
/// `user_rules_dir` is passed in rather than derived from `HOME` (#558,
/// #716): the CLI resolves it from the state dir (`QUORUM_HOME`, else
/// `~/.quorum`) via `state_dir::user_rules_dir`, and tests pass a temp dir or
/// `None`. `None` loads no user rules.
///
/// Skips malformed rules with a warning. Returns sorted rule list for deterministic ordering.
pub fn load_rules(
    project_dir: &Path,
    user_rules_dir: Option<&Path>,
) -> (Vec<RuleConfig<SupportLang>>, HashMap<String, RuleMetadata>) {
    let mut rules = Vec::new();
    let mut metadata_map: HashMap<String, RuleMetadata> = HashMap::new();
    // Dedup key is `(language, id)` — bundled rules legitimately reuse ids
    // across grammars (e.g. `bind-all-interfaces` in both python and
    // javascript). Within a single grammar, a duplicate id is the bug:
    // ast-grep would double-fire and the user-vs-bundled override semantics
    // would be ambiguous (#145).
    let mut seen_ids: HashSet<(SupportLang, String)> = HashSet::new();
    let globals = GlobalRules::default();

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bundled_dir = manifest_dir.join("rules");
    let project_dir_rules = project_dir.join("rules");
    let roots: Vec<&Path> = [bundled_dir.as_path(), project_dir_rules.as_path()]
        .into_iter()
        .chain(user_rules_dir)
        .collect();

    for rules_dir in roots {
        // #120: top-level rules-root check. symlink_metadata does NOT follow
        // symlinks, unlike is_dir(). Without this, a symlink at the rules
        // root itself (e.g. ~/.quorum/rules -> /etc/) bypasses every other
        // guard. Codex review of the #120 plan flagged this gap.
        let rules_meta = match std::fs::symlink_metadata(rules_dir) {
            Ok(m) => m,
            Err(_) => continue, // not present is fine
        };
        if rules_meta.file_type().is_symlink() {
            tracing::warn!(
                path = %rules_dir.display(),
                "ast-grep: skipping symlinked rules root"
            );
            continue;
        }
        if !rules_meta.file_type().is_dir() {
            continue;
        }
        let Ok(lang_entries) = std::fs::read_dir(rules_dir) else {
            continue;
        };
        for lang_entry in lang_entries.flatten() {
            let lang_dir = lang_entry.path();
            // #120: per-lang-dir symlink check. Same threat model: a symlink
            // at ~/.quorum/rules/python -> /etc/ssh/ would let read_to_string
            // exfiltrate target content if we naively descended.
            let lang_meta = match std::fs::symlink_metadata(&lang_dir) {
                Ok(m) => m,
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
                tracing::warn!(
                    path = %lang_dir.display(),
                    "ast-grep: skipping symlinked lang directory"
                );
                continue;
            }
            if !lang_meta.file_type().is_dir() {
                continue;
            }
            let Ok(rule_entries) = std::fs::read_dir(&lang_dir) else {
                continue;
            };
            let mut rule_files: Vec<_> = rule_entries
                .flatten()
                .map(|e| e.path())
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
                    Err(e) => {
                        tracing::warn!(
                            path = %rule_path.display(),
                            error = %e,
                            "ast-grep: skipping rule file"
                        );
                        continue;
                    }
                };
                let meta = parse_rule_metadata(&yaml);
                match from_yaml_string::<SupportLang>(&yaml, &globals) {
                    Ok(parsed) => {
                        for rule in parsed {
                            // #145: dedupe by rule id across bundled+user trees.
                            // Bundled rules are scanned first (`[&bundled_dir, &user_dir]`),
                            // so a user rule colliding with a bundled id is dropped here
                            // and a structured warning surfaces the shadow attempt. This
                            // prevents both silent-shadow bugs and double-fire on every
                            // match (one finding per duplicate rule).
                            if !seen_ids.insert((rule.language, rule.id.clone())) {
                                tracing::warn!(
                                    rule_id = %rule.id,
                                    language = ?rule.language,
                                    path = %rule_path.display(),
                                    "ast-grep: skipping duplicate rule id within language (already loaded from another file)"
                                );
                                continue;
                            }
                            let meta_key =
                                format!("ast-grep:{}/{}", lang_name(&rule.language), rule.id);
                            metadata_map.insert(meta_key, meta.clone());
                            rules.push(rule);
                        }
                    }
                    Err(e) => {
                        eprintln!(
                            "ast-grep: skipping malformed rule {}: {}",
                            rule_path.display(),
                            e
                        );
                    }
                }
            }
        }
    }

    rules.sort_by(|a, b| a.id.cmp(&b.id));
    (rules, metadata_map)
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
        _ => vec![],
    }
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
        _ => "unknown",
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
        load_rules(project_dir, Some(&user))
    }

    use super::*;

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

    #[test]
    fn ext_to_language_unsupported() {
        assert_eq!(ext_to_language("go"), None);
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
        std::fs::write(rules_dir.join("bad.yml"), "not: valid: yaml: rule:").unwrap();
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
            let test_dir = lang_dir.join("tests");
            if !test_dir.is_dir() {
                continue;
            }
            let lang_name = lang_dir.file_name().unwrap().to_str().unwrap();
            let ext = match lang_name {
                "typescript" => "ts",
                "javascript" => "js",
                "python" => "py",
                "rust" => "rs",
                "yaml" => "yaml",
                "bash" => "sh",
                "hcl" => "tf",
                _ => continue,
            };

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
    fn load_rules_skips_symlinked_lang_directory() {
        // Adversarial: ~/.quorum/rules is a regular directory, but
        // ~/.quorum/rules/<lang> is a symlink to an arbitrary tree.
        // Per-lang-dir symlink_metadata gate must reject.
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        // Bundled-side control.
        let bundled_lang = project.path().join("rules").join("python");
        std::fs::create_dir_all(&bundled_lang).unwrap();
        std::fs::write(
            bundled_lang.join("safe.yml"),
            "id: safe-rule\nmessage: safe\nseverity: warning\nlanguage: python\nrule:\n  pattern: print($X)\n",
        ).unwrap();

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

        let (rules, _metadata) = load_with_home(project.path(), home.path());
        let ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        assert!(
            ids.contains(&"safe-rule".to_string()),
            "bundled rule should still load"
        );
        assert!(
            !ids.contains(&"evil-langlink".to_string()),
            "rule loaded from symlinked lang directory must be rejected; ids={ids:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_skips_symlinked_rule_file() {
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

        let (rules, _metadata) = load_with_home(project.path(), home.path());
        let ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        assert!(
            ids.contains(&"real-rule".to_string()),
            "real rule should load; ids={ids:?}"
        );
        assert!(
            !ids.contains(&"smuggled-rule".to_string()),
            "symlinked rule file must be rejected (O_NOFOLLOW); ids={ids:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_skips_non_regular_rule_file() {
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
        // rule from the socket file.
        let (rules, _metadata) = load_with_home(project.path(), home.path());
        let ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        assert!(
            ids.contains(&"real-rule".to_string()),
            "real rule should still load"
        );
        // No assertion on rule count — the socket has no rule id to check
        // against by name. The PRIMARY assertion is that load_rules
        // RETURNS within the test timeout, demonstrating no FIFO-class
        // hang. cargo test will kill the test on hang.
    }

    #[test]
    #[cfg(unix)]
    fn load_rules_skips_oversized_rule_file() {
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

        let (rules, _metadata) = load_with_home(project.path(), home.path());
        let ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        assert!(
            ids.contains(&"small-rule".to_string()),
            "small rule should load; ids={ids:?}"
        );
        assert!(
            !ids.contains(&"oversized-rule".to_string()),
            "rule file >1 MiB must be skipped; ids={ids:?}"
        );
    }

    // ── #145: duplicate rule IDs across bundled+user dirs ──

    #[test]
    fn load_rules_deduplicates_user_overriding_bundled_id() {
        // Adversarial: a user rule shares its `id` with a bundled rule.
        // Today the loader silently emits both — `scan_file` then double-fires
        // on every match (one finding per duplicate rule). The bug is silent
        // shadowing / duplication. Expected behavior: the first-seen rule
        // wins, the duplicate is skipped with a structured warning, and the
        // returned set has at most one rule per id.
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
        let count = rules.iter().filter(|r| r.id == "shared-id").count();
        assert_eq!(
            count,
            1,
            "duplicate rule id `shared-id` must be deduplicated; found {count} copies in {:?}",
            rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn load_rules_no_double_fire_on_duplicate_rule_id() {
        // Behavioral consequence of dedup: scan_file must produce exactly one
        // finding per match site, not N where N = number of rule copies.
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

        let home = tempfile::tempdir().unwrap();
        let user_ts = home.path().join(".quorum").join("rules").join("typescript");
        std::fs::create_dir_all(&user_ts).unwrap();
        std::fs::write(user_ts.join("b.yml"), yaml).unwrap();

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
    fn load_rules_skips_symlinked_top_level_rules_dir() {
        // Adversarial: ~/.quorum/rules itself is a symlink to /etc/. The
        // top-level rules-root check must reject the whole tree before
        // descending — without it, every subsequent guard is moot.
        // (Codex review of #120 plan flagged this gap.)
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let project = tempdir().expect("project tempdir");
        let home = tempdir().expect("home tempdir");

        // Bundled-side control: a real rule the loader must still find.
        let bundled_lang = project.path().join("rules").join("python");
        std::fs::create_dir_all(&bundled_lang).unwrap();
        std::fs::write(
            bundled_lang.join("safe.yml"),
            "id: safe-rule\nmessage: safe\nseverity: warning\nlanguage: python\nrule:\n  pattern: print($X)\n",
        ).unwrap();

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

        let (rules, _metadata) = load_with_home(project.path(), home.path());
        let ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        assert!(
            ids.contains(&"safe-rule".to_string()),
            "bundled rule should still load; ids={ids:?}"
        );
        assert!(
            !ids.contains(&"evil-toplevel".to_string()),
            "rule loaded via symlinked top-level ~/.quorum/rules must be rejected; ids={ids:?}"
        );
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
        let meta = parse_rule_metadata(yaml);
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
        let meta = parse_rule_metadata(yaml);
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
        let meta = parse_rule_metadata(yaml);
        assert_eq!(meta.precision, PrecisionTier::Medium);
        assert_eq!(meta.judge, JudgeRequirement::Skip);
    }

    #[test]
    fn scan_file_sets_precision_tier_from_metadata() {
        let project_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fake_home = tempfile::tempdir().unwrap();
        let (rules, metadata) = load_with_home(&project_dir, fake_home.path());
        let source = "const x = foo as any;";
        let findings = scan_file(source, "ts", &rules, &metadata, "src/lib.rs");
        assert!(!findings.is_empty());
        // Default rules (no metadata block) should have precision High
        assert_eq!(findings[0].precision_tier, Some(PrecisionTier::High));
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
