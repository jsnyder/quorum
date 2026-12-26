//! Context7 enrichment (#843): library and framework documentation for the
//! review prompt, from Context7's search API (`GET {base}/v3/search`,
//! https://context7.com/docs/search-api).
//!
//! One search per (file, question). The skill axes each ask their own
//! question (`[context7] question` in `skills/*.toml`), so the security
//! axis gets security documentation and correctness gets behaviour and edge
//! cases; the single-prompt review asks the general question. The library
//! hints are the file's import-matched dependencies that pass the
//! enrichment policy, then the directory-detected frameworks, at most four
//! (the API's limit). The answer is untrusted: it is parsed field by field,
//! capped client-side to the policy's token budget at a section boundary,
//! and rendered inside a fenced block that the prompt builders neutralise.

use std::collections::BTreeMap;
use std::sync::Arc;

/// Documentation fetched for one question, labelled with the libraries it
/// was asked about.
#[derive(Debug, Clone)]
pub struct ContextDoc {
    pub library: String,
    pub content: String,
}

/// Context7's API in production. Tests point the fetcher at a local stub.
pub const CONTEXT7_BASE_URL: &str = "https://context7.com/api";

/// Where Context7 searches go: `QUORUM_CONTEXT7_BASE_URL` when set, else
/// [`CONTEXT7_BASE_URL`] (#849). Every search carries the Context7 key, so a
/// configured base passes the same validator as `QUORUM_BASE_URL`: https,
/// no credentials, context7.com or, with `QUORUM_ALLOW_PRIVATE_BASE_URL`, a
/// private address (a local stub or mirror). A base it rejects is an error,
/// never a quiet fall back to context7.com.
pub fn context7_base_url_from_env() -> anyhow::Result<String> {
    match std::env::var("QUORUM_CONTEXT7_BASE_URL") {
        Ok(base) => {
            crate::llm_client::validate_base_url(
                &base,
                &crate::llm_client::BaseUrlPolicy::context7_from_env(),
            )
            .map_err(|e| anyhow::anyhow!("QUORUM_CONTEXT7_BASE_URL rejected: {e}"))?;
            Ok(base)
        }
        Err(std::env::VarError::NotPresent) => Ok(CONTEXT7_BASE_URL.to_owned()),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("QUORUM_CONTEXT7_BASE_URL rejected: not valid Unicode")
        }
    }
}

/// Home Assistant's documentation, pinned rather than left to a fuzzy match
/// on the product name (#843 triage: the first search hit is not reliably
/// the docs site).
const HOME_ASSISTANT_LIBRARY_ID: &str = "/home-assistant/home-assistant.io";

/// The Context7 libraries a detected framework's documentation may come
/// from: its own docs, under every id Context7 indexes them. `library` is a
/// hint, not a filter, so an answer also carries sections from other
/// libraries (#864: integration-developer docs and ESPHome for a Home
/// Assistant search). Empty for a framework with no list.
fn framework_libraries(framework: &str) -> &'static [&'static str] {
    match framework {
        "home-assistant" => &[HOME_ASSISTANT_LIBRARY_ID, "/websites/home-assistant_io"],
        "esphome" => &["/esphome/esphome.io", "/websites/esphome_io"],
        _ => &[],
    }
}

/// The API takes at most four `library` hints.
const MAX_LIBRARY_HINTS: usize = 4;

/// Token budget for a directory-detected framework, what the v1 path gave
/// a curated framework.
const FRAMEWORK_BUDGET: usize = 5000;

/// The most bytes of an answer read before the search is failed. Answers
/// measured 1.2k-8.4k tokens; this is two orders of magnitude above that.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;

/// One `/v3/search` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    /// The rendered question.
    pub query: String,
    /// Library hints: names, or exact Context7 IDs where known.
    pub libraries: Vec<String>,
    /// Sent only with a library hint, which the API requires.
    pub version: Option<String>,
    /// A soft preference ("Rust", "TypeScript").
    pub language: Option<&'static str>,
}

/// Why a search produced nothing. A 404 `no_documentation_found` is not
/// an error: it is `Ok(None)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchError {
    /// No `CONTEXT7_API_KEY` or `~/.context7_key`: no request is made.
    NoApiKey,
    /// The request or the answer failed. Redacted and capped for a log.
    Failed(String),
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoApiKey => {
                f.write_str("no Context7 API key (set CONTEXT7_API_KEY or ~/.context7_key)")
            }
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Fetches documentation; the HTTP implementation is [`Context7HttpFetcher`].
#[async_trait::async_trait]
pub trait ContextFetcher: Send + Sync {
    /// `Ok(Some(body))`: the JSON answer. `Ok(None)`: no documentation.
    async fn search(&self, req: &SearchRequest) -> Result<Option<String>, SearchError>;
}

/// Per-file Context7 counters. Stored under the v1 names in
/// `TelemetryEntry` (see `main.rs`), which they replace one for one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnrichmentMetrics {
    /// Searches whose answer put documentation in the prompt.
    pub searches_with_docs: u32,
    /// Searches answered with no documentation (404, or nothing in budget).
    pub searches_without_docs: u32,
    /// Searches that failed (HTTP or network error, unreadable answer).
    pub searches_failed: u32,
    /// Import-matched dependencies the policy left out.
    pub skipped_popular: u32,
    /// Answer sections dropped because they came from a library the file
    /// did not ask for (#864).
    pub sections_off_library: u32,
}

/// A question to ask for one file: `key` names who asks (a skill name, or
/// `""` for the single-prompt review), `template` is its question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocQuestion {
    pub key: String,
    pub template: String,
}

/// What one file's searches produced.
#[derive(Debug, Default)]
pub struct EnrichmentResult {
    /// Documentation per question key; a key with none is absent.
    pub docs: BTreeMap<String, ContextDoc>,
    pub metrics: EnrichmentMetrics,
    /// Searches that produced nothing for a reason other than "no docs",
    /// by question key.
    pub errors: Vec<(String, SearchError)>,
}

/// Normalize an import target to the dep name(s) it could match.
///
/// Handles two input shapes:
///
/// 1. **Production hydration form** (`hydration::populate_imports`):
///    `"{imported_symbol}: {full_statement}"`. Strip the `"{symbol}: "` prefix
///    and parse the statement:
///    - Rust `"Mutex: use tokio::sync::Mutex;"` -> `["tokio"]`
///    - Python `"join: from os.path import join"` -> `["os"]`
///    - Python `"sys: import sys"` -> `["sys"]`
///    - TS `"useState: import { useState } from 'react'"` -> `["react"]`
///    - TS scoped `"M: import { M } from '@nestjs/core'"` -> `["@nestjs/core"]`
///    - TS side-effect `"reflect-metadata: import 'reflect-metadata'"` -> `["reflect-metadata"]`
///
/// 2. **Clean module-path form** (used by tests and other callers):
///    - Rust `tokio::sync::Mutex` -> `["tokio"]`
///    - Python `fastapi.routing` -> `["fastapi"]`
///    - JS `react` -> `["react"]`
///    - JS scoped `@nestjs/core` -> `["@nestjs/core"]`
///    - JS scoped deep `@nestjs/common/decorators` -> `["@nestjs/common"]`
///    - Bare `@foo` -> `["@foo"]`
///    - Leading `::std::ptr` -> `["std"]` (skips empty heads)
pub fn normalize_import_to_dep_names(imp: &str) -> Vec<String> {
    // Production hydration form: "{symbol}: {statement}". Detection requires
    // both ": " and a recognized verb (`use`, `from`, `import`) — a clean
    // path like `tokio::sync::Mutex` has no ": " (no space) and falls through.
    if let Some((_symbol, rest)) = imp.split_once(": ") {
        let rest = rest.trim_start();
        if let Some(stmt) = strip_verb(rest, "use") {
            return parse_rust_use(stmt);
        }
        if let Some(stmt) = strip_verb(rest, "from") {
            return parse_python_from(stmt);
        }
        if let Some(stmt) = strip_verb(rest, "import") {
            // TS forms always carry a quoted source (`from '<pkg>'` or bare
            // `'<pkg>'` for side-effect imports). Python `import X.Y` does not.
            if let Some(pkg) = extract_quoted_source(stmt) {
                if is_go_module_path(&pkg) {
                    return vec![pkg];
                }
                return normalize_ts_package(&pkg);
            }
            return parse_python_import(stmt);
        }
    }
    normalize_clean(imp)
}

/// Return body after `verb` if `rest` starts with `verb` followed by EOS or whitespace.
/// Distinguishes a degenerate empty body (`"import "` -> `Some("")`) from a similar-looking
/// identifier (`"importable"` -> `None`), so detection doesn't fall through to
/// `normalize_clean` on a malformed-but-recognized statement.
fn strip_verb<'a>(rest: &'a str, verb: &str) -> Option<&'a str> {
    let tail = rest.strip_prefix(verb)?;
    if tail.is_empty() {
        return Some("");
    }
    let first = tail.chars().next()?;
    if first.is_whitespace() {
        Some(tail.trim_start())
    } else {
        None
    }
}

