//! PROTOTYPE (branch `proto/context-deps`): cross-file code context for the
//! review prompt, behind three experiment toggles, all off by default.
//!
//! Hydration (`crate::hydration`) is strictly within one file: callees get
//! their first line, callers get names. eval/real's misses mostly need code
//! from other files (23 of 39 defects). This module reads the repository on
//! disk, bounded, and returns excerpts for the prompt:
//!
//! - `QUORUM_EXP_DEPS=1`: definitions the focused code uses. Local imports
//!   (TS/JS relative specifiers, `index` files, simple tsconfig `paths`,
//!   workspace packages; Rust `crate::`/`self::`/`super::`/workspace crates
//!   and `mod x;`; Python relative and repository-absolute imports) are
//!   resolved to files and the used definitions excerpted (bodies capped at
//!   [`MAX_DEF_LINES`]), with one hop of re-export following and the small
//!   constants a pulled function reads. Same-file definitions the view does
//!   not already show get their full body too.
//! - `QUORUM_EXP_CALLERS=1`: up to [`MAX_CALL_SITES_PER_SYMBOL`] call sites
//!   in other files for each changed definition (literal word search over
//!   the repository's source files, nearest directories first).
//! - `QUORUM_EXP_TS_ARROWS=1`: TS/JS arrow functions and function
//!   expressions assigned to a name count as enclosing functions for the
//!   focused view (`hydration::function_spans_with`).
//!
//! `QUORUM_EXP_DUMP_CONTEXT=<dir>` writes each file's rendered section to
//! `<dir>` (debug; works on an AST-only run).
//!
//! The excerpts reach the model only through the review request, and so
//! through `OpenAiClient::post_json`, which redacts every string.
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::parser::{Language, preorder};

/// Byte budget for the definitions part of one file's section (~3,000 tokens).
pub const DEPS_BUDGET_BYTES: usize = 12_000;
/// Byte budget for the call-site part (~2,000 tokens).
pub const CALLERS_BUDGET_BYTES: usize = 8_000;
/// Lines of one definition body before it is cut.
pub const MAX_DEF_LINES: usize = 60;
/// Lines of context around one call site.
pub const CALL_SITE_LINES: u32 = 15;
pub const MAX_CALL_SITES_PER_SYMBOL: usize = 2;
const MAX_CALLER_SYMBOLS: usize = 6;
const MAX_FILE_BYTES: u64 = 1 << 20;
const MAX_SCAN_FILES: usize = 40_000;
const MAX_SCAN_BYTES: u64 = 48 << 20;
const MAX_SCAN_FILE_BYTES: u64 = 256 << 10;
const MAX_CACHED_BYTES: u64 = 160 << 20;
const MAX_REEXPORT_HOPS: usize = 3;
const MAX_DOC_LINES: u32 = 12;

/// The three toggles, read once where the CLI builds its `PipelineConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextExperiments {
    pub deps: bool,
    pub callers: bool,
    pub ts_arrows: bool,
    pub dump_dir: Option<PathBuf>,
}

impl ContextExperiments {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let on = |k: &str| get(k).is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"));
        Self {
            deps: on("QUORUM_EXP_DEPS"),
            callers: on("QUORUM_EXP_CALLERS"),
            ts_arrows: on("QUORUM_EXP_TS_ARROWS"),
            dump_dir: get("QUORUM_EXP_DUMP_CONTEXT")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
        }
    }

    pub fn builds_context(&self) -> bool {
        self.deps || self.callers
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcerptKind {
    Definition,
    CallSite,
}

/// One piece of repository code for the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub kind: ExcerptKind,
    pub symbol: String,
    /// Repository-relative path.
    pub path: String,
    /// 1-based inclusive lines shown.
    pub start: u32,
    pub end: u32,
    pub text: String,
    /// Lines of the definition cut by [`MAX_DEF_LINES`].
    pub cut_lines: usize,
}

impl Excerpt {
    fn cost(&self) -> usize {
        self.text.len() + self.path.len() + self.symbol.len() + 64
    }
}

/// What the caller knows about the file under review.
pub struct Request<'a> {
    pub file_path: &'a Path,
    pub source: &'a str,
    pub tree: &'a tree_sitter::Tree,
    pub lang: Language,
    /// Changed lines from the diff; empty without one.
    pub changed: &'a [(u32, u32)],
}

/// Build the excerpts for one file. Never fails: anything unreadable is
/// skipped.
pub fn gather(req: &Request<'_>, exp: &ContextExperiments) -> Vec<Excerpt> {
    if !exp.builds_context() || !supported(req.lang) {
        return Vec::new();
    }
    let file_path = absolute(req.file_path);
    let Some(root) = repo_root(&file_path) else {
        return Vec::new();
    };
    let total = req.source.lines().count() as u32;
    if total == 0 {
        return Vec::new();
    }
    let spans = crate::hydration::function_spans_with(req.tree, req.lang, exp.ts_arrows);
    // What the model already sees of this file: the focused view keeps the
    // enclosing functions plus padding, unless that is most of the file.
    let shown: Vec<(u32, u32)> = if req.changed.is_empty() {
        vec![(1, total)]
    } else {
        let kept = crate::focus::kept_ranges(
            req.changed,
            &spans,
            crate::focus::DEFAULT_CONTEXT_LINES,
            total,
        );
        let n: u32 = kept.iter().map(|(s, e)| e - s + 1).sum();
        if f64::from(n) > crate::focus::MAX_KEPT_FRACTION * f64::from(total) {
            vec![(1, total)]
        } else {
            kept
        }
    };
    // Where symbols are taken from: the enclosing functions of the change.
    let focus: Vec<(u32, u32)> = if req.changed.is_empty() {
        vec![(1, total)]
    } else {
        crate::focus::kept_ranges(req.changed, &spans, 0, total)
    };

    let mut out = Vec::new();
    let mut emitted: Vec<(PathBuf, u32, u32)> = vec![];
    for &(s, e) in &shown {
        emitted.push((file_path.clone(), s, e));
    }
    if exp.deps {
        let mut files = FileCache::default();
        let mut deps = gather_deps(req, &file_path, &root, &focus, &mut files, &mut emitted);
        out.append(&mut deps);
    }
    if exp.callers && !req.changed.is_empty() {
        let mut callers = gather_callers(req, &file_path, &root, &mut emitted);
        out.append(&mut callers);
    }
    out
}

fn supported(lang: Language) -> bool {
    matches!(
        lang,
        Language::Rust | Language::Python | Language::TypeScript | Language::Tsx
    )
}

fn absolute(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| p.to_path_buf(), |d| d.join(p))
    };
    normalize(&abs)
}

/// Lexical `..`/`.` removal (no symlink resolution: the paths only need to
/// be compared and shown).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The nearest ancestor with a `.git` (directory or worktree file).
pub fn repo_root(file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

// ── definitions ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefKind {
    Func,
    Type,
    Const,
}

#[derive(Debug, Clone)]
struct Def {
    name: String,
    kind: DefKind,
    /// 1-based inclusive, including leading doc comments/attributes.
    start: u32,
    end: u32,
    /// The impl/class the definition sits in, if any.
    container: Option<String>,
}

/// Names too generic to match a definition by name alone.
const GENERIC: &[&str] = &[
    "new",
    "default",
    "from",
    "into",
    "fmt",
    "clone",
    "drop",
    "get",
    "set",
    "run",
    "main",
    "init",
    "len",
    "is_empty",
    "iter",
    "next",
    "map",
    "build",
    "render",
    "handle",
    "call",
    "apply",
    "constructor",
    "__init__",
    "toString",
    "valueOf",
    "then",
    "catch",
    "push",
    "test",
    "it",
    "describe",
    "expect",
    "self",
    "Self",
    "super",
    "this",
    "value",
    "key",
    "type",
    "id",
    "name",
    "data",
    "error",
    "result",
    "options",
    "config",
    "props",
    "state",
];

fn is_generic(name: &str) -> bool {
    GENERIC.contains(&name)
}

fn line1(n: tree_sitter::Node<'_>) -> u32 {
    n.start_position().row as u32 + 1
}

fn line2(n: tree_sitter::Node<'_>) -> u32 {
    n.end_position().row as u32 + 1
}

fn text_of<'s>(source: &'s str, n: tree_sitter::Node<'_>) -> &'s str {
    &source[n.byte_range()]
}

/// Start line including contiguous doc comments, attributes and decorators.
fn doc_start(n: tree_sitter::Node<'_>) -> u32 {
    let mut start = line1(n);
    let floor = start.saturating_sub(MAX_DOC_LINES).max(1);
    let mut prev = n.prev_sibling();
    while let Some(p) = prev {
        let k = p.kind();
        let leading = k.contains("comment") || k == "attribute_item" || k == "decorator";
        if !leading || line2(p) + 1 < start || line1(p) < floor {
            break;
        }
        start = line1(p);
        prev = p.prev_sibling();
    }
    start
}

fn enclosing_container(n: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    let mut cur = n.parent();
    while let Some(p) = cur {
        match p.kind() {
            "impl_item" => {
                let t = p.child_by_field_name("type")?;
                let s = text_of(source, t);
                return Some(s.split('<').next().unwrap_or(s).trim().to_owned());
            }
            "trait_item"
            | "class_declaration"
            | "abstract_class_declaration"
            | "class_definition"
            | "class" => {
                return p
                    .child_by_field_name("name")
                    .map(|nn| text_of(source, nn).to_owned());
            }
            _ => {}
        }
        cur = p.parent();
    }
    None
}

/// The `export` statement around a TS declaration, or the declaration.
fn ts_outer(n: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
    match n.parent() {
        Some(p) if p.kind() == "export_statement" => p,
        _ => n,
    }
}