fn parse_rust_use(stmt: &str) -> Vec<String> {
    let stmt = stmt.trim().trim_end_matches(';').trim();

    // Outer-grouped form: `use {crate_a::A, crate_b::B};`. Each comma-separated
    // member contributes its own crate. Without this, `split("::")` returns
    // `"{crate_a"` and the whole import silently misses dep enrichment (CR6).
    if let Some(inner) = stmt.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        return inner
            .split(',')
            .filter_map(|seg| first_use_segment(seg.trim()))
            .collect();
    }

    // Standard form: `use crate::sub::Item;`, `use crate::{A, B};`, or
    // `use ::crate::Item;`. Skip empty leading segments so absolute paths
    // resolve to their crate (CR3).
    first_use_segment(stmt).map(|s| vec![s]).unwrap_or_default()
}

fn first_use_segment(s: &str) -> Option<String> {
    let head = s.split("::").find(|seg| !seg.is_empty())?.trim();
    let head = head.split_whitespace().next().unwrap_or(head);
    (!head.is_empty()).then(|| head.to_string())
}

fn parse_python_from(stmt: &str) -> Vec<String> {
    // stmt = "os.path import join"
    let module = stmt.split_whitespace().next().unwrap_or("");
    let head = module.split('.').next().unwrap_or("");
    if head.is_empty() {
        return Vec::new();
    }
    vec![head.to_string()]
}

fn parse_python_import(stmt: &str) -> Vec<String> {
    // stmt is the body after "import ": "sys", "os.path as p",
    // "os, sys, json", "os.path, urllib.parse as up", possibly with a
    // trailing inline comment ("os  # bootstrap") or trailing comma.
    // For each comma-separated segment: drop `as <alias>`, collapse
    // dotted submodule to root, skip empties.
    let body = stmt.split('#').next().unwrap_or(stmt);
    let mut out = Vec::new();
    for seg in body.split(',') {
        let token = seg.split_whitespace().next().unwrap_or("");
        let head = token.split('.').next().unwrap_or("");
        if !head.is_empty() {
            out.push(head.to_string());
        }
    }
    out
}

fn extract_quoted_source(stmt: &str) -> Option<String> {
    for delim in ['\'', '"'] {
        if let Some(start) = stmt.find(delim) {
            let after = &stmt[start + 1..];
            if let Some(end) = after.find(delim) {
                return Some(after[..end].to_string());
            }
        }
    }
    None
}

fn is_go_module_path(pkg: &str) -> bool {
    pkg.contains('/') && pkg.split('/').next().is_some_and(|host| host.contains('.'))
}

fn strip_go_version_suffix(name: &str) -> &str {
    if let Some(pos) = name.rfind("/v") {
        let suffix = &name[pos + 2..];
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return &name[..pos];
        }
    }
    name
}

fn normalize_ts_package(pkg: &str) -> Vec<String> {
    if let Some(stripped) = pkg.strip_prefix('@') {
        let parts: Vec<&str> = stripped.splitn(3, '/').collect();
        if parts.len() >= 2 {
            return vec![format!("@{}/{}", parts[0], parts[1])];
        }
        return vec![pkg.to_string()];
    }
    let head = pkg.split('/').next().unwrap_or(pkg);
    if head.is_empty() {
        return Vec::new();
    }
    vec![head.to_string()]
}

fn normalize_clean(imp: &str) -> Vec<String> {
    if let Some(stripped) = imp.strip_prefix('@') {
        let parts: Vec<&str> = stripped.splitn(3, '/').collect();
        if parts.len() >= 2 {
            return vec![format!("@{}/{}", parts[0], parts[1])];
        }
        return vec![imp.to_string()];
    }
    let head = imp
        .split(&['.', '/', ':'][..])
        .find(|s| !s.is_empty())
        .unwrap_or(imp)
        .to_string();
    vec![head]
}

/// The API's limit on `query` (openapi.json, `SearchQueryParam.maxLength`).
const MAX_QUESTION_CHARS: usize = 2000;

/// How many imported symbols a question names.
const MAX_QUESTION_SYMBOLS: usize = 8;

/// Fill a `[context7] question` template (#843) for one file:
/// `{libraries}` with the library hints, `{symbols}` with the names the file
/// imports from them, `{language}` with the file's language. The result is
/// what Context7 reranks its documentation against, so an empty list reads
/// as a phrase rather than leaving a gap.
pub fn render_question(
    template: &str,
    libraries: &[String],
    symbols: &[String],
    language: &str,
) -> String {
    let libraries_text = if libraries.is_empty() {
        "the libraries this file uses".to_string()
    } else {
        join_natural(libraries)
    };
    let symbols: Vec<String> = symbols.iter().take(MAX_QUESTION_SYMBOLS).cloned().collect();
    let symbols_text = if !symbols.is_empty() {
        join_natural(&symbols)
    } else if libraries.len() == 1 {
        "the parts of its API this file uses".to_string()
    } else {
        "the parts of their API this file uses".to_string()
    };
    let language_text = display_language(language).unwrap_or("this codebase");
    let rendered = template
        .replace("{libraries}", &libraries_text)
        .replace("{symbols}", &symbols_text)
        .replace("{language}", language_text);
    rendered.chars().take(MAX_QUESTION_CHARS).collect()
}

/// What the question's `{symbols}` names (#843): the names the file
/// imports from its hinted libraries; for a file that imports nothing from
/// them, the constructs of a detected framework found in the file.
pub fn question_symbols(
    import_symbols: &[String],
    curated_frameworks: &[String],
    source: &str,
) -> Vec<String> {
    if !import_symbols.is_empty() {
        return import_symbols.to_vec();
    }
    if curated_frameworks.iter().any(|f| f == "home-assistant") {
        let found = home_assistant_constructs(source);
        if found.is_empty() {
            return vec![HOME_ASSISTANT_TOPIC.to_owned()];
        }
        return found;
    }
    Vec::new()
}

/// What an HA question names when the file uses none of the constructs
/// below: the v1 curated topic, as a phrase.
const HOME_ASSISTANT_TOPIC: &str = "automations, templates, triggers and conditions";

/// How many constructs an HA question names.
const MAX_HA_CONSTRUCTS: usize = 6;

/// The Home Assistant constructs present in a file, in order of first
/// appearance: trigger platforms, templates and template functions,
/// conditions, blueprints and `input_*` helpers. A scan of the raw text: a
/// YAML file imports nothing, so this is what the question can name.
fn home_assistant_constructs(source: &str) -> Vec<String> {
    static PATTERNS: std::sync::LazyLock<Vec<(regex::Regex, &'static str)>> =
        std::sync::LazyLock::new(|| {
            [
                // `- trigger: state` (2024.10+) names the platform itself.
                (r"(?m)^[ \t-]*trigger:[ \t]*([a-z_]+)[ \t]*$", "{} trigger"),
                (r"\bvalue_template\b", "value_template"),
                (r"(?m)^[ \t-]*template:", "template entities"),
                (r"\bstates\(", "states()"),
                (r"\bstate_attr\(", "state_attr()"),
                (r"\bas_timestamp\(", "as_timestamp()"),
                (r"(?m)^[ \t-]*condition:", "conditions"),
                (r"\bblueprint\b", "blueprints"),
                (
                    r"\b(input_(?:boolean|number|select|text|datetime|button))\b",
                    "{}",
                ),
            ]
            .into_iter()
            .map(|(re, label)| (regex::Regex::new(re).expect("static pattern"), label))
            .collect()
        });
    let mut found: Vec<(usize, String)> = Vec::new();
    for (re, label) in PATTERNS.iter() {
        for c in re.captures_iter(source) {
            let at = c.get(0).map_or(0, |m| m.start());
            let name = c.get(1).map_or(String::new(), |m| m.as_str().to_owned());
            found.push((at, label.replace("{}", &name)));
        }
    }
    // A `platform:` under a `trigger:` key (the older syntax) is a trigger
    // platform; elsewhere it names an integration, not a trigger.
    if let Some(trigger_at) = source.find("trigger:") {
        static PLATFORM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?m)^[ \t-]*platform:[ \t]*([a-z_]+)").expect("static pattern")
        });
        for c in PLATFORM.captures_iter(&source[trigger_at..]) {
            if let Some(m) = c.get(1) {
                found.push((trigger_at + m.start(), format!("{} trigger", m.as_str())));
            }
        }
    }
    found.sort_by_key(|(at, _)| *at);
    let mut out: Vec<String> = Vec::new();
    for (_, label) in found {
        if !out.contains(&label) {
            out.push(label);
        }
    }
    out.truncate(MAX_HA_CONSTRUCTS);
    out
}

/// `a`, `a and b`, `a, b and c`.
fn join_natural(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// An imported name fit to put in a question: identifier characters and
/// path separators only, so a hydration oddity cannot carry prose (or a
/// placeholder) into the query.
fn is_plain_symbol(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | ':' | '.'))
}