fn definitions(tree: &tree_sitter::Tree, source: &str, lang: Language) -> Vec<Def> {
    let mut defs = Vec::new();
    let name_of = |n: tree_sitter::Node<'_>| {
        n.child_by_field_name("name")
            .map(|nn| text_of(source, nn).to_owned())
    };
    for node in preorder(tree.root_node()) {
        let kind = node.kind();
        let push = |defs: &mut Vec<Def>, name: String, k: DefKind, outer: tree_sitter::Node<'_>| {
            defs.push(Def {
                name,
                kind: k,
                start: doc_start(outer),
                end: line2(outer),
                container: enclosing_container(node, source),
            });
        };
        match lang {
            Language::Rust => {
                let k = match kind {
                    "function_item" => Some(DefKind::Func),
                    "struct_item" | "enum_item" | "type_item" | "trait_item" | "union_item" => {
                        Some(DefKind::Type)
                    }
                    "const_item" | "static_item" => Some(DefKind::Const),
                    _ => None,
                };
                if let (Some(k), Some(name)) = (k, name_of(node)) {
                    push(&mut defs, name, k, node);
                }
            }
            Language::TypeScript | Language::Tsx => match kind {
                "function_declaration" | "generator_function_declaration" => {
                    if let Some(name) = name_of(node) {
                        push(&mut defs, name, DefKind::Func, ts_outer(node));
                    }
                }
                "method_definition" => {
                    if let Some(name) = name_of(node) {
                        push(&mut defs, name, DefKind::Func, node);
                    }
                }
                "class_declaration"
                | "abstract_class_declaration"
                | "interface_declaration"
                | "type_alias_declaration"
                | "enum_declaration" => {
                    if let Some(name) = name_of(node) {
                        push(&mut defs, name, DefKind::Type, ts_outer(node));
                    }
                }
                "lexical_declaration" | "variable_declaration" => {
                    let top = node
                        .parent()
                        .is_some_and(|p| p.kind() == "program" || p.kind() == "export_statement");
                    if !top {
                        continue;
                    }
                    let mut c = node.walk();
                    for d in node.named_children(&mut c) {
                        if d.kind() != "variable_declarator" {
                            continue;
                        }
                        let Some(nn) = d.child_by_field_name("name") else {
                            continue;
                        };
                        if nn.kind() != "identifier" {
                            continue;
                        }
                        let is_fn = d.child_by_field_name("value").is_some_and(|v| {
                            matches!(v.kind(), "arrow_function" | "function_expression")
                        });
                        let k = if is_fn { DefKind::Func } else { DefKind::Const };
                        push(&mut defs, text_of(source, nn).to_owned(), k, ts_outer(node));
                    }
                }
                _ => {}
            },
            Language::Python => match kind {
                "function_definition" | "class_definition" => {
                    let o = match node.parent() {
                        Some(p) if p.kind() == "decorated_definition" => p,
                        _ => node,
                    };
                    let k = if kind == "class_definition" {
                        DefKind::Type
                    } else {
                        DefKind::Func
                    };
                    if let Some(name) = name_of(node) {
                        push(&mut defs, name, k, o);
                    }
                }
                "expression_statement" if node.parent().is_some_and(|p| p.kind() == "module") => {
                    if let Some(a) = node.named_child(0)
                        && a.kind() == "assignment"
                        && let Some(l) = a.child_by_field_name("left")
                        && l.kind() == "identifier"
                    {
                        push(
                            &mut defs,
                            text_of(source, l).to_owned(),
                            DefKind::Const,
                            node,
                        );
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    defs
}

/// Identifier-like leaves inside `ranges` (not comments or strings), with
/// the first line each is used on.
fn idents_in(
    tree: &tree_sitter::Tree,
    source: &str,
    ranges: &[(u32, u32)],
) -> HashMap<String, u32> {
    let mut out: HashMap<String, u32> = HashMap::new();
    let lo = ranges.iter().map(|r| r.0).min().unwrap_or(1);
    let hi = ranges.iter().map(|r| r.1).max().unwrap_or(0);
    let mut walk = preorder(tree.root_node());
    while let Some(node) = walk.next() {
        let kind = node.kind();
        if kind.contains("comment")
            || matches!(
                kind,
                "string" | "string_literal" | "raw_string_literal" | "string_fragment"
            )
        {
            walk.skip_children();
            continue;
        }
        let (s, e) = (line1(node), line2(node));
        if e < lo || s > hi {
            walk.skip_children();
            continue;
        }
        // `: boolean` is a type keyword, not a use of a helper named
        // `boolean` (seen on eval/real).
        if node.child_count() == 0
            && node.parent().is_none_or(|p| p.kind() != "predefined_type")
            && ranges.iter().any(|&(a, b)| s <= b && e >= a)
        {
            let t = text_of(source, node);
            let ident = t
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
            if ident {
                out.entry(t.to_owned())
                    .and_modify(|l| *l = (*l).min(s))
                    .or_insert(s);
            }
        }
    }
    out
}

// ── parsed file cache ───────────────────────────────────────────────────

struct Parsed {
    source: String,
    lang: Language,
    tree: tree_sitter::Tree,
    defs: Vec<Def>,
}

#[derive(Default)]
struct FileCache {
    files: HashMap<PathBuf, Option<Arc<Parsed>>>,
}

impl FileCache {
    fn get(&mut self, path: &Path) -> Option<Arc<Parsed>> {
        if let Some(p) = self.files.get(path) {
            return p.clone();
        }
        let parsed = (|| {
            let lang = Language::from_path(path).filter(|l| supported(*l))?;
            let meta = std::fs::metadata(path).ok()?;
            if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
                return None;
            }
            let source = std::fs::read_to_string(path).ok()?;
            let tree = crate::parser::parse(&source, lang).ok()?;
            let defs = definitions(&tree, &source, lang);
            Some(Arc::new(Parsed {
                source,
                lang,
                tree,
                defs,
            }))
        })();
        self.files.insert(path.to_path_buf(), parsed.clone());
        parsed
    }
}

// ── imports ─────────────────────────────────────────────────────────────

/// What an import wants from the file it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    /// Named items: `(local binding, name in the target)`.
    Names(Vec<(String, String)>),
    /// A namespace or module: any top-level definition the focus uses.
    /// The local binding, when the import has one.
    Any(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Spec {
    Ts(String),
    /// Path segments, e.g. `["crate", "a", "B"]`.
    Rust(Vec<String>),
    Python {
        level: usize,
        module: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct Import {
    spec: Spec,
    wanted: Wanted,
}

fn unquote(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .to_owned()
}

fn imports_of(tree: &tree_sitter::Tree, source: &str, lang: Language) -> Vec<Import> {
    let mut out = Vec::new();
    for node in preorder(tree.root_node()) {
        match (lang, node.kind()) {
            (Language::TypeScript | Language::Tsx, "import_statement") => {
                let Some(src) = node.child_by_field_name("source") else {
                    continue;
                };
                let spec = unquote(text_of(source, src));
                let mut names = Vec::new();
                let mut ns = None;
                for c in preorder(node) {
                    match c.kind() {
                        "import_specifier" => {
                            let Some(n) = c.child_by_field_name("name") else {
                                continue;
                            };
                            let remote = text_of(source, n).to_owned();
                            let local = c
                                .child_by_field_name("alias")
                                .map_or_else(|| remote.clone(), |a| text_of(source, a).to_owned());
                            names.push((local, remote));
                        }
                        "namespace_import" => {
                            let mut cc = c.walk();
                            ns = c
                                .named_children(&mut cc)
                                .find(|x| x.kind() == "identifier")
                                .map(|x| text_of(source, x).to_owned());
                        }
                        "identifier" if c.parent().is_some_and(|p| p.kind() == "import_clause") => {
                            // Default import: look the local name up.
                            let l = text_of(source, c).to_owned();
                            names.push((l.clone(), l));
                        }
                        _ => {}
                    }
                }
                if let Some(ns) = ns {
                    out.push(Import {
                        spec: Spec::Ts(spec.clone()),
                        wanted: Wanted::Any(Some(ns)),
                    });
                }
                if !names.is_empty() {
                    out.push(Import {
                        spec: Spec::Ts(spec),
                        wanted: Wanted::Names(names),
                    });
                }
            }
            (Language::TypeScript | Language::Tsx, "export_statement") => {
                // Re-exports: `export { a as b } from './x'`, `export * from './x'`.
                let Some(src) = node.child_by_field_name("source") else {
                    continue;
                };
                let spec = unquote(text_of(source, src));
                let mut names = Vec::new();
                for c in preorder(node) {
                    if c.kind() == "export_specifier"
                        && let Some(n) = c.child_by_field_name("name")
                    {
                        let remote = text_of(source, n).to_owned();
                        let local = c
                            .child_by_field_name("alias")
                            .map_or_else(|| remote.clone(), |a| text_of(source, a).to_owned());
                        names.push((local, remote));
                    }
                }
                let wanted = if names.is_empty() {
                    Wanted::Any(None)
                } else {
                    Wanted::Names(names)
                };
                out.push(Import {
                    spec: Spec::Ts(spec),
                    wanted,
                });
            }
            (Language::Rust, "use_declaration") => {
                let Some(arg) = node.child_by_field_name("argument") else {
                    continue;
                };
                for (segs, local) in expand_use_tree(text_of(source, arg)) {
                    if local == "*" {
                        out.push(Import {
                            spec: Spec::Rust(segs),
                            wanted: Wanted::Any(None),
                        });
                    } else {
                        // Resolution decides whether the last segment is a
                        // module (Any) or an item.
                        let remote = segs.last().cloned().unwrap_or_default();
                        out.push(Import {
                            spec: Spec::Rust(segs),
                            wanted: Wanted::Names(vec![(local, remote)]),
                        });
                    }
                }
            }
            (Language::Rust, "mod_item") if node.child_by_field_name("body").is_none() => {
                if let Some(n) = node.child_by_field_name("name") {
                    let name = text_of(source, n).to_owned();
                    out.push(Import {
                        spec: Spec::Rust(vec!["self".into(), name.clone()]),
                        wanted: Wanted::Names(vec![(name.clone(), name)]),
                    });
                }
            }
            (Language::Python, "import_from_statement") => {
                let Some(m) = node.child_by_field_name("module_name") else {
                    continue;
                };
                let mtext = text_of(source, m);
                let level = mtext.chars().take_while(|c| *c == '.').count();
                let module: Vec<String> = mtext[level..]
                    .split('.')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                let mut names = Vec::new();
                let mut wildcard = false;
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    if ch.id() == m.id() {
                        continue;
                    }
                    match ch.kind() {
                        "dotted_name" => {
                            let t = text_of(source, ch).to_owned();
                            names.push((t.clone(), t));
                        }
                        "aliased_import" => {
                            if let (Some(n), Some(a)) = (
                                ch.child_by_field_name("name"),
                                ch.child_by_field_name("alias"),
                            ) {
                                names.push((
                                    text_of(source, a).to_owned(),
                                    text_of(source, n).to_owned(),
                                ));
                            }
                        }
                        "wildcard_import" => wildcard = true,
                        _ => {}
                    }
                }
                let spec = Spec::Python { level, module };
                if wildcard {
                    out.push(Import {
                        spec,
                        wanted: Wanted::Any(None),
                    });
                } else if !names.is_empty() {
                    out.push(Import {
                        spec,
                        wanted: Wanted::Names(names),
                    });
                }
            }
            (Language::Python, "import_statement") => {
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    let (path, local) = match ch.kind() {
                        // `import a.b.c` binds `a`, used as `a.b.c.x`.
                        "dotted_name" => {
                            let t = text_of(source, ch);
                            (t.to_owned(), t.to_owned())
                        }
                        "aliased_import" => match (
                            ch.child_by_field_name("name"),
                            ch.child_by_field_name("alias"),
                        ) {
                            (Some(n), Some(a)) => {
                                (text_of(source, n).to_owned(), text_of(source, a).to_owned())
                            }
                            _ => continue,
                        },
                        _ => continue,
                    };
                    out.push(Import {
                        spec: Spec::Python {
                            level: 0,
                            module: path.split('.').map(str::to_owned).collect(),
                        },
                        wanted: Wanted::Any(Some(local)),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// `a::b::{c, d::{e as f, self}, *}` to flat `(segments, local name)`.
/// Local name `*` for a glob.
fn expand_use_tree(text: &str) -> Vec<(Vec<String>, String)> {
    let mut out = Vec::new();
    let mut work: Vec<(Vec<String>, String)> = vec![(Vec::new(), text.to_owned())];
    while let Some((prefix, t)) = work.pop() {
        let t: String = t
            .chars()
            .filter(|c| !c.is_whitespace() || *c == ' ')
            .collect();
        let t = t.trim().trim_start_matches("::");
        if t.is_empty() {
            continue;
        }
        if let Some(open) = t.find('{') {
            let head = t[..open].trim_end_matches("::");
            let close = t.rfind('}').unwrap_or(t.len());
            let inner = &t[open + 1..close.max(open + 1)];
            let mut p = prefix.clone();
            p.extend(
                head.split("::")
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
            // Split on top-level commas.
            let mut depth = 0usize;
            let mut part = String::new();
            for ch in inner.chars() {
                match ch {
                    '{' => {
                        depth += 1;
                        part.push(ch);
                    }
                    '}' => {
                        depth = depth.saturating_sub(1);
                        part.push(ch);
                    }
                    ',' if depth == 0 => {
                        work.push((p.clone(), std::mem::take(&mut part)));
                    }
                    _ => part.push(ch),
                }
            }
            work.push((p, part));
            continue;
        }
        let (path, alias) = match t.split_once(" as ") {
            Some((a, b)) => (a.trim(), Some(b.trim().to_owned())),
            None => (t, None),
        };
        let mut segs = prefix.clone();
        segs.extend(
            path.split("::")
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
        let Some(last) = segs.last().cloned() else {
            continue;
        };
        if last == "*" {
            segs.pop();
            out.push((segs, "*".to_owned()));
        } else if last == "self" {
            segs.pop();
            if let Some(m) = segs.last().cloned() {
                out.push((segs, alias.unwrap_or(m)));
            }
        } else {
            out.push((segs, alias.unwrap_or(last)));
        }
    }
    out
}

/// Per repository root, a name-to-directory map (packages, crates).
type NameDirCache = Mutex<HashMap<PathBuf, Arc<HashMap<String, PathBuf>>>>;

// ── resolution ──────────────────────────────────────────────────────────

const TS_EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

fn first_file(cands: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    cands
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| normalize(&p))
}

fn ts_candidates(base: &Path) -> Vec<PathBuf> {
    let mut c = Vec::new();
    let s = base.to_string_lossy().into_owned();
    // ESM TypeScript imports `./x.js` for `./x.ts`.
    for (js, tss) in [
        (".js", &[".ts", ".tsx"][..]),
        (".jsx", &[".tsx"][..]),
        (".mjs", &[".mts"][..]),
        (".cjs", &[".cts"][..]),
    ] {
        if let Some(stem) = s.strip_suffix(js) {
            for t in tss {
                c.push(PathBuf::from(format!("{stem}{t}")));
            }
        }
    }
    c.push(base.to_path_buf());
    for e in TS_EXTS {
        c.push(PathBuf::from(format!("{s}.{e}")));
    }
    for e in ["ts", "tsx", "js", "jsx"] {
        c.push(base.join(format!("index.{e}")));
    }
    c
}

#[derive(Debug, Default)]
struct TsPaths {
    /// (pattern, targets) with targets already joined to their base dir.
    paths: Vec<(String, Vec<PathBuf>)>,
}

/// JSON with comments and trailing commas, as tsconfig allows.
fn parse_jsonc(text: &str) -> Option<serde_json::Value> {
    let mut out = String::with_capacity(text.len());
    let b: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            i += 1;
        } else if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
        } else if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && b.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == '*' && b[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else {
            out.push(c);
            i += 1;
        }
    }
    // Trailing commas.
    let re = regex::Regex::new(r",(\s*[}\]])").ok()?;
    let cleaned = re.replace_all(&out, "$1");
    serde_json::from_str(&cleaned).ok()
}

/// tsconfig `compilerOptions.paths` from the nearest tsconfig.json at or
/// above `dir` (inside `root`), following relative `extends` a few hops.
fn ts_paths(dir: &Path, root: &Path) -> TsPaths {
    let mut d = Some(dir);
    let mut cfg = None;
    while let Some(x) = d {
        if !x.starts_with(root) {
            break;
        }
        let c = x.join("tsconfig.json");
        if c.is_file() {
            cfg = Some(c);
            break;
        }
        d = x.parent();
    }
    let mut out = TsPaths::default();
    let mut next = cfg;
    for _ in 0..4 {
        let Some(path) = next.take() else { break };
        let Some(v) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| parse_jsonc(&t))
        else {
            break;
        };
        let cdir = path.parent().unwrap_or(root).to_path_buf();
        let co = v.get("compilerOptions");
        let base = co
            .and_then(|c| c.get("baseUrl"))
            .and_then(|b| b.as_str())
            .map_or_else(|| cdir.clone(), |b| cdir.join(b));
        if out.paths.is_empty()
            && let Some(p) = co.and_then(|c| c.get("paths")).and_then(|p| p.as_object())
        {
            for (k, targets) in p {
                let ts: Vec<PathBuf> = targets
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.as_str())
                    .map(|t| base.join(t))
                    .collect();
                out.paths.push((k.clone(), ts));
            }
        }
        next = v
            .get("extends")
            .and_then(|e| e.as_str())
            .filter(|e| e.starts_with('.'))
            .map(|e| {
                let p = cdir.join(e);
                if p.extension().is_some() {
                    p
                } else {
                    p.with_extension("json")
                }
            });
    }
    out
}

/// package.json `name` to package directory, for the repository (cached).
fn ts_packages(root: &Path) -> Arc<HashMap<String, PathBuf>> {
    static CACHE: OnceLock<NameDirCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(m) = cache.lock().ok().and_then(|c| c.get(root).cloned()) {
        return m;
    }
    let mut m = HashMap::new();
    let walker = walkdir::WalkDir::new(root)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| !skip_dir(e));
    for e in walker.flatten().take(MAX_SCAN_FILES) {
        if e.file_name() == "package.json"
            && let Some(v) = std::fs::read_to_string(e.path())
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            && let Some(n) = v.get("name").and_then(|n| n.as_str())
            && let Some(d) = e.path().parent()
        {
            m.entry(n.to_owned()).or_insert_with(|| d.to_path_buf());
        }
    }
    let m = Arc::new(m);
    if let Ok(mut c) = cache.lock() {
        c.insert(root.to_path_buf(), m.clone());
    }
    m
}

fn resolve_ts(file: &Path, root: &Path, spec: &str) -> Option<PathBuf> {
    let dir = file.parent()?;
    if spec.starts_with('.') {
        return first_file(ts_candidates(&dir.join(spec)));
    }
    let tp = ts_paths(dir, root);
    for (pat, targets) in &tp.paths {
        let matched = match pat.split_once('*') {
            Some((pre, suf)) => spec
                .strip_prefix(pre)
                .and_then(|r| r.strip_suffix(suf))
                .map(str::to_owned),
            None => (spec == pat).then(String::new),
        };
        let Some(star) = matched else { continue };
        for t in targets {
            let t = PathBuf::from(t.to_string_lossy().replace('*', &star));
            if let Some(f) = first_file(ts_candidates(&t)) {
                return Some(f);
            }
        }
    }
    // Workspace package: `@scope/pkg` or `@scope/pkg/sub`.
    let pkgs = ts_packages(root);
    let parts: Vec<&str> = spec.split('/').collect();
    let n = if spec.starts_with('@') { 2 } else { 1 };
    if parts.len() < n {
        return None;
    }
    let name = parts[..n].join("/");
    let sub = parts[n..].join("/");
    let pdir = pkgs.get(&name)?;
    let cands = if sub.is_empty() {
        ts_candidates(&pdir.join("src").join("index"))
    } else {
        let mut c = ts_candidates(&pdir.join("src").join(&sub));
        c.extend(ts_candidates(&pdir.join(&sub)));
        c
    };
    first_file(cands)
}

/// Crate name (underscored) to crate directory for a Cargo workspace
/// rooted at the repository root (cached).
fn rust_crates(root: &Path) -> Arc<HashMap<String, PathBuf>> {
    static CACHE: OnceLock<NameDirCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(m) = cache.lock().ok().and_then(|c| c.get(root).cloned()) {
        return m;
    }
    let mut m = HashMap::new();
    let read = |p: &Path| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|t| t.parse::<toml::Table>().ok())
    };
    if let Some(t) = read(&root.join("Cargo.toml")) {
        let ws = t.get("workspace");
        let mut dirs: Vec<PathBuf> = Vec::new();
        for member in ws
            .and_then(|w| w.get("members"))
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            if let Some(prefix) = member.strip_suffix("/*") {
                if let Ok(rd) = std::fs::read_dir(root.join(prefix)) {
                    dirs.extend(rd.flatten().map(|e| e.path()));
                }
            } else {
                dirs.push(root.join(member));
            }
        }
        if let Some(deps) = ws
            .and_then(|w| w.get("dependencies"))
            .and_then(|d| d.as_table())
        {
            for v in deps.values() {
                if let Some(p) = v.get("path").and_then(|p| p.as_str()) {
                    dirs.push(root.join(p));
                }
            }
        }
        dirs.push(root.to_path_buf());
        for d in dirs {
            if let Some(name) = read(&d.join("Cargo.toml"))
                .and_then(|t| t.get("package")?.get("name")?.as_str().map(str::to_owned))
            {
                m.entry(name.replace('-', "_")).or_insert(d);
            }
        }
    }
    let m = Arc::new(m);
    if let Ok(mut c) = cache.lock() {
        c.insert(root.to_path_buf(), m.clone());
    }
    m
}

/// `(src dir, module path)` of a Rust file.
fn rust_module_of(file: &Path) -> Option<(PathBuf, Vec<String>)> {
    let mut d = file.parent();
    while let Some(x) = d {
        if x.join("Cargo.toml").is_file() {
            let src = x.join("src");
            let relp = file.strip_prefix(&src).ok()?;
            let mut segs: Vec<String> = relp
                .parent()
                .map(|p| {
                    p.components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let stem = file.file_stem()?.to_string_lossy().into_owned();
            if !matches!(stem.as_str(), "mod" | "lib" | "main") {
                segs.push(stem);
            }
            return Some((src, segs));
        }
        d = x.parent();
    }
    None
}

fn rust_module_file(src: &Path, segs: &[String]) -> Option<PathBuf> {
    if segs.is_empty() {
        return first_file([src.join("lib.rs"), src.join("main.rs")]);
    }
    let joined: PathBuf = segs.iter().collect();
    first_file([
        src.join(&joined).with_extension("rs"),
        src.join(&joined).join("mod.rs"),
    ])
}

/// The file a Rust path resolves into, and the item segments after the
/// module part.
fn resolve_rust(file: &Path, root: &Path, segs: &[String]) -> Option<(PathBuf, Vec<String>)> {
    let (src, modpath) = rust_module_of(file)?;
    let first = segs.first()?.as_str();
    let (base_src, base, rest) = match first {
        "crate" => (src, Vec::new(), &segs[1..]),
        "self" => (src, modpath, &segs[1..]),
        "super" => {
            let mut m = modpath;
            let mut i = 0;
            while segs.get(i).is_some_and(|s| s == "super") {
                m.pop();
                i += 1;
            }
            (src, m, &segs[i..])
        }
        other => {
            let crates = rust_crates(root);
            let dir = crates.get(other)?;
            (dir.join("src"), Vec::new(), &segs[1..])
        }
    };
    for k in (0..=rest.len()).rev() {
        let mut m = base.clone();
        m.extend(rest[..k].iter().cloned());
        if let Some(f) = rust_module_file(&base_src, &m) {
            return Some((f, rest[k..].to_vec()));
        }
    }
    None
}

fn python_roots(file: &Path, root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf(), root.join("src")];
    // The parent of the file's top-level package.
    let mut d = file.parent();
    while let Some(x) = d {
        if !x.join("__init__.py").is_file() {
            roots.push(x.to_path_buf());
            break;
        }
        d = x.parent();
    }
    roots
}

fn python_module_file(base: &Path, module: &[String]) -> Option<PathBuf> {
    let joined: PathBuf = module.iter().collect();
    if module.is_empty() {
        return first_file([base.join("__init__.py")]);
    }
    first_file([
        base.join(&joined).with_extension("py"),
        base.join(&joined).join("__init__.py"),
    ])
}

/// One resolved import: the file and what is wanted from it.
fn resolve(file: &Path, root: &Path, imp: &Import) -> Vec<(PathBuf, Wanted)> {
    let inside = |p: &PathBuf| p.starts_with(root);
    match &imp.spec {
        Spec::Ts(spec) => resolve_ts(file, root, spec)
            .filter(inside)
            .map(|f| vec![(f, imp.wanted.clone())])
            .unwrap_or_default(),
        Spec::Rust(segs) => {
            let Some((f, items)) = resolve_rust(file, root, segs).filter(|(f, _)| inside(f)) else {
                return Vec::new();
            };
            let wanted = match (&imp.wanted, items.first()) {
                // The path named a module: anything used from it.
                (Wanted::Names(n), None) => Wanted::Any(n.first().map(|(l, _)| l.clone())),
                (Wanted::Names(n), Some(item)) => {
                    Wanted::Names(n.iter().map(|(l, _)| (l.clone(), item.clone())).collect())
                }
                (w, _) => w.clone(),
            };
            vec![(f, wanted)]
        }
        Spec::Python { level, module } => {
            let bases: Vec<PathBuf> = if *level > 0 {
                let mut d = file.parent().map(Path::to_path_buf);
                for _ in 1..*level {
                    d = d.and_then(|x| x.parent().map(Path::to_path_buf));
                }
                d.into_iter().collect()
            } else {
                python_roots(file, root)
            };
            for b in bases {
                // `from pkg import submodule`: each name may be a module.
                if let Wanted::Names(names) = &imp.wanted {
                    let mut subs = Vec::new();
                    for (l, r) in names {
                        let mut m = module.clone();
                        m.push(r.clone());
                        if let Some(f) = python_module_file(&b, &m).filter(inside)
                            && f != file
                        {
                            subs.push((f, Wanted::Any(Some(l.clone()))));
                        }
                    }
                    if !subs.is_empty() {
                        return subs;
                    }
                }
                if let Some(f) = python_module_file(&b, module).filter(inside) {
                    if f == file {
                        continue;
                    }
                    return vec![(f, imp.wanted.clone())];
                }
            }
            Vec::new()
        }
    }
}

// ── dependency excerpts ─────────────────────────────────────────────────

fn excerpt_for(
    root: &Path,
    path: &Path,
    source: &str,
    def: &Def,
    symbol: String,
) -> Option<Excerpt> {
    let lines: Vec<&str> = source.lines().collect();
    let s = def.start.max(1) as usize;
    if s > lines.len() {
        return None;
    }
    let e = (def.end as usize).min(lines.len()).max(s);
    let n = e - s + 1;
    let take = n.min(MAX_DEF_LINES);
    let text = lines[s - 1..s - 1 + take].join("\n");
    Some(Excerpt {
        kind: ExcerptKind::Definition,
        symbol,
        path: rel(root, path),
        start: s as u32,
        end: (s - 1 + take) as u32,
        text,
        cut_lines: n - take,
    })
}

/// Already in the prompt: inside the file's shown view or an earlier excerpt.
fn contained(emitted: &[(PathBuf, u32, u32)], path: &Path, s: u32, e: u32) -> bool {
    emitted
        .iter()
        .any(|(p, a, b)| p == path && s >= *a && e <= *b)
}

struct Candidate {
    order: u32,
    path: PathBuf,
    def: Def,
    symbol: String,
}

fn gather_deps(
    req: &Request<'_>,
    file_path: &Path,
    root: &Path,
    focus: &[(u32, u32)],
    files: &mut FileCache,
    emitted: &mut Vec<(PathBuf, u32, u32)>,
) -> Vec<Excerpt> {
    let used = idents_in(req.tree, req.source, focus);
    let lines: Vec<&str> = req.source.lines().collect();
    let focus_text: String = focus
        .iter()
        .flat_map(|&(s, e)| {
            lines
                .get(s.saturating_sub(1) as usize..(e as usize).min(lines.len()))
                .unwrap_or(&[])
                .iter()
                .copied()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let qualified = |q: &str, name: &str| {
        [".", "::"]
            .iter()
            .any(|sep| word_at(&focus_text, &format!("{q}{sep}{name}")).is_some())
    };
    let mut cands: Vec<Candidate> = Vec::new();

    // Same file: definitions the focus uses that the view does not show.
    let local_defs = definitions(req.tree, req.source, req.lang);
    for d in &local_defs {
        // A method by bare name is any type's method (trait impls share
        // names): only one the focus reaches through `self`/`this`.
        if d.container.is_some()
            && !["self", "this", "Self", "cls"]
                .iter()
                .any(|q| qualified(q, &d.name))
        {
            continue;
        }
        // Nothing the view already shows, even in part (the class or
        // function that encloses the change uses its own name too).
        let shown = emitted
            .iter()
            .any(|(p, a, b)| p == file_path && d.start <= *b && d.end >= *a);
        if let Some(&l) = used.get(&d.name)
            && !shown
        {
            cands.push(Candidate {
                order: l,
                path: file_path.to_path_buf(),
                def: d.clone(),
                symbol: d.name.clone(),
            });
        }
    }

    // Other files, through the imports.
    let imports = imports_of(req.tree, req.source, req.lang);
    for imp in &imports {
        let first_use = match &imp.wanted {
            Wanted::Names(n) => n.iter().filter_map(|(l, _)| used.get(l)).min().copied(),
            Wanted::Any(Some(l)) => used.get(l.split('.').next().unwrap_or(l)).copied(),
            Wanted::Any(None) => Some(u32::MAX - 1),
        };
        let Some(order) = first_use else { continue };
        let resolved = resolve(file_path, root, imp);
        // Worklist over re-exports: (file, wanted, hops).
        let mut work: Vec<(PathBuf, Wanted, usize)> =
            resolved.into_iter().map(|(f, w)| (f, w, 0)).collect();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        while let Some((f, wanted, hops)) = work.pop() {
            if !seen.insert(f.clone()) || seen.len() > 12 {
                continue;
            }
            let Some(parsed) = files.get(&f) else {
                continue;
            };
            let top = |d: &&Def| d.container.is_none();
            match &wanted {
                Wanted::Names(names) => {
                    let mut missing = Vec::new();
                    for (local, remote) in names {
                        if !used.contains_key(local) {
                            continue;
                        }
                        let found: Vec<&Def> = parsed
                            .defs
                            .iter()
                            .filter(top)
                            .filter(|d| &d.name == remote)
                            .collect();
                        if found.is_empty() {
                            missing.push((local.clone(), remote.clone()));
                        }
                        for d in found.into_iter().take(1) {
                            push_with_members(&mut cands, order, &f, &parsed, d, &used);
                        }
                    }
                    if !missing.is_empty() && hops < MAX_REEXPORT_HOPS {
                        let reexports = imports_of(&parsed.tree, &parsed.source, parsed.lang);
                        for r in &reexports {
                            let binds: Vec<(String, String)> = match &r.wanted {
                                Wanted::Names(n) => n
                                    .iter()
                                    .filter_map(|(l, rr)| {
                                        missing
                                            .iter()
                                            .find(|(_, m)| m == l)
                                            .map(|(ol, _)| (ol.clone(), rr.clone()))
                                    })
                                    .collect(),
                                Wanted::Any(None) => missing.clone(),
                                Wanted::Any(Some(_)) => Vec::new(),
                            };
                            if binds.is_empty() {
                                continue;
                            }
                            for (rf, rw) in resolve(&f, root, r) {
                                let w = match rw {
                                    // A Rust path to an item keeps its own
                                    // item name.
                                    Wanted::Names(n)
                                        if parsed.lang == Language::Rust && n.len() == 1 =>
                                    {
                                        Wanted::Names(vec![(binds[0].0.clone(), n[0].1.clone())])
                                    }
                                    _ => Wanted::Names(binds.clone()),
                                };
                                work.push((rf, w, hops + 1));
                            }
                        }
                    }
                }
                Wanted::Any(ns) => {
                    for d in parsed.defs.iter().filter(top) {
                        if is_generic(&d.name) {
                            continue;
                        }
                        // Through a namespace: `ns.name` / `ns::name`, not
                        // any local that happens to share the name.
                        if let Some(ns) = ns
                            && hops == 0
                            && !qualified(ns, &d.name)
                        {
                            continue;
                        }
                        if let Some(&l) = used.get(&d.name) {
                            push_with_members(&mut cands, l.min(order), &f, &parsed, d, &used);
                        }
                    }
                }
            }
        }
    }

    cands.sort_by_key(|c| c.order);
    let mut out = Vec::new();
    let mut spent = 0usize;
    let mut symbols: HashSet<String> = HashSet::new();
    for c in cands {
        // One definition per name: overloads and same-named helpers in
        // several files would otherwise crowd out everything else.
        if !symbols.insert(c.symbol.clone()) {
            continue;
        }
        if contained(emitted, &c.path, c.def.start, c.def.end) {
            continue;
        }
        let parsed;
        let source: &str = if c.path == file_path {
            req.source
        } else {
            match files.get(&c.path) {
                Some(p) => {
                    parsed = p;
                    &parsed.source
                }
                None => continue,
            }
        };
        let Some(ex) = excerpt_for(root, &c.path, source, &c.def, c.symbol) else {
            continue;
        };
        if spent + ex.cost() > DEPS_BUDGET_BYTES {
            continue;
        }
        spent += ex.cost();
        emitted.push((c.path.clone(), ex.start, ex.end));
        out.push(ex);
    }
    out
}

/// The definition, the members of a type the focus uses (`impl T` methods,
/// class methods), and the small constants a pulled function reads.
fn push_with_members(
    cands: &mut Vec<Candidate>,
    order: u32,
    path: &Path,
    parsed: &Parsed,
    d: &Def,
    used: &HashMap<String, u32>,
) {
    cands.push(Candidate {
        order,
        path: path.to_path_buf(),
        def: d.clone(),
        symbol: d.name.clone(),
    });
    if d.kind == DefKind::Type {
        for m in &parsed.defs {
            if m.container.as_deref() == Some(d.name.as_str())
                && m.kind == DefKind::Func
                && used.contains_key(&m.name)
                // Not inside the part of the type's own excerpt shown.
                && !(m.start >= d.start
                    && m.end <= d.end.min(d.start + MAX_DEF_LINES as u32 - 1))
            {
                cands.push(Candidate {
                    order,
                    path: path.to_path_buf(),
                    def: m.clone(),
                    symbol: format!("{}.{}", d.name, m.name),
                });
            }
        }
    }
    if d.kind == DefKind::Func {
        let body = idents_in(&parsed.tree, &parsed.source, &[(d.start, d.end)]);
        for c in &parsed.defs {
            if c.kind == DefKind::Const
                && c.container.is_none()
                && c.end - c.start < 10
                && body.contains_key(&c.name)
            {
                cands.push(Candidate {
                    order,
                    path: path.to_path_buf(),
                    def: c.clone(),
                    symbol: c.name.clone(),
                });
            }
        }
    }
}

// ── reverse dependencies ────────────────────────────────────────────────

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    "out",
    "coverage",
    "__pycache__",
    "venv",
    "site-packages",
    "__snapshots__",
    "fixtures",
];

fn skip_dir(e: &walkdir::DirEntry) -> bool {
    if !e.file_type().is_dir() || e.depth() == 0 {
        return false;
    }
    let n = e.file_name().to_string_lossy();
    n.starts_with('.') || SKIP_DIRS.contains(&n.as_ref())
}

/// Every source file of the repository (cached per root), bounded.
fn repo_files(root: &Path) -> Arc<Vec<PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Vec<PathBuf>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().ok().and_then(|c| c.get(root).cloned()) {
        return v;
    }
    let v: Vec<PathBuf> = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !skip_dir(e))
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            Language::from_path(e.path()).is_some_and(supported)
                && !e.file_name().to_string_lossy().ends_with(".d.ts")
        })
        .take(MAX_SCAN_FILES)
        .map(|e| e.into_path())
        .collect();
    let v = Arc::new(v);
    if let Ok(mut c) = cache.lock() {
        c.insert(root.to_path_buf(), v.clone());
    }
    v
}

/// File text for the call-site scan, kept for the rest of the run (bounded
/// by [`MAX_CACHED_BYTES`]) so the next reviewed file in the same
/// repository does not read it again.
fn read_cached(p: &Path) -> Option<Arc<str>> {
    type Texts = (u64, HashMap<PathBuf, Option<Arc<str>>>);
    static TEXTS: OnceLock<Mutex<Texts>> = OnceLock::new();
    let texts = TEXTS.get_or_init(Default::default);
    if let Some(t) = texts.lock().ok().and_then(|c| c.1.get(p).cloned()) {
        return t;
    }
    let text: Option<Arc<str>> = std::fs::metadata(p)
        .ok()
        .filter(|m| m.len() <= MAX_SCAN_FILE_BYTES)
        .and_then(|_| std::fs::read_to_string(p).ok())
        .map(Arc::from);
    if let Ok(mut c) = texts.lock() {
        let len = text.as_ref().map_or(0, |t| t.len() as u64);
        if c.0 + len <= MAX_CACHED_BYTES {
            c.0 += len;
            c.1.insert(p.to_path_buf(), text.clone());
        }
    }
    text
}

/// Generated code (schemas, bindings): its changed definitions are many
/// and their consumers are not worth a scan.
fn is_generated(p: &str) -> bool {
    let p = p.replace('\\', "/");
    p.contains("/generated") || p.contains("generated/") || p.contains(".generated.")
}

pub fn is_test_path(p: &str) -> bool {
    let p = p.replace('\\', "/");
    let name = p.rsplit('/').next().unwrap_or(&p);
    p.contains("/test/")
        || p.contains("/tests/")
        || p.contains("/__tests__/")
        || p.contains("/spec/")
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.ends_with("_test.py")
        || name.starts_with("test_")
        || name.ends_with("_tests.rs")
}

fn same_family(a: Language, b: Language) -> bool {
    let fam = |l| match l {
        Language::TypeScript | Language::Tsx => 0,
        Language::Rust => 1,
        Language::Python => 2,
        _ => 3,
    };
    fam(a) == fam(b)
}

fn word_at(line: &str, name: &str) -> Option<usize> {
    let is_w = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let mut from = 0;
    while let Some(i) = line[from..].find(name) {
        let i = from + i;
        let before = line[..i].chars().next_back();
        let after = line[i + name.len()..].chars().next();
        if !before.is_some_and(is_w) && !after.is_some_and(is_w) {
            return Some(i);
        }
        from = i + name.len();
    }
    None
}

fn is_def_or_import_line(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    // A line of a multi-line import or export list: `  Name,` / `  a as b,`.
    let bare = t.trim_end().trim_end_matches(',');
    if bare.split(" as ").all(|w| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    }) || bare.starts_with("type ") && !bare.contains('=')
    {
        return true;
    }
    if t.starts_with("//")
        || t.starts_with('#')
        || t.starts_with('*')
        || t.starts_with("/*")
        || t.starts_with("import ")
        || t.starts_with("use ")
        || t.starts_with("pub use ")
        || t.starts_with("from ")
        || t.starts_with("export {")
        || t.starts_with("export *")
        || t.starts_with("export type {")
    {
        return true;
    }
    [
        "fn ",
        "function ",
        "def ",
        "class ",
        "interface ",
        "type ",
        "struct ",
        "enum ",
        "trait ",
        "const ",
        "let ",
        "static ",
    ]
    .iter()
    .any(|kw| t.contains(&format!("{kw}{name}")))
}