/// The language as Context7's `language` preference and the question name
/// it ("TypeScript", not "typescript"). `None` for a language with no name
/// worth sending.
pub fn display_language(lang: &str) -> Option<&'static str> {
    Some(match lang.to_ascii_lowercase().as_str() {
        "rust" => "Rust",
        "python" => "Python",
        "typescript" | "tsx" => "TypeScript",
        "javascript" | "jsx" => "JavaScript",
        "go" => "Go",
        "yaml" | "yml" => "YAML",
        "bash" | "sh" | "zsh" => "Bash",
        "hcl" | "terraform" | "tf" => "HCL",
        "dockerfile" => "Dockerfile",
        "cpp" | "c++" => "C++",
        _ => return None,
    })
}

/// One section of a `/v3/search` answer, rendered.
struct DocSection {
    rank: u64,
    text: String,
}

/// Characters per token, the estimate the old `tokens` parameter used.
const CHARS_PER_TOKEN: usize = 4;

/// Parse a `/v3/search` JSON answer (`codeSnippets` and `infoSnippets`, one
/// 1-based `rank` across both) and render it in rank order within
/// `budget_tokens`. The API has no `tokens` parameter, so the budget is
/// enforced here: sections are kept whole, in rank order, when they fit; a
/// section that does not fit is skipped (a later, shorter one may still
/// fit), and the text ends with a line naming how many were cut. With
/// `allowed`, a section whose `libraryId` is not in it is dropped before the
/// budget (#864); the second value counts them. The text is `None` when no
/// section fits or the answer has none. The answer is untrusted: missing or
/// mistyped fields are skipped, never trusted for size.
pub fn render_search_answer(
    body: &str,
    budget_tokens: usize,
    allowed: Option<&[&str]>,
) -> anyhow::Result<(Option<String>, u32)> {
    let json: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| anyhow::anyhow!("Context7 answer is not JSON: {e}"))?;
    let mut sections: Vec<DocSection> = Vec::new();
    let mut off_library: u32 = 0;
    let mut from_allowed = |s: &serde_json::Value| {
        let ok = allowed.is_none_or(|ids| {
            s.get("libraryId")
                .and_then(|id| id.as_str())
                .is_some_and(|id| ids.contains(&id))
        });
        if !ok {
            off_library += 1;
        }
        ok
    };
    let str_of = |v: &serde_json::Value, k: &str| -> String {
        v.get(k)
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let rank_of =
        |v: &serde_json::Value| v.get("rank").and_then(|r| r.as_u64()).unwrap_or(u64::MAX);
    for s in json["codeSnippets"].as_array().into_iter().flatten() {
        let code: Vec<String> = s["codeList"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| str_of(c, "code"))
            .filter(|c| !c.is_empty())
            .collect();
        if code.is_empty() || !from_allowed(s) {
            continue;
        }
        let mut text = format!(
            "#### {} ({})\n",
            str_of(s, "codeTitle"),
            str_of(s, "libraryId")
        );
        let description = str_of(s, "codeDescription");
        if !description.is_empty() {
            text.push_str(&description);
            text.push('\n');
        }
        text.push_str(&code.join("\n\n"));
        sections.push(DocSection {
            rank: rank_of(s),
            text,
        });
    }
    for s in json["infoSnippets"].as_array().into_iter().flatten() {
        let content = str_of(s, "content");
        if content.is_empty() || !from_allowed(s) {
            continue;
        }
        let title = Some(str_of(s, "breadcrumb"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| str_of(s, "pageTitle"));
        let text = format!("#### {} ({})\n{content}", title, str_of(s, "libraryId"));
        sections.push(DocSection {
            rank: rank_of(s),
            text,
        });
    }
    sections.sort_by_key(|s| s.rank);

    let total = sections.len();
    let budget_chars = budget_tokens.saturating_mul(CHARS_PER_TOKEN);
    let mut out = String::new();
    let mut kept = 0;
    for section in &sections {
        let needed = section.text.len() + if out.is_empty() { 0 } else { 2 };
        if out.len() + needed > budget_chars {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&section.text);
        kept += 1;
    }
    if kept == 0 {
        return Ok((None, off_library));
    }
    if kept < total {
        out.push_str(&format!(
            "\n\n[Context7: {} of {total} sections cut at the {budget_tokens}-token budget]",
            total - kept
        ));
    }
    Ok((Some(out), off_library))
}

/// What one file's searches ask about: the library hints, how the question
/// names them, the symbols the file imports from them, the version and the
/// token budget.
#[derive(Debug, Default)]
struct SearchPlan {
    hints: Vec<String>,
    labels: Vec<String>,
    symbols: Vec<String>,
    version: Option<String>,
    budget: usize,
    skipped_popular: u32,
    /// The libraries an answer's sections may come from, when every hint
    /// has a list ([`framework_libraries`]). `None` with a dependency hint:
    /// it is sent as a name, and no answer says which library Context7
    /// resolved it to, so there is no id to hold its sections to.
    allowed: Option<Vec<&'static str>>,
}

/// Whether the manifest's `dep_name` is what code imports as `import_name`.
/// Python installs `pydantic-settings` and imports `pydantic_settings`, and
/// its package names ignore case; every other language must match exactly.
/// Compared here, not rewritten in the manifest parser as Cargo's names are,
/// because Context7 is asked for the name as the manifest spells it.
pub fn is_imported_as(dep_name: &str, language: &str, import_name: &str) -> bool {
    dep_name == import_name
        || (language == "python"
            && dep_name
                .replace('-', "_")
                .eq_ignore_ascii_case(&import_name.replace('-', "_")))
}

/// Import-matched dependencies, in import order, deduplicated.
fn import_matched_deps<'a>(
    deps: &'a [crate::dep_manifest::Dependency],
    imports: &[String],
) -> Vec<&'a crate::dep_manifest::Dependency> {
    let mut matched: Vec<&crate::dep_manifest::Dependency> = Vec::new();
    for imp in imports {
        for name in normalize_import_to_dep_names(imp) {
            if let Some(dep) = deps
                .iter()
                // The exact name first: a Python `foo-bar` must not take the
                // import of an npm `foo_bar` listed after it.
                .find(|d| d.name == name)
                .or_else(|| {
                    deps.iter()
                        .find(|d| is_imported_as(&d.name, &d.language, &name))
                })
                .or_else(|| match_go_import_to_dep(&name, deps))
                && !matched.iter().any(|d| d.name == dep.name)
            {
                matched.push(dep);
            }
        }
        if let Some(dep) = match_go_import_to_dep(imp, deps)
            && !matched.iter().any(|d| d.name == dep.name)
        {
            matched.push(dep);
        }
    }
    matched
}

/// Decide the library hints for a file: directory-detected frameworks
/// first (they bypass the policy, as they always have), then the
/// import-matched dependencies the policy keeps (budget from the policy),
/// at most [`MAX_LIBRARY_HINTS`]. A version is sent only for a single hint: with
/// several, the API applies one version to all of them as a preference,
/// which is wrong for dependencies at different versions. A detected
/// framework's version is the one the repository states
/// (`framework_versions`, #845); a dependency's is its manifest's.
fn plan_search(
    deps: &[crate::dep_manifest::Dependency],
    curated_frameworks: &[String],
    framework_versions: &BTreeMap<String, String>,
    imports: &[String],
    policy: &crate::enrichment_policy::EnrichmentPolicy,
) -> SearchPlan {
    let mut plan = SearchPlan::default();
    // Names already hinted, frameworks with the package names they are
    // imported under, so a dependency is not hinted twice.
    let mut included: Vec<&str> = Vec::new();
    let mut versions: Vec<Option<String>> = Vec::new();
    let mut allowed: Vec<&'static str> = Vec::new();
    let mut every_hint_listed = true;
    // Detected frameworks claim hints first (they bypass the policy and
    // are what the HA bail protects); dependencies fill the rest.
    for fw in curated_frameworks {
        if plan.hints.len() >= MAX_LIBRARY_HINTS {
            break;
        }
        if included.contains(&fw.as_str()) {
            continue;
        }
        included.push(fw);
        included.extend(framework_packages(fw).iter().copied());
        let (hint, label) = match fw.as_str() {
            "home-assistant" => (
                HOME_ASSISTANT_LIBRARY_ID.to_owned(),
                "Home Assistant".to_owned(),
            ),
            _ => (fw.clone(), fw.clone()),
        };
        plan.hints.push(hint);
        plan.labels.push(label);
        plan.budget += FRAMEWORK_BUDGET;
        let libraries = framework_libraries(fw);
        every_hint_listed &= !libraries.is_empty();
        allowed.extend(libraries);
        versions.push(framework_versions.get(fw.as_str()).cloned());
        // A framework on the skip-list (express, next) never reached the
        // dependency loop's symbols; its hint still names what the file
        // imports from it.
        collect_symbols(&mut plan.symbols, imports, deps, framework_packages(fw));
    }
    for dep in import_matched_deps(deps, imports) {
        if plan.hints.len() >= MAX_LIBRARY_HINTS {
            break;
        }
        if included.contains(&dep.name.as_str()) {
            // Hinted as a detected framework already, with its symbols.
            continue;
        }
        let budget = policy.token_budget_for(&dep.name, &dep.language, imports);
        if budget == 0 {
            plan.skipped_popular += 1;
            continue;
        }
        included.push(&dep.name);
        plan.hints.push(dep.name.clone());
        plan.labels.push(dep.name.clone());
        plan.budget += budget;
        versions.push(dep.version.clone());
        every_hint_listed = false;
        collect_symbols(&mut plan.symbols, imports, deps, &[dep.name.as_str()]);
    }
    if let [only] = versions.as_slice() {
        plan.version = only.clone().filter(|v| is_version_like(v));
    }
    plan.allowed = every_hint_listed.then_some(allowed);
    plan
}

/// The package names a detected framework is imported under, where they
/// differ from its name (`domain::detect_domain` maps `next` to `nextjs`).
fn framework_packages(framework: &str) -> &[&str] {
    match framework {
        "nextjs" => &["next"],
        "express" => &["express"],
        "react" => &["react"],
        "vue" => &["vue"],
        "fastify" => &["fastify"],
        "fastapi" => &["fastapi"],
        "django" => &["django"],
        "flask" => &["flask"],
        _ => &[],
    }
}

/// Add the names `imports` bring in from any of `packages` to `symbols`,
/// in import order, without repeats.
fn collect_symbols(
    symbols: &mut Vec<String>,
    imports: &[String],
    deps: &[crate::dep_manifest::Dependency],
    packages: &[&str],
) {
    for imp in imports {
        let names = normalize_import_to_dep_names(imp);
        let from_package = names.iter().any(|n| packages.contains(&n.as_str()))
            || deps.iter().any(|d| {
                packages.contains(&d.name.as_str())
                    && names
                        .iter()
                        .any(|n| is_imported_as(&d.name, &d.language, n))
            })
            || match_go_import_to_dep(imp, deps)
                .is_some_and(|d| packages.contains(&d.name.as_str()));
        if from_package
            && let Some(symbol) = imported_symbol(imp)
            && is_plain_symbol(&symbol)
            && !symbols.contains(&symbol)
        {
            symbols.push(symbol);
        }
    }
}

/// A manifest version the API accepts as one: an optional range operator,
/// then a digit (`0.8`, `^15.4.3`, `~1.2`, `v1.9.1`, `15.x`). `*`,
/// `latest`, paths and URLs are not sent; the API answers a version with no
/// digit with 400.
fn is_version_like(v: &str) -> bool {
    let v = v.trim();
    let rest = v.trim_start_matches(['^', '~', '=', '<', '>', 'v', 'V', ' ']);
    v.len() <= 40
        && rest.starts_with(|c: char| c.is_ascii_digit())
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '*'))
}

/// Search Context7 for one file, once per question, in parallel. Each
/// search takes a permit from `semaphore` (the review's `--parallel`
/// semaphore) while it runs. No library hint, no search: a question alone
/// would let Context7 pick libraries the file does not use.
/// `framework_versions` is what the repository states for its detected
/// frameworks ([`plan_search`]).
#[allow(clippy::too_many_arguments)]
pub async fn enrich_for_review_in_project(
    project_root: &std::path::Path,
    imports: &[String],
    curated_frameworks: &[String],
    framework_versions: &BTreeMap<String, String>,
    language: &str,
    source: &str,
    questions: &[DocQuestion],
    fetcher: Arc<dyn ContextFetcher>,
    semaphore: Option<Arc<tokio::sync::Semaphore>>,
) -> EnrichmentResult {
    let deps = crate::dep_manifest::parse_dependencies(project_root);
    let policy = crate::enrichment_policy::EnrichmentPolicy;
    let plan = plan_search(
        &deps,
        curated_frameworks,
        framework_versions,
        imports,
        &policy,
    );
    let mut result = EnrichmentResult::default();
    result.metrics.skipped_popular = plan.skipped_popular;
    if plan.hints.is_empty() || questions.is_empty() {
        return result;
    }

    let symbols = question_symbols(&plan.symbols, curated_frameworks, source);
    let mut searches = tokio::task::JoinSet::new();
    for q in questions {
        let req = SearchRequest {
            query: render_question(&q.template, &plan.labels, &symbols, language),
            libraries: plan.hints.clone(),
            version: plan.version.clone(),
            language: display_language(language),
        };
        let fetcher = Arc::clone(&fetcher);
        let semaphore = semaphore.clone();
        let key = q.key.clone();
        searches.spawn(async move {
            let _permit = match semaphore {
                Some(s) => s.acquire_owned().await.ok(),
                None => None,
            };
            let outcome = fetcher.search(&req).await;
            (key, outcome)
        });
    }

    let label = plan.labels.join(", ");
    let allowed = plan.allowed.as_deref();
    while let Some(joined) = searches.join_next().await {
        let (key, outcome) = match joined {
            Ok(done) => done,
            Err(e) => {
                result.metrics.searches_failed += 1;
                result.errors.push((
                    String::new(),
                    SearchError::Failed(format!("search task failed: {e}")),
                ));
                continue;
            }
        };
        match outcome {
            Ok(None) => result.metrics.searches_without_docs += 1,
            Ok(Some(body)) => match render_search_answer(&body, plan.budget, allowed) {
                Ok((Some(content), off_library)) => {
                    result.metrics.sections_off_library += off_library;
                    result.metrics.searches_with_docs += 1;
                    result.docs.insert(
                        key,
                        ContextDoc {
                            library: label.clone(),
                            content,
                        },
                    );
                }
                Ok((None, off_library)) => {
                    result.metrics.sections_off_library += off_library;
                    result.metrics.searches_without_docs += 1;
                }
                Err(e) => {
                    result.metrics.searches_failed += 1;
                    result.errors.push((
                        key,
                        SearchError::Failed(quorum::redact::for_log(&e.to_string(), 200)),
                    ));
                }
            },
            Err(SearchError::NoApiKey) => result.errors.push((key, SearchError::NoApiKey)),
            Err(e) => {
                result.metrics.searches_failed += 1;
                result.errors.push((key, e));
            }
        }
    }
    result
}

/// Match a Go import path to a module from go.mod using longest-prefix matching.
pub fn match_go_import_to_dep<'a>(
    import_path: &str,
    deps: &'a [crate::dep_manifest::Dependency],
) -> Option<&'a crate::dep_manifest::Dependency> {
    deps.iter()
        .filter(|d| d.language == "go")
        .filter(|d| import_path == d.name || import_path.starts_with(&format!("{}/", d.name)))
        .max_by_key(|d| d.name.len())
}

/// The name an import brings in, for the question's `{symbols}`.
///
/// Two input shapes (matches `normalize_import_to_dep_names`):
///   1. Production hydration `"{symbol}: {use|from|import ...}"`: the
///      imported symbol (`Mutex`, `useState`, `Deserialize`).
///   2. Clean form: the trailing path segment (`os.path.join` -> `join`);
///      a scoped `@scope/pkg` names no symbol.
fn imported_symbol(imp: &str) -> Option<String> {
    if let Some((symbol, rest)) = imp.split_once(": ") {
        let rest_trim = rest.trim();
        if rest_trim.starts_with("use ")
            || rest_trim.starts_with("from ")
            || rest_trim.starts_with("import ")
        {
            let symbol = symbol.trim();
            return (!symbol.is_empty()).then(|| symbol.to_string());
        }
    }
    if imp.starts_with('@') {
        return None;
    }
    imp.split(&['.', '/', ':'][..])
        .next_back()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Format context docs as a prompt section.
pub fn format_context_section(docs: &[ContextDoc]) -> String {
    if docs.is_empty() {
        return String::new();
    }
    let mut section = "## Framework Documentation (via Context7)\n\n".to_string();
    for doc in docs {
        // Wrap in fenced block to isolate fetched content from prompt instructions.
        // Sanitize triple backticks in content to prevent fence breakout.
        // `text` fence language: heterogeneous content (HCL, YAML, prose, Rust);
        // explicit `text` keeps Markdown renderers from highlighting as Bash by
        // default and makes the intent ("opaque blob, do not parse") explicit (N2).
        let sanitized = doc.content.replace("```", "'''");
        section.push_str(&format!(
            "### {}\n```text\n{}\n```\n\n",
            doc.library, sanitized
        ));
    }
    section
}

/// The Context7 API over HTTP. Sends `CONTEXT7_API_KEY` (or
/// `~/.context7_key`) as a bearer token; with neither, makes no request
/// and every search is [`SearchError::NoApiKey`], so a machine with no key
/// (every integration test, by `tests/support`) has no Context7 egress.
pub struct Context7HttpFetcher {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
}

impl Context7HttpFetcher {
    /// A fetcher for the API at `base_url` ([`CONTEXT7_BASE_URL`] in
    /// production). `Err` if the reqwest client cannot be built, so the
    /// timeout is never silently dropped (issue #66).
    pub fn new(base_url: &str, api_key: Option<String>) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // #570: bounded rather than none -- context7.com may legitimately
            // redirect -- but explicit, because this request carries the key
            // (reqwest drops `Authorization` on a cross-host redirect).
            .redirect(reqwest::redirect::Policy::limited(3))
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build Context7 reqwest client: {e}"))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
        })
    }

    /// [`Self::new`] with the key from `CONTEXT7_API_KEY`, else
    /// `~/.context7_key`.
    pub fn from_env(base_url: &str) -> anyhow::Result<Self> {
        let api_key = std::env::var("CONTEXT7_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| {
                // The user's own credential file, not quorum state, so it
                // stays under the user home even with QUORUM_HOME set.
                let home = quorum::state_dir::user_home()?;
                std::fs::read_to_string(home.join(".context7_key"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|k| !k.is_empty())
            });
        Self::new(base_url, api_key)
    }
}