fn gather_callers(
    req: &Request<'_>,
    file_path: &Path,
    root: &Path,
    emitted: &mut Vec<(PathBuf, u32, u32)>,
) -> Vec<Excerpt> {
    let defs = definitions(req.tree, req.source, req.lang);
    let mut names: Vec<String> = Vec::new();
    // Names that must come in through an import of this file to count: a
    // top-level TS/Python definition. Another file's same-named local
    // helper is not a caller (seen on eval/real: `issueToIngress` exists
    // in three integrations). Rust is exempt: `crate::` paths and method
    // calls reach a definition without a `use` of its module.
    let mut needs_import: HashSet<String> = HashSet::new();
    // A method's call site must at least mention its type: `.prepare(` on
    // any object is not a call of this `prepare`.
    let mut owner: HashMap<String, String> = HashMap::new();
    for d in &defs {
        let touched = req.changed.iter().any(|&(s, e)| d.start <= e && d.end >= s);
        if touched && d.name.len() >= 4 && !is_generic(&d.name) && !names.contains(&d.name) {
            if d.container.is_none() && req.lang != Language::Rust {
                needs_import.insert(d.name.clone());
            }
            if let Some(c) = &d.container {
                owner.insert(d.name.clone(), c.clone());
            }
            names.push(d.name.clone());
        }
    }
    // Innermost first is not knowable cheaply; keep source order.
    names.truncate(MAX_CALLER_SYMBOLS);
    if names.is_empty() || is_generated(&file_path.to_string_lossy()) {
        return Vec::new();
    }
    let reviewing_test = is_test_path(&file_path.to_string_lossy());
    let all = repo_files(root);
    let here: Vec<Component<'_>> = file_path
        .parent()
        .map(|p| p.components().collect())
        .unwrap_or_default();
    let mut ranked: Vec<(usize, &PathBuf)> = all
        .iter()
        .filter(|p| p.as_path() != file_path)
        .filter(|p| Language::from_path(p).is_some_and(|l| same_family(l, req.lang)))
        .filter(|p| reviewing_test || !is_test_path(&p.to_string_lossy()))
        .map(|p| {
            let shared = p
                .components()
                .zip(here.iter())
                .take_while(|(a, b)| a == *b)
                .count();
            (shared, p)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));

    let mut hits: HashMap<String, Vec<(PathBuf, u32)>> = HashMap::new();
    let mut read: u64 = 0;
    let mut imports_here: HashMap<PathBuf, bool> = HashMap::new();
    // An import of this file names its stem (or, for an index/__init__
    // file, its directory): a cheap filter before parsing a candidate.
    let stem_hint: String = {
        let stem = file_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if matches!(stem.as_str(), "index" | "__init__" | "mod") {
            file_path
                .parent()
                .and_then(Path::file_name)
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or(stem)
        } else {
            stem
        }
    };
    let mut files = FileCache::default();
    for (_, p) in ranked {
        let pending: Vec<&String> = names
            .iter()
            .filter(|n| hits.get(*n).map_or(0, Vec::len) < MAX_CALL_SITES_PER_SYMBOL)
            .collect();
        if pending.is_empty() || read > MAX_SCAN_BYTES {
            break;
        }
        if is_generated(&p.to_string_lossy()) {
            continue;
        }
        let Some(text) = read_cached(p) else { continue };
        read += text.len() as u64;
        if !pending.iter().any(|n| text.contains(n.as_str())) {
            continue;
        }
        for name in pending {
            if !text.contains(name.as_str()) {
                continue;
            }
            if owner.get(name).is_some_and(|c| word_at(&text, c).is_none()) {
                continue;
            }
            if needs_import.contains(name) {
                let ok = *imports_here.entry(p.clone()).or_insert_with(|| {
                    text.contains(stem_hint.as_str())
                        && files.get(p).is_some_and(|parsed| {
                            imports_of(&parsed.tree, &parsed.source, parsed.lang)
                                .iter()
                                .any(|imp| {
                                    resolve(p, root, imp).iter().any(|(f, _)| f == file_path)
                                })
                        })
                });
                if !ok {
                    continue;
                }
            }
            for (i, line) in text.lines().enumerate() {
                if word_at(line, name).is_some() && !is_def_or_import_line(line, name) {
                    hits.entry(name.clone())
                        .or_default()
                        .push((p.clone(), i as u32 + 1));
                    break; // one site per file per symbol
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut spent = 0usize;
    for name in &names {
        for (p, line) in hits.get(name).into_iter().flatten() {
            let Some(text) = read_cached(p) else { continue };
            let lines: Vec<&str> = text.lines().collect();
            let half = CALL_SITE_LINES / 2;
            let s = line.saturating_sub(half).max(1);
            let e = (s + CALL_SITE_LINES - 1).min(lines.len() as u32);
            if contained(emitted, p, s, e) {
                continue;
            }
            let ex = Excerpt {
                kind: ExcerptKind::CallSite,
                symbol: name.clone(),
                path: rel(root, p),
                start: s,
                end: e,
                text: lines[(s - 1) as usize..e as usize].join("\n"),
                cut_lines: 0,
            };
            if spent + ex.cost() > CALLERS_BUDGET_BYTES {
                continue;
            }
            spent += ex.cost();
            emitted.push((p.clone(), s, e));
            out.push(ex);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    fn all_on() -> ContextExperiments {
        ContextExperiments {
            deps: true,
            callers: true,
            ts_arrows: true,
            dump_dir: None,
        }
    }

    fn run(path: &Path, lang: Language, changed: &[(u32, u32)]) -> Vec<Excerpt> {
        let source = std::fs::read_to_string(path).unwrap();
        let tree = crate::parser::parse(&source, lang).unwrap();
        gather(
            &Request {
                file_path: path,
                source: &source,
                tree: &tree,
                lang,
                changed,
            },
            &all_on(),
        )
    }

    #[test]
    fn toggles_default_off_and_read_from_lookup() {
        let none = ContextExperiments::from_lookup(|_| None);
        assert_eq!(none, ContextExperiments::default());
        assert!(!none.builds_context());
        let some = ContextExperiments::from_lookup(|k| {
            (k == "QUORUM_EXP_DEPS" || k == "QUORUM_EXP_DUMP_CONTEXT").then(|| "1".to_owned())
        });
        assert!(some.deps && !some.callers && !some.ts_arrows);
        assert_eq!(some.dump_dir, Some(PathBuf::from("1")));
    }

    #[test]
    fn ts_resolves_js_specifier_to_ts_body_with_its_constant_and_finds_a_caller() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        write(
            d.path(),
            "src/discovery.ts",
            "export const MAX_PAGES = 5;\n\
             export function sweep(list: () => number[]): number {\n  \
               let n = 0;\n  \
               for (let p = 0; p < MAX_PAGES; p += 1) { n += list().length; }\n  \
               return n;\n\
             }\n",
        );
        let file = write(
            d.path(),
            "src/feature/reconciler.ts",
            "import { sweep } from '../discovery.js';\n\
             \n\
             export const reconcile = () => {\n  \
               return sweep(() => [1, 2]);\n\
             };\n",
        );
        write(
            d.path(),
            "src/feature/route.ts",
            "import { reconcile } from './reconciler.js';\n\
             export function route() {\n  \
               return reconcile();\n\
             }\n",
        );
        let ex = run(&file, Language::TypeScript, &[(4, 4)]);
        let defs: Vec<&Excerpt> = ex
            .iter()
            .filter(|e| e.kind == ExcerptKind::Definition)
            .collect();
        let sweep = defs
            .iter()
            .find(|e| e.symbol == "sweep")
            .expect("sweep pulled");
        assert_eq!(sweep.path, "src/discovery.ts");
        assert!(sweep.text.contains("p < MAX_PAGES"), "{}", sweep.text);
        assert!(
            defs.iter()
                .any(|e| e.symbol == "MAX_PAGES" && e.text.contains("= 5")),
            "constant read by the pulled function: {defs:?}"
        );
        let call = ex
            .iter()
            .find(|e| e.kind == ExcerptKind::CallSite)
            .expect("call site of the changed arrow function");
        assert_eq!(call.symbol, "reconcile");
        assert_eq!(call.path, "src/feature/route.ts");
        assert!(call.text.contains("return reconcile();"));
    }

    #[test]
    fn rust_resolves_crate_and_super_paths_and_skips_code_already_shown() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        write(
            d.path(),
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        write(
            d.path(),
            "src/limits.rs",
            "/// Upper bound.\npub const CAP: usize = 3;\n\npub struct Window { pub size: usize }\n\nimpl Window {\n    pub fn clamp(&self, n: usize) -> usize { n.min(self.size) }\n}\n",
        );
        write(
            d.path(),
            "src/a/helper.rs",
            "pub fn assist(x: usize) -> usize {\n    x + 1\n}\n",
        );
        let file = write(
            d.path(),
            "src/a/mod.rs",
            "mod helper;\nuse crate::limits::{Window, CAP};\n\nfn local(x: usize) -> usize {\n    x * 2\n}\n\npub fn run(w: &Window) -> usize {\n    let n = helper::assist(CAP);\n    w.clamp(n)\n}\n",
        );
        let ex = run(&file, Language::Rust, &[(9, 9)]);
        let syms: Vec<&str> = ex.iter().map(|e| e.symbol.as_str()).collect();
        assert!(syms.contains(&"CAP"), "{syms:?}");
        assert!(syms.contains(&"Window"), "{syms:?}");
        assert!(syms.contains(&"assist"), "{syms:?}");
        let cap = ex.iter().find(|e| e.symbol == "CAP").unwrap();
        assert!(
            cap.text.starts_with("/// Upper bound."),
            "doc kept: {}",
            cap.text
        );
        // `local` is not used by the focus; `run` is the focus itself.
        assert!(
            !syms.contains(&"local") && !syms.contains(&"run"),
            "{syms:?}"
        );
    }

    #[test]
    fn expand_use_tree_flattens_groups_aliases_and_globs() {
        let mut got = expand_use_tree("crate::a::{b, c::{d as e, self}, f::*}");
        got.sort();
        let want = vec![
            (vec!["crate".into(), "a".into(), "b".into()], "b".to_owned()),
            (vec!["crate".into(), "a".into(), "c".into()], "c".to_owned()),
            (
                vec!["crate".into(), "a".into(), "c".into(), "d".into()],
                "e".to_owned(),
            ),
            (vec!["crate".into(), "a".into(), "f".into()], "*".to_owned()),
        ];
        let mut want = want;
        want.sort();
        assert_eq!(got, want);
    }
}