/// Read at most [`MAX_ANSWER_BYTES`] of a response body.
async fn read_capped(mut resp: reqwest::Response) -> Result<String, SearchError> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| SearchError::Failed(quorum::redact::for_log(&e.to_string(), 200)))?
    {
        if buf.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err(SearchError::Failed(format!(
                "answer is over {MAX_ANSWER_BYTES} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[async_trait::async_trait]
impl ContextFetcher for Context7HttpFetcher {
    async fn search(&self, req: &SearchRequest) -> Result<Option<String>, SearchError> {
        let Some(api_key) = self.api_key.as_deref() else {
            return Err(SearchError::NoApiKey);
        };
        let mut params: Vec<(&str, &str)> = vec![("query", &req.query), ("type", "json")];
        for library in &req.libraries {
            params.push(("library", library));
        }
        if !req.libraries.is_empty()
            && let Some(version) = req.version.as_deref()
        {
            params.push(("version", version));
        }
        if let Some(language) = req.language {
            params.push(("language", language));
        }
        let resp = self
            .http
            .get(format!("{}/v3/search", self.base_url))
            .query(&params)
            .bearer_auth(api_key)
            .send()
            .await
            .map_err(|e| SearchError::Failed(quorum::redact::for_log(&e.to_string(), 200)))?;
        let status = resp.status();
        let body = read_capped(resp).await?;
        if status == reqwest::StatusCode::NOT_FOUND
            && serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|j| j.get("error").and_then(|e| e.as_str()).map(str::to_owned))
                .as_deref()
                == Some("no_documentation_found")
        {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(SearchError::Failed(format!(
                "HTTP {status}: {}",
                quorum::redact::for_log(&body, 200)
            )));
        }
        Ok(Some(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- normalize_import_to_dep_names: direct unit tests ---

    #[test]
    fn normalize_bare_import_returns_root() {
        assert_eq!(normalize_import_to_dep_names("tokio"), vec!["tokio"]);
    }

    #[test]
    fn normalize_module_path_returns_root_segment() {
        assert_eq!(
            normalize_import_to_dep_names("tokio::sync::Mutex"),
            vec!["tokio"]
        );
        assert_eq!(
            normalize_import_to_dep_names("fastapi.routing"),
            vec!["fastapi"]
        );
    }

    #[test]
    fn normalize_local_paths_yield_keyword_that_wont_match_real_deps() {
        // crate::foo / super::foo / self::foo: yield "crate"/"super"/"self".
        // These won't appear in any real Cargo.toml so import-set lookup misses harmlessly.
        // Pin this so a future "filter locals" change doesn't accidentally match a "crate" dep.
        assert_eq!(normalize_import_to_dep_names("crate::foo"), vec!["crate"]);
        assert_eq!(normalize_import_to_dep_names("super::foo"), vec!["super"]);
        assert_eq!(normalize_import_to_dep_names("self::foo"), vec!["self"]);
    }

    #[test]
    fn normalize_leading_colon_does_not_yield_empty_string() {
        let out = normalize_import_to_dep_names("::std::ptr");
        assert!(
            out.iter().all(|s| !s.is_empty()),
            "leading :: must not yield empty head: {out:?}"
        );
    }

    #[test]
    fn normalize_scoped_pkg_with_subpath_keeps_first_two_segments() {
        assert_eq!(
            normalize_import_to_dep_names("@nestjs/common/decorators"),
            vec!["@nestjs/common"]
        );
    }

    #[test]
    fn normalize_scoped_pkg_without_slash_kept_verbatim() {
        assert_eq!(normalize_import_to_dep_names("@foo"), vec!["@foo"]);
    }

    // --- normalize: production hydration format ---
    //
    // `hydration::populate_imports` emits `import_targets` as
    // `"{imported_name}: {full_use_statement}"` (e.g. `"Mutex: use tokio::sync::Mutex;"`).
    // Earlier tests above cover the *clean* form. These pin the *real* form
    // so the dep-based enrichment path doesn't silently no-op in production.

    #[test]
    fn normalize_rust_hydration_form_extracts_crate_name() {
        assert_eq!(
            normalize_import_to_dep_names("Mutex: use tokio::sync::Mutex;"),
            vec!["tokio"]
        );
        assert_eq!(
            normalize_import_to_dep_names("Deserialize: use serde::{Deserialize, Serialize};"),
            vec!["serde"]
        );
        assert_eq!(
            normalize_import_to_dep_names("Result: use anyhow::Result;"),
            vec!["anyhow"]
        );
    }

    #[test]
    fn normalize_rust_hydration_form_handles_absolute_paths() {
        // CR3: `use ::tokio::sync::Mutex;` (absolute path) used to return no
        // dep because split("::").next() yielded an empty leading segment.
        // Skip empties so absolute paths work like relative ones.
        assert_eq!(
            normalize_import_to_dep_names("Mutex: use ::tokio::sync::Mutex;"),
            vec!["tokio"]
        );
        assert_eq!(
            normalize_import_to_dep_names("HashMap: use ::std::collections::HashMap;"),
            vec!["std"]
        );
    }

    #[test]
    fn normalize_rust_hydration_form_handles_aliased_use() {
        // #288: `use chrono as time_lib;` must extract "chrono", not "chrono as time_lib".
        assert_eq!(
            normalize_import_to_dep_names("time_lib: use chrono as time_lib;"),
            vec!["chrono"]
        );
        assert_eq!(
            normalize_import_to_dep_names("tl: use chrono as tl;"),
            vec!["chrono"]
        );
    }

    #[test]
    fn parse_rust_use_alias_top_level() {
        assert_eq!(parse_rust_use("chrono as time_lib"), vec!["chrono"]);
        assert_eq!(parse_rust_use("foo as bar"), vec!["foo"]);
    }

    #[test]
    fn normalize_rust_hydration_form_skips_local_use_paths() {
        // `use crate::foo;` / `use self::bar;` / `use super::baz;` should not
        // resolve to a Cargo.toml dep — emit the keyword so downstream lookup
        // misses harmlessly (matches existing local-path contract).
        assert_eq!(
            normalize_import_to_dep_names("foo: use crate::foo;"),
            vec!["crate"]
        );
        assert_eq!(
            normalize_import_to_dep_names("bar: use self::bar;"),
            vec!["self"]
        );
        assert_eq!(
            normalize_import_to_dep_names("baz: use super::baz;"),
            vec!["super"]
        );
    }

    #[test]
    fn normalize_rust_hydration_form_extracts_all_crates_from_outer_grouped_use() {
        // CR6: outer-grouped `use {tokio::sync::Mutex, serde::Serialize};`
        // used to return `["{tokio"]` because parse_rust_use only handled the
        // inner-group form (`use serde::{A, B}`). Production hydration emits
        // one entry per imported symbol, so callers see N copies of the same
        // statement; each must extract every crate so dep-name lookup matches
        // any of them.
        let mut got =
            normalize_import_to_dep_names("Mutex: use {tokio::sync::Mutex, serde::Serialize};");
        got.sort();
        assert_eq!(got, vec!["serde", "tokio"]);
    }

    #[test]
    fn normalize_rust_hydration_form_outer_grouped_use_with_absolute_paths() {
        // Same fix applied per-segment: empty leading segments inside the
        // group must be skipped, so `use {::tokio::A, ::serde::B};` yields
        // both crates, not `["{"]`.
        let mut got = normalize_import_to_dep_names("A: use {::tokio::A, ::serde::B};");
        got.sort();
        assert_eq!(got, vec!["serde", "tokio"]);
    }

    #[test]
    fn normalize_rust_hydration_form_outer_grouped_use_with_single_member() {
        // Degenerate single-member group still works.
        assert_eq!(
            normalize_import_to_dep_names("Mutex: use {tokio::sync::Mutex};"),
            vec!["tokio"]
        );
    }

    #[test]
    fn normalize_python_hydration_form_extracts_module_root() {
        // `from os.path import join` -> root `os`
        assert_eq!(
            normalize_import_to_dep_names("join: from os.path import join"),
            vec!["os"]
        );
        // `import sys` -> `sys`
        assert_eq!(
            normalize_import_to_dep_names("sys: import sys"),
            vec!["sys"]
        );
        // `from fastapi import FastAPI` -> `fastapi`
        assert_eq!(
            normalize_import_to_dep_names("FastAPI: from fastapi import FastAPI"),
            vec!["fastapi"]
        );
    }

    // --- Bug 1: parse_python_import dropped trailing modules ---
    // Tests assert through the production hydrated form (not the bare helper)
    // because the original-sin antipattern from issue #29 was tests using a
    // synthetic input shape that didn't match what hydration emits.

    #[test]
    fn parse_python_import_returns_all_modules_in_comma_list() {
        assert_eq!(
            normalize_import_to_dep_names("join: import os, sys, json"),
            vec!["os", "sys", "json"]
        );
    }

    #[test]
    fn parse_python_import_strips_as_alias() {
        // `import sys as s` — alias is a local rename, the module is `sys`.
        assert_eq!(
            normalize_import_to_dep_names("s: import sys as s"),
            vec!["sys"]
        );
    }

    #[test]
    fn parse_python_import_dotted_returns_root_only_per_module() {
        // Dotted submodule collapses to root; alias must not leak as a fake module.
        assert_eq!(
            normalize_import_to_dep_names("path: import os.path, urllib.parse as up"),
            vec!["os", "urllib"]
        );
    }

    #[test]
    fn parse_python_import_skips_empty_segments_and_whitespace() {
        // Trailing comma + irregular whitespace must not yield empty heads.
        assert_eq!(
            normalize_import_to_dep_names("x: import   os  ,  sys ,"),
            vec!["os", "sys"]
        );
    }

    #[test]
    fn parse_python_import_strips_trailing_inline_comment() {
        // "import os  # bootstrap" -> ["os"], not ["os  # bootstrap"].
        assert_eq!(
            normalize_import_to_dep_names("os: import os  # bootstrap"),
            vec!["os"]
        );
    }

    #[test]
    fn parse_python_import_empty_body_returns_empty() {
        // No panic, no spurious empty-string head.
        assert_eq!(
            normalize_import_to_dep_names("nothing: import "),
            Vec::<String>::new()
        );
    }

    #[test]
    fn parse_python_from_relative_import_returns_empty() {
        // `from . import x` / `from .. import y` are package-relative imports;
        // the "module" is a dot, not a real dep. Must not yield "" or ".".
        assert_eq!(
            normalize_import_to_dep_names("x: from . import x"),
            Vec::<String>::new()
        );
        assert_eq!(
            normalize_import_to_dep_names("y: from .. import y"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn parse_python_import_does_not_break_ts_quoted_source_branch() {
        // Antipatterns reviewer MUST-FIX 1.2: a naive comma-split before the
        // quoted-source check would mangle `import 'reflect-metadata'` (which
        // has no `from` clause). The TS branch must stay exclusive.
        assert_eq!(
            normalize_import_to_dep_names("reflect-metadata: import 'reflect-metadata'"),
            vec!["reflect-metadata"]
        );
    }

    #[test]
    fn normalize_typescript_hydration_form_extracts_package_from_quoted_source() {
        // Named import: `import { useState } from 'react'` -> `react`
        assert_eq!(
            normalize_import_to_dep_names("useState: import { useState } from 'react'"),
            vec!["react"]
        );
        // Double quotes
        assert_eq!(
            normalize_import_to_dep_names("z: import { z } from \"zod\""),
            vec!["zod"]
        );
        // Scoped npm package: keep `@scope/name`
        assert_eq!(
            normalize_import_to_dep_names("Module: import { Module } from '@nestjs/core'"),
            vec!["@nestjs/core"]
        );
        // Scoped with subpath: trim to first two segments
        assert_eq!(
            normalize_import_to_dep_names("x: import { x } from '@nestjs/common/decorators'"),
            vec!["@nestjs/common"]
        );
        // Default import: `import express from 'express'` -> `express`
        assert_eq!(
            normalize_import_to_dep_names("express: import express from 'express'"),
            vec!["express"]
        );
        // Side-effect: `import 'reflect-metadata'`
        assert_eq!(
            normalize_import_to_dep_names("reflect-metadata: import 'reflect-metadata'"),
            vec!["reflect-metadata"]
        );
    }

    #[test]
    fn normalize_clean_paths_still_work_after_hydration_aware_parsing() {
        // Regression guard: the existing clean-form contract must keep working.
        // A future change that breaks bare `tokio` / `tokio::sync::Mutex` would
        // also break the test fixtures used by other modules.
        assert_eq!(normalize_import_to_dep_names("tokio"), vec!["tokio"]);
        assert_eq!(
            normalize_import_to_dep_names("tokio::sync::Mutex"),
            vec!["tokio"]
        );
        assert_eq!(
            normalize_import_to_dep_names("fastapi.routing"),
            vec!["fastapi"]
        );
    }

    // --- #843 seam 3: the question builder ---

    #[test]
    fn each_builtin_axis_renders_its_own_question_with_placeholders_filled() {
        let state = tempfile::tempdir().unwrap();
        let skills = quorum::skill_manifest::load_skills_without_beside_binary(state.path())
            .expect("built-in skills load");
        assert_eq!(
            skills.len(),
            quorum::skill_manifest::embedded_skill_names().len(),
            "only the built-ins are loaded"
        );
        let libraries = vec!["sqlx".to_string()];
        let symbols = vec!["PgPool".to_string(), "query_as".to_string()];
        let mut seen = std::collections::HashSet::new();
        for skill in &skills {
            assert!(
                skill.manifest.context7.is_some(),
                "built-in axis {} has no [context7] question",
                skill.manifest.name
            );
            let q = render_question(
                skill.manifest.context7_question(),
                &libraries,
                &symbols,
                "rust",
            );
            assert!(
                q.contains("sqlx") && q.contains("PgPool") && q.contains("query_as"),
                "{}: libraries and symbols not filled in: {q}",
                skill.manifest.name
            );
            assert!(
                !q.contains('{') && !q.contains('}'),
                "{}: a placeholder is left: {q}",
                skill.manifest.name
            );
            assert!(
                seen.insert(q.clone()),
                "{} asks the same question as another axis: {q}",
                skill.manifest.name
            );
        }
    }

    #[test]
    fn a_manifest_without_a_question_asks_the_general_one() {
        let manifest: quorum::skill_manifest::SkillManifest = toml::from_str(
            r#"
name = "custom-axis"
version = "1.0.0"
display_name = "Custom"
description = "An override without a [context7] table."
axis = "custom"
max_severity = "high"

[capability]
mode = "pure"

[prompts]
primary = "Review it."
"#,
        )
        .unwrap();
        assert_eq!(
            manifest.context7_question(),
            quorum::skill_manifest::GENERAL_CONTEXT7_QUESTION
        );
        let q = render_question(
            manifest.context7_question(),
            &["home-assistant".to_string(), "esphome".to_string()],
            &[],
            "yaml",
        );
        assert_eq!(
            q,
            "What should a code reviewer know about using the parts of their API this file uses \
             from home-assistant and esphome in YAML: correct usage, error handling and security \
             pitfalls?"
        );
    }

    // --- #843 seam 1: the wire ---

    fn rust_project(dependencies: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            format!(
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n\n[dependencies]\n{dependencies}"
            ),
        )
        .unwrap();
        dir
    }

    fn params(req: &wiremock::Request, key: &str) -> Vec<String> {
        req.url
            .query_pairs()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .collect()
    }

    fn builtin_questions(names: &[&str]) -> Vec<DocQuestion> {
        let state = tempfile::tempdir().unwrap();
        let skills = quorum::skill_manifest::load_skills_without_beside_binary(state.path())
            .expect("built-in skills load");
        names
            .iter()
            .map(|name| {
                let skill = skills
                    .iter()
                    .find(|s| s.manifest.name == *name)
                    .expect("built-in axis");
                DocQuestion {
                    key: skill.manifest.name.clone(),
                    template: skill.manifest.context7_question().to_owned(),
                }
            })
            .collect()
    }

    async fn stub_answering(status: u16, body: String) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        server
    }

    fn stub_fetcher(server: &wiremock::MockServer) -> Arc<dyn ContextFetcher> {
        Arc::new(Context7HttpFetcher::new(&server.uri(), Some("test-key".into())).unwrap())
    }

    #[tokio::test]
    async fn each_axis_asks_v3_search_its_own_question_with_the_library_hints() {
        let server = stub_answering(200, search_answer(&[(1, "SQLX-DOC")])).await;
        let questions = builtin_questions(&["security", "correctness"]);
        let project = rust_project("sqlx = \"0.8\"\ntower-http = { version = \"0.6\" }\n");
        let imports = vec![
            "PgPool: use sqlx::PgPool;".to_string(),
            "query_as: use sqlx::query_as;".to_string(),
        ];

        let result = enrich_for_review_in_project(
            project.path(),
            &imports,
            &[],
            &BTreeMap::new(),
            "rust",
            "",
            &questions,
            stub_fetcher(&server),
            None,
        )
        .await;

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.docs.keys().collect::<Vec<_>>(),
            ["correctness", "security"],
            "each axis gets its own docs"
        );
        assert!(result.docs.values().all(|d| d.content.contains("SQLX-DOC")));
        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 2, "one search per axis");
        let mut asked = Vec::new();
        for req in &sent {
            assert_eq!(req.url.path(), "/v3/search");
            assert_eq!(params(req, "library"), ["sqlx"]);
            assert_eq!(params(req, "version"), ["0.8"], "the manifest's version");
            assert_eq!(params(req, "language"), ["Rust"]);
            assert_eq!(params(req, "type"), ["json"]);
            assert!(
                params(req, "tokens").is_empty(),
                "v3 has no tokens parameter"
            );
            assert_eq!(
                req.headers.get("authorization").unwrap().to_str().unwrap(),
                "Bearer test-key"
            );
            asked.extend(params(req, "query"));
        }
        let mut expected: Vec<String> = questions
            .iter()
            .map(|q| {
                render_question(
                    &q.template,
                    &["sqlx".into()],
                    &["PgPool".into(), "query_as".into()],
                    "rust",
                )
            })
            .collect();
        asked.sort();
        expected.sort();
        assert_eq!(asked, expected, "each axis sends its rendered question");

        // Two hints: one version cannot describe both, so none is sent.
        let server = stub_answering(200, search_answer(&[(1, "DOC")])).await;
        let mut two = imports.clone();
        two.push("ServeDir: use tower_http::services::ServeDir;".into());
        enrich_for_review_in_project(
            project.path(),
            &two,
            &[],
            &BTreeMap::new(),
            "rust",
            "",
            &questions[..1],
            stub_fetcher(&server),
            None,
        )
        .await;
        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(params(&sent[0], "library"), ["sqlx", "tower_http"]);
        assert!(
            params(&sent[0], "version").is_empty(),
            "no version without a single library"
        );

        // No library hint: no search at all.
        let server = stub_answering(200, search_answer(&[(1, "DOC")])).await;
        let none = enrich_for_review_in_project(
            project.path(),
            &["HashMap: use std::collections::HashMap;".to_string()],
            &[],
            &BTreeMap::new(),
            "rust",
            "",
            &questions,
            stub_fetcher(&server),
            None,
        )
        .await;
        assert!(none.docs.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_detected_framework_is_searched_when_the_policy_skips_its_dependency() {
        let server = stub_answering(200, search_answer(&[(1, "EXPRESS-DOC")])).await;
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("package.json"),
            r#"{"dependencies": {"express": "^4.18.0"}}"#,
        )
        .unwrap();
        // express is on the mainstream skip-list; as a detected framework it
        // bypasses that policy, and it claims its hint before the dependency
        // loop, which then leaves the same name alone.
        let result = enrich_for_review_in_project(
            project.path(),
            &["Router: import { Router } from 'express'".to_string()],
            &["express".to_string()],
            &BTreeMap::new(),
            "javascript",
            "",
            &builtin_questions(&["security"]),
            stub_fetcher(&server),
            None,
        )
        .await;
        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1, "the framework is searched");
        assert_eq!(params(&sent[0], "library"), ["express"]);
        assert_eq!(result.metrics.skipped_popular, 0);
        assert!(result.docs.contains_key("security"));
    }

    #[tokio::test]
    async fn a_404_no_documentation_found_is_no_docs_and_no_error() {
        let server = stub_answering(
            404,
            r#"{"error":"no_documentation_found","message":"No documentation library matched the request."}"#
                .to_string(),
        )
        .await;
        let project = rust_project("sqlx = \"0.8\"\n");
        let result = enrich_for_review_in_project(
            project.path(),
            &["PgPool: use sqlx::PgPool;".to_string()],
            &[],
            &BTreeMap::new(),
            "rust",
            "",
            &builtin_questions(&["security"]),
            stub_fetcher(&server),
            None,
        )
        .await;
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert!(result.docs.is_empty());
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            result.metrics,
            EnrichmentMetrics {
                searches_without_docs: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_home_assistant_file_names_its_own_constructs_or_the_topic() {
        let ha = ["home-assistant".to_string()];
        let label = ["Home Assistant".to_string()];
        let automation = "automation:\n  - alias: Late\n    trigger:\n      - platform: state\n        entity_id: binary_sensor.door\n    condition:\n      - condition: template\n        value_template: \"{{ as_timestamp(now()) - as_timestamp(states.binary_sensor.door.last_changed) > 60 }}\"\n";
        let symbols = question_symbols(&[], &ha, automation);
        let q = render_question(
            quorum::skill_manifest::GENERAL_CONTEXT7_QUESTION,
            &label,
            &symbols,
            "yaml",
        );
        for construct in ["state trigger", "value_template", "as_timestamp()"] {
            assert!(q.contains(construct), "{construct} not named: {q}");
        }

        let plain = "light:\n  - platform: group\n    name: Kitchen\n";
        let none = "sensor:\n  - name: Kitchen\n";
        assert_eq!(
            question_symbols(&[], &ha, none),
            ["automations, templates, triggers and conditions"]
        );
        for template in ["How do {symbols} in {libraries} behave?", "{symbols}"] {
            for source in [plain, none] {
                let q = render_question(
                    template,
                    &label,
                    &question_symbols(&[], &ha, source),
                    "yaml",
                );
                assert!(
                    !q.contains("{symbols}") && !q.starts_with(' ') && !q.contains("  "),
                    "symbols slot left empty: {q:?}"
                );
            }
        }
        assert_eq!(
            question_symbols(&["PgPool".into()], &ha, automation),
            ["PgPool"],
            "import-derived symbols win"
        );
    }

    #[test]
    fn every_distinct_home_assistant_trigger_is_named_in_order() {
        let ha = ["home-assistant".to_string()];
        let platforms = "automation:\n  - trigger:\n      - platform: state\n        entity_id: binary_sensor.door\n      - platform: time\n        at: '07:00'\n      - platform: state\n        entity_id: binary_sensor.window\n";
        assert_eq!(
            question_symbols(&[], &ha, platforms),
            ["state trigger", "time trigger"]
        );
        let triggers = "automation:\n  - triggers:\n      - trigger: state\n        entity_id: binary_sensor.door\n      - trigger: time\n        at: '07:00'\n";
        assert_eq!(
            question_symbols(&[], &ha, triggers),
            ["state trigger", "time trigger"]
        );
    }

    #[test]
    fn a_detected_framework_claims_a_hint_before_dependencies_fill_the_rest() {
        let dep = |name: &str| crate::dep_manifest::Dependency {
            name: name.into(),
            language: "python".into(),
            version: None,
        };
        let deps: Vec<_> = ["alpha", "beta", "gamma", "delta"].map(dep).into();
        let imports: Vec<String> = ["alpha", "beta", "gamma", "delta"]
            .iter()
            .flat_map(|n| {
                [
                    format!("a: from {n} import a"),
                    format!("b: from {n} import b"),
                ]
            })
            .collect();
        let policy = crate::enrichment_policy::EnrichmentPolicy;
        let plan = plan_search(
            &deps,
            &["home-assistant".to_string()],
            &BTreeMap::new(),
            &imports,
            &policy,
        );
        assert_eq!(
            plan.hints,
            [HOME_ASSISTANT_LIBRARY_ID, "alpha", "beta", "gamma"],
            "the framework is hinted first; dependencies fill the rest"
        );
    }

    /// #845: the version a repository states for a detected framework goes
    /// with that framework's hint, and only when it is the only hint.
    #[test]
    fn a_stated_framework_version_is_sent_only_with_that_framework_alone() {
        let policy = crate::enrichment_policy::EnrichmentPolicy;
        let ha = ["home-assistant".to_string()];
        let versions = BTreeMap::from([("home-assistant".to_string(), "2026.12".to_string())]);
        let plan = plan_search(&[], &ha, &versions, &[], &policy);
        assert_eq!(plan.hints, [HOME_ASSISTANT_LIBRARY_ID]);
        assert_eq!(plan.version.as_deref(), Some("2026.12"));

        // A version for another framework is not this one's.
        let other = BTreeMap::from([("esphome".to_string(), "2026.11.0".to_string())]);
        assert_eq!(plan_search(&[], &ha, &other, &[], &policy).version, None);

        // With a second hint, one version cannot describe both.
        let deps = [crate::dep_manifest::Dependency {
            name: "alpha".into(),
            language: "python".into(),
            version: None,
        }];
        let imports = ["a: from alpha import a".to_string()];
        let both = plan_search(&deps, &ha, &versions, &imports, &policy);
        assert_eq!(both.hints.len(), 2, "{:?}", both.hints);
        assert_eq!(both.version, None);
    }

    /// #864: a search whose hints are all listed frameworks keeps only
    /// their libraries; a dependency hint is a name with no known id, so a
    /// search that has one is not filtered.
    #[test]
    fn the_allowed_libraries_are_the_listed_frameworks_own() {
        let policy = crate::enrichment_policy::EnrichmentPolicy;
        let frameworks = ["home-assistant".to_string(), "esphome".to_string()];
        let plan = plan_search(&[], &frameworks, &BTreeMap::new(), &[], &policy);
        assert_eq!(
            plan.allowed.as_deref(),
            Some(
                &[
                    HOME_ASSISTANT_LIBRARY_ID,
                    "/websites/home-assistant_io",
                    "/esphome/esphome.io",
                    "/websites/esphome_io",
                ][..]
            )
        );

        let deps = [crate::dep_manifest::Dependency {
            name: "alpha".into(),
            language: "python".into(),
            version: None,
        }];
        let imports = ["a: from alpha import a".to_string()];
        let with_dep = plan_search(&deps, &frameworks, &BTreeMap::new(), &imports, &policy);
        assert_eq!(with_dep.hints.len(), 3, "{:?}", with_dep.hints);
        assert_eq!(with_dep.allowed, None);
        let express = plan_search(
            &[],
            &["express".to_string()],
            &BTreeMap::new(),
            &[],
            &policy,
        );
        assert_eq!(express.allowed, None, "a framework with no list");
    }

    #[test]
    fn a_manifest_value_that_is_not_a_version_is_not_sent() {
        let policy = crate::enrichment_policy::EnrichmentPolicy;
        let imports = [
            "a: from alpha import a".to_string(),
            "b: from alpha import b".to_string(),
        ];
        for (spec, sent) in [
            ("workspace:*", None),
            ("file:../lib", None),
            ("git+https://github.com/o/alpha.git#v1.2.0", None),
            ("link:../alpha", None),
            ("npm:alpha@1.2.3", None),
            ("^4.18.0", Some("^4.18.0")),
            (">=2.0", Some(">=2.0")),
            ("15.x", Some("15.x")),
        ] {
            let deps = [crate::dep_manifest::Dependency {
                name: "alpha".into(),
                language: "python".into(),
                version: Some(spec.into()),
            }];
            let plan = plan_search(&deps, &[], &BTreeMap::new(), &imports, &policy);
            assert_eq!(plan.version.as_deref(), sent, "manifest value {spec:?}");
        }
    }

    /// #981: the import of `pydantic-settings` is `pydantic_settings`. npm
    /// treats the two spellings as different packages.
    #[test]
    fn a_python_package_matches_its_import_despite_hyphens_and_case() {
        let policy = crate::enrichment_policy::EnrichmentPolicy;
        let imports = ["Limiter: from flask_limiter import Limiter".to_string()];
        for (manifest, text) in [
            (
                "pyproject.toml",
                "[project]\ndependencies = [\"Flask-Limiter>=3\"]\n",
            ),
            ("requirements.txt", "Flask-Limiter>=3\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(manifest), text).unwrap();
            let deps = crate::dep_manifest::parse_dependencies(dir.path());
            let p = plan_search(&deps, &[], &BTreeMap::new(), &imports, &policy);
            assert_eq!(p.hints, ["Flask-Limiter"], "{manifest}: its own spelling");
            assert_eq!(p.symbols, ["Limiter"], "{manifest}");
            assert!(p.budget > 0, "{manifest}");
        }
        let deps = [crate::dep_manifest::Dependency {
            name: "foo-bar".into(),
            language: "javascript".into(),
            version: None,
        }];
        let imports = ["x: import { x } from 'foo_bar'".to_string()];
        let p = plan_search(&deps, &[], &BTreeMap::new(), &imports, &policy);
        assert!(p.hints.is_empty(), "{:?}", p.hints);
        // In a repository with both, the exact name wins over an earlier one.
        let dep = |name: &str, language: &str| crate::dep_manifest::Dependency {
            name: name.into(),
            language: language.into(),
            version: None,
        };
        let deps = [dep("foo-bar", "python"), dep("foo_bar", "javascript")];
        let p = plan_search(&deps, &[], &BTreeMap::new(), &imports, &policy);
        assert_eq!(p.hints, ["foo_bar"]);
    }

    #[test]
    fn a_framework_hint_names_what_the_file_imports_from_it() {
        let dep = |name: &str| crate::dep_manifest::Dependency {
            name: name.into(),
            language: "javascript".into(),
            version: Some("^4.18.0".into()),
        };
        let policy = crate::enrichment_policy::EnrichmentPolicy;
        // express and next are on the mainstream skip-list: the dependency
        // gets no budget, and the framework hint carries the imports.
        for (deps, framework, import, symbol) in [
            (
                vec![dep("express")],
                "express",
                "Router: import { Router } from 'express'",
                "Router",
            ),
            (
                vec![dep("next")],
                "nextjs",
                "Link: import Link from 'next/link'",
                "Link",
            ),
        ] {
            let frameworks = [framework.to_string()];
            let imports = [import.to_string()];
            let plan = plan_search(&deps, &frameworks, &BTreeMap::new(), &imports, &policy);
            let q = render_question(
                quorum::skill_manifest::GENERAL_CONTEXT7_QUESTION,
                &plan.labels,
                &question_symbols(&plan.symbols, &frameworks, ""),
                "javascript",
            );
            assert!(q.contains(symbol), "{framework}: {symbol} not named: {q}");
        }
    }

    // --- #843 seam 2: the budget trim ---

    /// A `/v3/search` answer in the documented JSON shape: code and info
    /// snippets in two lists, one rank across both, listed out of order.
    fn search_answer(sections: &[(u32, &str)]) -> String {
        let mut code = Vec::new();
        let mut info = Vec::new();
        for (rank, marker) in sections {
            // ~400 characters (~100 tokens) per section.
            let body = format!(
                "{marker} begins. {} {marker} ends.",
                "lorem ipsum ".repeat(30)
            );
            if rank % 2 == 0 {
                code.push(serde_json::json!({
                    "codeTitle": format!("Title {marker}"),
                    "codeDescription": "what it does",
                    "codeLanguage": "rust",
                    "codeTokens": 1,
                    "codeId": "https://example.invalid/x",
                    "pageTitle": "Page",
                    "codeList": [{"language": "rust", "code": body}],
                    "libraryId": "/launchbadge/sqlx",
                    "rank": rank,
                }));
            } else {
                info.push(serde_json::json!({
                    "breadcrumb": format!("Guide > {marker}"),
                    "content": body,
                    "contentTokens": 1,
                    "libraryId": "/launchbadge/sqlx",
                    "rank": rank,
                }));
            }
        }
        serde_json::json!({"codeSnippets": code, "infoSnippets": info}).to_string()
    }

    #[test]
    fn an_oversized_top_section_is_skipped_and_later_ones_still_fill_the_budget() {
        let mut answer: serde_json::Value = serde_json::from_str(&search_answer(&[
            (1, "SECTION-HUGE"),
            (2, "SECTION-B"),
            (3, "SECTION-C"),
        ]))
        .unwrap();
        // Rank 1 is an info snippet (odd rank); make it ~2,500 tokens.
        answer["infoSnippets"][0]["content"] = "x ".repeat(5000).into();
        let docs = render_search_answer(&answer.to_string(), 250, None)
            .expect("the answer parses")
            .0
            .expect("later sections fit");
        assert!(
            !docs.contains("x x x"),
            "the oversized section is not cut mid-way:\n{docs}"
        );
        assert!(
            docs.contains("SECTION-B ends.") && docs.contains("SECTION-C ends."),
            "ranks 2 and 3 fill the budget:\n{docs}"
        );
        assert!(
            docs.trim_end()
                .ends_with("[Context7: 1 of 3 sections cut at the 250-token budget]"),
            "the cut is named:\n{docs}"
        );
    }

    #[test]
    fn an_oversized_answer_is_cut_to_budget_at_a_section_boundary_and_says_so() {
        let answer = search_answer(&[
            (4, "SECTION-D"),
            (1, "SECTION-A"),
            (5, "SECTION-E"),
            (3, "SECTION-C"),
            (2, "SECTION-B"),
        ]);
        // Room for two ~110-token sections, not three.
        let docs = render_search_answer(&answer, 250, None)
            .expect("the answer parses")
            .0
            .expect("two sections fit");

        let a = docs.find("SECTION-A begins").expect("rank 1 kept");
        let b = docs.find("SECTION-B begins").expect("rank 2 kept");
        assert!(a < b, "sections are in rank order:\n{docs}");
        assert!(
            docs.contains("SECTION-B ends."),
            "a kept section is whole:\n{docs}"
        );
        for cut in ["SECTION-C", "SECTION-D", "SECTION-E"] {
            assert!(!docs.contains(cut), "{cut} is over the budget:\n{docs}");
        }
        assert!(
            docs.trim_end()
                .ends_with("[Context7: 3 of 5 sections cut at the 250-token budget]"),
            "the cut is named:\n{docs}"
        );
        assert!(
            docs.len() <= 250 * 4 + 100,
            "kept text stays within the budget: {} chars",
            docs.len()
        );
    }

    #[test]
    fn format_context_section_with_docs() {
        let docs = vec![ContextDoc {
            library: "react".into(),
            content: "useEffect requires deps array".into(),
        }];
        let section = format_context_section(&docs);
        assert!(section.contains("react"));
        assert!(section.contains("useEffect"));
        assert!(section.contains("Framework Documentation"));
    }

    #[test]
    fn format_context_section_empty() {
        assert!(format_context_section(&[]).is_empty());
    }

    #[test]
    fn format_context_section_uses_text_fence_language() {
        // N2: a bare ``` opening fence has no language tag, which causes
        // some Markdown renderers to highlight as Bash by default. The
        // fetched content is heterogeneous (HCL, YAML, prose, Rust); pick
        // `text` as a safe non-highlighting default that keeps the fence
        // syntactically explicit.
        let docs = vec![ContextDoc {
            library: "lib".into(),
            content: "body".into(),
        }];
        let section = format_context_section(&docs);
        assert!(
            section.contains("```text\n"),
            "expected ```text fence, got: {section}"
        );
    }
}
