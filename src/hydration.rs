use crate::parser::Language;

/// Per-file changed line ranges extracted from a unified diff.
/// Each entry maps a file path to a list of `(start_line, end_line)` ranges.
pub type DiffRanges = Vec<(String, Vec<(u32, u32)>)>;

/// Context gathered from AST for lines within a changed region.
#[derive(Debug, Clone, Default)]
pub struct HydrationContext {
    /// Signatures of functions called from within the changed region.
    pub callee_signatures: Vec<String>,
    /// Definitions of custom types used in the changed region.
    pub type_definitions: Vec<String>,
    /// Functions that call any function whose signature changed.
    pub callers: Vec<String>,
    /// Import/use targets referenced in the changed region.
    pub import_targets: Vec<String>,
    /// Bare identifiers for callees + imports referenced in the
    /// changed region. Used by structural retrieval for exact
    /// match against `chunks.qualified_name`. Complement to
    /// `callee_signatures` / `import_targets` which carry the
    /// richer LLM-facing context.
    pub qualified_names: Vec<String>,
    /// Calls in the changed region to names the file does not define:
    /// what [`trace_across_files`] looks for elsewhere (#927). Written as
    /// called, so a definition can be matched to the call's shape: `name`,
    /// `Qualifier::name`, or `receiver.name` (`.name` when the receiver is
    /// not a plain name).
    pub unresolved_calls: Vec<String>,
    /// Type names used in the changed region that the file does not define.
    pub unresolved_types: Vec<String>,
}

/// Hydrate context for a set of changed line ranges within a single file.
pub fn hydrate(
    tree: &tree_sitter::Tree,
    source: &str,
    lang: Language,
    changed_lines: &[(u32, u32)],
) -> HydrationContext {
    if changed_lines.is_empty() {
        return HydrationContext::default();
    }

    let root = tree.root_node();
    let mut ctx = HydrationContext::default();

    // Collect all function definitions and type definitions in the file
    let func_kinds = function_def_kinds(lang);
    let type_kinds = type_def_kinds(lang);
    let call_kinds = call_expr_kinds(lang);
    let import_kinds = import_kinds(lang);

    let mut all_funcs: Vec<(String, String, u32, u32)> = Vec::new(); // (name, signature_text, start_line, end_line)
    let mut all_types: Vec<(String, String)> = Vec::new(); // (name, full_text)
    let mut all_imports: Vec<(String, String)> = Vec::new(); // (imported_name, full_text)

    // Gather definitions
    collect_definitions(
        &root,
        source,
        &func_kinds,
        &type_kinds,
        &import_kinds,
        lang,
        &mut all_funcs,
        &mut all_types,
        &mut all_imports,
    );

    // For each changed region, find function calls and resolve callees
    let mut seen_callees = std::collections::HashSet::new();
    let mut seen_types = std::collections::HashSet::new();

    for &(start, end) in changed_lines {
        collect_calls_in_range(
            &root,
            source,
            lang,
            &call_kinds,
            start,
            end,
            &all_funcs,
            &mut ctx.callee_signatures,
            &mut ctx.qualified_names,
            &mut seen_callees,
            &mut ctx.unresolved_calls,
        );

        collect_type_refs_in_range(
            &root,
            source,
            lang,
            &type_kinds,
            start,
            end,
            &all_types,
            &mut ctx.type_definitions,
            &mut seen_types,
            &mut ctx.unresolved_types,
        );

        // Walk identifier-like leaf nodes (NOT comments / string literals) in the
        // changed range so import filtering can avoid matching tokens that look
        // like identifiers but live inside a comment or string body.
        let mut idents_in_range = std::collections::HashSet::new();
        collect_identifiers_in_range(&root, source, start, end, &mut idents_in_range);

        collect_import_refs_in_range(
            &root,
            source,
            &import_kinds,
            start,
            end,
            &all_imports,
            &idents_in_range,
            &mut ctx.import_targets,
            &mut ctx.qualified_names,
        );
    }

    drop_own_names(&mut ctx, &root, source, &all_types);

    // Caller blast radius: if changed lines contain a function definition,
    // find all callers of that function in the file
    for &(start, end) in changed_lines {
        for (name, _, fstart, _fend) in &all_funcs {
            if *fstart >= start && *fstart <= end {
                // This function's signature is in the changed region
                find_callers_of(
                    &root,
                    source,
                    lang,
                    &call_kinds,
                    name,
                    &all_funcs,
                    &mut ctx.callers,
                );
            }
        }
    }

    ctx
}

/// #927: a call qualified by a type this file defines is this file's; a
/// type parameter (`T`) is defined by its own signature.
fn drop_own_names(
    ctx: &mut HydrationContext,
    root: &tree_sitter::Node,
    source: &str,
    all_types: &[(String, String)],
) {
    ctx.unresolved_calls.retain(|form| {
        form.rsplit_once("::")
            .is_none_or(|(q, _)| !all_types.iter().any(|(t, _)| t == q))
    });
    let generic = type_parameter_names(root, source);
    ctx.unresolved_types.retain(|t| !generic.contains(t));
}

/// One file [`related_files`] compares.
pub struct SourceFile<'a> {
    pub path: &'a std::path::Path,
    pub source: &'a str,
    /// The lines the change removes from it: what they defined counts too,
    /// since a file still calling a removed function is the one to show.
    pub removed: &'a str,
}

/// Which of `files` are related (#928): one calls into, uses a type from or
/// imports the other. For each file, the indices of its related files; the
/// relation goes both ways. Only `files` are looked at, never the tree
/// around them, so a caller compares a change's files once per run.
///
/// Matched by name, with the rules of [`trace_across_files`]: a definition
/// must fit the shape of the use ([`Use::fits`]), both files must be of one
/// language family, and a name that fits definitions in more than
/// [`CROSS_FILE_MAX_DEFINITIONS`] files relates nothing, since which one is
/// meant is a guess (a Go import names its whole package, so there it
/// relates every file). A removed line has lost the `impl` or class around
/// it, so a removed function answers a call of any shape. Unlike there, the
/// whole file's uses count, not the changed region's: an unchanged call of a
/// changed function matters.
/// A language without outline rules, and a file over
/// [`CROSS_FILE_MAX_FILE_BYTES`], has no relations.
pub fn related_files(files: &[SourceFile<'_>]) -> Vec<std::collections::BTreeSet<usize>> {
    use std::collections::{BTreeSet, HashMap, HashSet};
    let family: Vec<Option<&str>> = files
        .iter()
        .map(|f| {
            language_family(f.path).filter(|_| f.source.len() as u64 <= CROSS_FILE_MAX_FILE_BYTES)
        })
        .collect();
    let uses: Vec<FileUses> = files
        .iter()
        .zip(&family)
        .map(|(f, fam)| fam.map_or_else(FileUses::default, |_| file_uses(f)))
        .collect();
    let used: HashSet<&str> = uses
        .iter()
        .flat_map(|u| u.names.iter().map(|(n, _)| n.as_str()))
        .collect();
    // By name: the file, the definition, and whether the change removed it.
    let mut defined: HashMap<String, Vec<(usize, crate::symbol_index::Definition, bool)>> =
        HashMap::new();
    for (i, f) in files
        .iter()
        .enumerate()
        .filter(|(i, _)| family[*i].is_some())
    {
        // Also with each open line closed: a change that renames a function
        // and keeps its body removes `fn old() {` alone, or `fn old(` when
        // the parameters are on lines of their own, which is no function to
        // the Rust outline.
        let body = match family[i] {
            Some("python") => ": pass",
            _ => " {}",
        };
        let closed: String = f
            .removed
            .lines()
            .map(|l| {
                let mut open = Vec::new();
                for c in l.chars() {
                    match c {
                        '(' => open.push(')'),
                        '{' => open.push('}'),
                        c if open.last() == Some(&c) => _ = open.pop(),
                        _ => {}
                    }
                }
                let body = if open.contains(&')') { body } else { "" };
                let close: String = open.iter().rev().collect();
                format!("{l}{close}{body}\n")
            })
            .collect();
        for (text, removed) in [(f.source, false), (f.removed, true), (&closed, true)] {
            let found = crate::symbol_index::outline_named(f.path, text, |n| used.contains(n));
            // An indented value that is one only once closed is a function's
            // local, `    const r = old(`, which no other file can name.
            let local = |d: &crate::symbol_index::Definition| {
                std::ptr::eq(text, closed.as_str())
                    && d.body.starts_with(char::is_whitespace)
                    && !is_function_kind(&d.kind)
                    && !is_type_kind(&d.kind)
            };
            for d in found.unwrap_or_default().into_iter().filter(|d| !local(d)) {
                let all = defined.entry(d.name.clone()).or_default();
                all.push((i, d, removed));
            }
        }
    }

    let mut related = vec![BTreeSet::new(); files.len()];
    let mut relate = |from: usize, to: BTreeSet<usize>, most: usize| {
        if to.len() <= most {
            for t in to {
                related[from].insert(t);
                related[t].insert(from);
            }
        }
    };
    for (from, uses) in uses.iter().enumerate() {
        let other = |i: usize| i != from && family[i] == family[from];
        for (name, used_as) in &uses.names {
            let to = defined
                .get(name)
                .into_iter()
                .flatten()
                .filter(|(i, d, removed)| {
                    let any_shape = *removed
                        && is_function_kind(&d.kind)
                        && !matches!(used_as, Use::Type | Use::Imported);
                    other(*i) && (any_shape || used_as.fits(d))
                })
                .map(|(i, ..)| *i)
                .collect();
            relate(from, to, CROSS_FILE_MAX_DEFINITIONS);
        }
        let most = match family[from] {
            Some("go") => usize::MAX,
            _ => CROSS_FILE_MAX_DEFINITIONS,
        };
        for segment in &uses.import_segments {
            let to = (0..files.len())
                .filter(|&i| other(i) && imported_as(files[i].path) == Some(segment))
                .collect();
            relate(from, to, most);
        }
    }
    related
}

/// What a file takes from outside itself (#928).
#[derive(Default)]
struct FileUses {
    /// Names it calls, uses as types or imports, with how.
    names: Vec<(String, Use)>,
    /// The segments of its import statements that can name a module.
    import_segments: std::collections::BTreeSet<String>,
}

fn file_uses(file: &SourceFile<'_>) -> FileUses {
    // `.mts`, `.cts` and `.pyi` are not reviewed as code (`from_path`), but
    // their family is known, and here they are only compared.
    let lang = Language::from_path(file.path).or_else(|| match language_family(file.path)? {
        "javascript" => Some(Language::TypeScript),
        "python" => Some(Language::Python),
        _ => None,
    });
    let Some(lang) = lang else {
        return FileUses::default();
    };
    let Ok(tree) = crate::parser::parse(file.source, lang) else {
        return FileUses::default();
    };
    let (root, source) = (tree.root_node(), file.source);
    let (mut funcs, mut types, mut imports) = (Vec::new(), Vec::new(), Vec::new());
    collect_definitions(
        &root,
        source,
        &function_def_kinds(lang),
        &type_def_kinds(lang),
        &import_kinds(lang),
        lang,
        &mut funcs,
        &mut types,
        &mut imports,
    );
    let mut ctx = HydrationContext::default();
    collect_calls_in_range(
        &root,
        source,
        lang,
        &call_expr_kinds(lang),
        1,
        u32::MAX,
        &funcs,
        &mut ctx.callee_signatures,
        &mut ctx.qualified_names,
        &mut Default::default(),
        &mut ctx.unresolved_calls,
    );
    collect_type_refs_in_range(
        &root,
        source,
        lang,
        &type_def_kinds(lang),
        1,
        u32::MAX,
        &types,
        &mut ctx.type_definitions,
        &mut Default::default(),
        &mut ctx.unresolved_types,
    );
    drop_own_names(&mut ctx, &root, source, &types);
    // What `use std::..` brings in is no changed file's, however it is used.
    let (from_std, imports): (Vec<_>, Vec<_>) = imports
        .into_iter()
        .partition(|(_, text)| lang == Language::Rust && imports_rust_std(text));
    let is_std = |name: &str| {
        let named = |list: &[(String, String)]| list.iter().any(|(n, _)| n == name);
        named(&from_std) && !named(&imports)
    };
    ctx.unresolved_types.retain(|t| !is_std(t));
    ctx.unresolved_calls.retain(|call| {
        let first = call.split("::").next().unwrap_or(call);
        !is_std(first)
    });
    // From the tree, not `imports`: `use crate::limits::*` brings in no
    // name, and `use crate::MAX as LIMIT` only the new one.
    let statements = import_kinds(lang);
    let mut import_segments = std::collections::BTreeSet::new();
    let mut original_names = Vec::new();
    for node in crate::parser::preorder(root).filter(|n| statements.contains(&n.kind())) {
        let text = &source[node.byte_range()];
        if lang == Language::Rust && imports_rust_std(text) {
            continue;
        }
        import_segments.extend(import_segments_of(text, lang));
        let words: Vec<&str> = words(text).collect();
        let renamed = words.windows(3).filter(|w| w[1] == "as");
        original_names.extend(renamed.map(|w| (w[0].to_owned(), Use::Imported)));
    }
    FileUses {
        names: ctx
            .unresolved_types
            .into_iter()
            .map(|n| (n, Use::Type))
            .chain(ctx.unresolved_calls.iter().map(|c| parse_call_form(c)))
            .chain(imports.into_iter().map(|(n, _)| (n, Use::Imported)))
            .chain(original_names)
            .collect(),
        import_segments,
    }
}

/// `use std::path::Path` is not an import of a changed `path.rs`.
fn imports_rust_std(text: &str) -> bool {
    text.split_once("use ")
        .and_then(|(_, path)| path.split("::").next())
        .is_some_and(|first| matches!(first.trim(), "std" | "core" | "alloc"))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
}

/// The segments of an import statement that can name a module: of its
/// quoted path where it has one (TypeScript, Go), else of the statement. A
/// quoted segment counts with and without its extension: `./user.service`
/// is `user.service.ts`, `./b.js` may be `b.ts`. A Go path names one
/// package, by its last segment before any `/v2`.
fn import_segments_of(text: &str, lang: Language) -> Vec<String> {
    let quoted: Vec<&str> = text.split(['"', '\'']).skip(1).step_by(2).collect();
    if quoted.is_empty() {
        return words(text).map(str::to_owned).collect();
    }
    let named = |path: &'_ str| -> Vec<String> {
        let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if lang == Language::Go {
            if segments.len() > 1 && segments.last().is_some_and(|s| is_go_version(s)) {
                segments.pop();
            }
            segments.drain(..segments.len().saturating_sub(1));
        }
        segments
            .into_iter()
            .flat_map(|s| [s, s.rsplit_once('.').map_or(s, |(stem, _)| stem)])
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    quoted.into_iter().flat_map(named).collect()
}

/// Whether a segment of a Go path is a version, `v2`, which is not part of
/// the package's name.
fn is_go_version(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The name an import gives a file: its module, or for Go its package,
/// which by convention is its directory's name, or that directory's parent's
/// for a version kept in a `v2/` of its own.
fn imported_as(path: &std::path::Path) -> Option<&str> {
    if language_family(path) == Some("go") {
        let mut names = path
            .ancestors()
            .skip(1)
            .map(|dir| dir.file_name()?.to_str());
        let dir = names.next()??;
        let versioned = names.next().flatten().filter(|_| is_go_version(dir));
        return Some(versioned.unwrap_or(dir));
    }
    module_name(path)
}

/// The module a file is: its stem, or its directory's name for a `mod.rs`,
/// `__init__.py` or `index.ts`.
fn module_name(path: &std::path::Path) -> Option<&str> {
    match path.file_stem()?.to_str()? {
        "mod" | "__init__" | "index" => path.parent()?.file_name()?.to_str(),
        stem => Some(stem),
    }
}

/// Where [`trace_across_files`] looks, and how much it adds (#927).
pub struct CrossFile<'a> {
    /// The project searched (the deep tools' root: `find_project_root`).
    pub root: &'a std::path::Path,
    /// The file under review: not searched, and nearest definitions first.
    pub reviewing: &'a std::path::Path,
    /// Asked about each file before it is read; `true` keeps it out. The
    /// CLI passes the repository's `.quorum/review.toml` exclusions, so a
    /// file kept from the model is not pulled in as another file's context.
    pub skip: &'a dyn Fn(&std::path::Path) -> bool,
    /// Bytes of definitions added at most, for the whole file.
    pub budget: usize,
}

/// A name with more definitions than this elsewhere is listed, not
/// expanded: past a few, which one is called is a guess.
pub const CROSS_FILE_MAX_DEFINITIONS: usize = 3;
/// A type longer than this many lines is given by its signature only.
const CROSS_FILE_TYPE_LINES: usize = 20;
/// Files larger than this are not read, as for `find_definition`.
const CROSS_FILE_MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Names looked up at most per file: each is one walk of the project.
const CROSS_FILE_MAX_NAMES: usize = 40;

/// Files whose definitions can answer each other's calls, by extension.
fn language_family(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "go" => "go",
        _ => return None,
    })
}

fn is_function_kind(kind: &str) -> bool {
    matches!(kind, "function" | "method" | "constructor")
}

/// ast-grep's outline calls a Rust trait `interface` and a `type` alias
/// `typeParameter` (quorum's third review of #932).
fn is_type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "struct" | "enum" | "class" | "interface" | "typeParameter"
    )
}

/// Resolve the names the changed region calls or uses as types, which the
/// file itself does not define ([`HydrationContext::unresolved_calls`],
/// [`HydrationContext::unresolved_types`]), through the symbol index, and
/// add them to the same lists the prompt already renders: a function's
/// signature to `callee_signatures`, a type's body (its signature when
/// long) to `type_definitions`, each marked `[path:line]`. Nearest the
/// reviewed file first, within `cross.budget` bytes; what is left out is
/// named in one closing line of `callee_signatures`.
pub fn trace_across_files(ctx: &mut HydrationContext, cross: &CrossFile<'_>) {
    use std::path::Path;
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root = canonical(cross.root);
    let reviewing = canonical(cross.reviewing);
    // Only files in the reviewed file's language: a Rust call is not
    // defined in a Python file, and other languages' files are not parsed.
    // The path as given: canonicalizing can resolve a symlink to a file
    // without the extension the review was routed by.
    let family = language_family(cross.reviewing);
    let skip = |abs: &Path| {
        family.is_none()
            || language_family(abs) != family
            || canonical(abs) == reviewing
            || (cross.skip)(abs)
    };
    let lookup = crate::symbol_index::Lookup {
        reviewing: Some(&reviewing),
        max_results: CROSS_FILE_MAX_DEFINITIONS + 1,
        max_file_bytes: CROSS_FILE_MAX_FILE_BYTES,
        skip: &skip,
    };

    // Each name with the shapes it was used in. Types first: there are
    // fewer of them, and a long run of calls must not crowd them out.
    let mut wanted: Vec<(String, Vec<Use>)> = Vec::new();
    let mut not_looked_up: Vec<String> = Vec::new();
    let uses = ctx
        .unresolved_types
        .iter()
        .map(|n| (n.clone(), Use::Type))
        .chain(ctx.unresolved_calls.iter().map(|c| parse_call_form(c)));
    for (name, used) in uses {
        if let Some(i) = wanted.iter().position(|(n, _)| *n == name) {
            wanted[i].1.push(used);
        } else if wanted.len() < CROSS_FILE_MAX_NAMES {
            wanted.push((name, vec![used]));
        } else if !not_looked_up.contains(&name) {
            not_looked_up.push(name);
        }
    }
    if wanted.is_empty() || family.is_none() {
        return;
    }
    let names: Vec<&str> = wanted.iter().map(|(n, _)| n.as_str()).collect();
    let keep = |d: &crate::symbol_index::Definition| {
        wanted
            .iter()
            .find(|(n, _)| *n == d.name)
            .is_some_and(|(_, used)| used.iter().any(|u| u.fits(d)))
    };
    let found = crate::symbol_index::find_definitions_of(&root, &names, &lookup, &keep);

    let mut entries: Vec<Entry> = Vec::new();
    let mut crowded: Vec<String> = Vec::new();
    for (name, found) in names.iter().zip(found) {
        if found.total > CROSS_FILE_MAX_DEFINITIONS {
            crowded.push(format!("{name} ({} definitions)", found.total));
            continue;
        }
        for d in &found.definitions {
            let path = d.path.to_string_lossy().replace('\\', "/");
            let distance = crate::symbol_index::tree_distance(&reviewing, &root.join(&d.path));
            let (is_type, text) = if is_type_kind(&d.kind) {
                let lines = d.end_line + 1 - d.start_line;
                let shown = if lines <= CROSS_FILE_TYPE_LINES {
                    d.body.as_str()
                } else {
                    d.signature.as_str()
                };
                (true, format!("[{path}:{}]\n{shown}", d.start_line))
            } else {
                (false, format!("[{path}:{}] {}", d.start_line, d.signature))
            };
            entries.push(Entry {
                distance,
                is_type,
                text,
                name: name.to_string(),
            });
        }
    }

    // Nearest first; a stable sort keeps the changed region's order within
    // a distance.
    entries.sort_by_key(|e| e.distance);
    let mut spent = 0;
    let mut over: Vec<String> = Vec::new();
    for Entry {
        is_type,
        text,
        name,
        ..
    } in entries
    {
        if spent + text.len() > cross.budget {
            if !over.contains(&name) {
                over.push(name);
            }
            continue;
        }
        spent += text.len();
        if is_type {
            ctx.type_definitions.push(text);
        } else {
            ctx.callee_signatures.push(text);
        }
    }
    let mut left_out = crowded;
    left_out.extend(
        over.into_iter()
            .map(|n| format!("{n} (over the byte budget)")),
    );
    left_out.extend(
        not_looked_up
            .into_iter()
            .map(|n| format!("{n} (not looked up: over {CROSS_FILE_MAX_NAMES} names)")),
    );
    if !left_out.is_empty() {
        let more = left_out.len().saturating_sub(CROSS_FILE_MAX_LISTED);
        left_out.truncate(CROSS_FILE_MAX_LISTED);
        let tail = if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        };
        ctx.callee_signatures.push(format!(
            "Defined in other files, not shown: {}{tail}",
            left_out.join(", ")
        ));
    }
}

/// Names the file declares as type parameters (`T` in `fn f<T: Bound>`,
/// `class C<T>`, `func F[T any]`), not the bounds beside them.
fn type_parameter_names(
    root: &tree_sitter::Node,
    source: &str,
) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    for node in crate::parser::preorder(*root) {
        if !matches!(node.kind(), "type_parameters" | "type_parameter_list") {
            continue;
        }
        let mut cursor = node.walk();
        for param in node.named_children(&mut cursor) {
            let name = match param.kind() {
                "type_identifier" | "identifier" => Some(param),
                _ => param
                    .child_by_field_name("left")
                    .or_else(|| param.child_by_field_name("name")),
            };
            if let Some(n) = name {
                names.insert(source[n.byte_range()].to_string());
            }
        }
    }
    names
}

/// Names listed in the closing line at most; the rest are counted.
const CROSS_FILE_MAX_LISTED: usize = 12;

/// One definition [`trace_across_files`] may add.
struct Entry {
    /// Steps through the tree from the reviewed file.
    distance: usize,
    /// For `type_definitions`, else `callee_signatures`.
    is_type: bool,
    text: String,
    name: String,
}

/// How the changed region used a name it does not define (#927).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Use {
    /// `name(...)`: a free function, or a type built by calling it.
    Plain,
    /// `Qualifier::name(...)`.
    Scoped(String),
    /// `receiver.name(...)`; empty when the receiver is not a plain name.
    Method(String),
    /// A name in type position.
    Type,
    /// A name an import statement brings in ([`related_files`] only).
    Imported,
}

impl Use {
    /// Whether `d` can be what this use names. A capitalised qualifier is a
    /// type, whose member it must be; a lower-case one or a receiver may be
    /// a module, whose file (or directory) bears its name.
    fn fits(&self, d: &crate::symbol_index::Definition) -> bool {
        let in_module = |m: &str| !m.is_empty() && module_name(&d.path) == Some(m);
        let free_fn = d.parent.is_none() && is_function_kind(&d.kind);
        match self {
            Use::Type => is_type_kind(&d.kind),
            Use::Imported => d.parent.is_none(),
            Use::Plain => {
                d.parent.is_none() && (is_function_kind(&d.kind) || is_type_kind(&d.kind))
            }
            Use::Scoped(q) if q.starts_with(|c: char| c.is_ascii_uppercase()) => {
                d.parent.as_deref() == Some(q.as_str()) && is_function_kind(&d.kind)
            }
            Use::Scoped(q) if matches!(q.as_str(), "crate" | "super" | "self") => free_fn,
            // `inner::check` is also `check` inside `mod inner`.
            Use::Scoped(q) => {
                (free_fn && in_module(q))
                    || (d.parent.as_deref() == Some(q.as_str()) && is_function_kind(&d.kind))
            }
            // A Go method has no parent in the index, but is a `method`.
            Use::Method(r) => {
                (is_function_kind(&d.kind) && (d.parent.is_some() || d.kind == "method"))
                    || (free_fn && in_module(r))
            }
        }
    }
}

/// A call as [`HydrationContext::unresolved_calls`] records it: `callee` is
/// the call's function text, `name` its last segment.
fn call_form(callee: &str, name: &str) -> String {
    let last = |t: &str| {
        let seg = t.rsplit(['.', ':']).next().unwrap_or("");
        let seg = seg.split('<').next().unwrap_or("").trim();
        if is_identifier_like(seg) {
            seg.to_string()
        } else {
            String::new()
        }
    };
    if let Some((receiver, _)) = callee.rsplit_once('.') {
        format!("{}.{name}", last(receiver))
    } else if let Some((qualifier, _)) = callee.rsplit_once("::") {
        let q = last(qualifier.trim_end_matches(':'));
        if q.is_empty() {
            name.to_string()
        } else {
            format!("{q}::{name}")
        }
    } else {
        name.to_string()
    }
}

/// The name and use of a recorded call form.
fn parse_call_form(form: &str) -> (String, Use) {
    if let Some((q, name)) = form.rsplit_once("::") {
        (name.to_string(), Use::Scoped(q.to_string()))
    } else if let Some((r, name)) = form.rsplit_once('.') {
        (name.to_string(), Use::Method(r.to_string()))
    } else {
        (form.to_string(), Use::Plain)
    }
}

fn function_def_kinds(lang: Language) -> Vec<&'static str> {
    match lang {
        Language::Rust => vec!["function_item"],
        Language::Python => vec!["function_definition"],
        Language::TypeScript | Language::Tsx => vec!["function_declaration", "method_definition"],
        Language::Yaml => vec![],
        Language::Bash => vec!["function_definition"],
        Language::Dockerfile => vec![],
        Language::Terraform => vec![],
        Language::Go => vec!["function_declaration", "method_declaration"],
        Language::Cpp => vec!["function_definition"],
    }
}

fn type_def_kinds(lang: Language) -> Vec<&'static str> {
    match lang {
        Language::Rust => vec!["struct_item", "enum_item", "type_item"],
        Language::Python => vec!["class_definition"],
        Language::TypeScript | Language::Tsx => vec![
            "interface_declaration",
            "type_alias_declaration",
            "class_declaration",
        ],
        Language::Yaml => vec![],
        Language::Bash => vec![],
        Language::Dockerfile => vec![],
        Language::Terraform => vec![],
        Language::Go => vec!["type_spec"],
        Language::Cpp => vec![
            "class_specifier",
            "struct_specifier",
            "enum_specifier",
            "union_specifier",
        ],
    }
}

fn call_expr_kinds(lang: Language) -> Vec<&'static str> {
    match lang {
        Language::Rust => vec!["call_expression"],
        Language::Python => vec!["call"],
        Language::TypeScript | Language::Tsx => vec!["call_expression"],
        Language::Yaml => vec![],
        Language::Bash => vec![],
        Language::Dockerfile => vec![],
        Language::Terraform => vec![],
        Language::Go => vec!["call_expression"],
        Language::Cpp => vec!["call_expression"],
    }
}

fn import_kinds(lang: Language) -> Vec<&'static str> {
    match lang {
        Language::Rust => vec!["use_declaration"],
        Language::Python => vec!["import_statement", "import_from_statement"],
        Language::TypeScript | Language::Tsx => vec!["import_statement"],
        Language::Yaml => vec![],
        Language::Bash => vec![],
        Language::Dockerfile => vec![],
        Language::Terraform => vec![],
        Language::Go => vec!["import_declaration"],
        Language::Cpp => vec!["preproc_include"],
    }
}

// Every walk below visits the tree with `crate::parser::preorder`, never by
// recursing per nesting level: a deeply nested file overflowed the stack and
// aborted the review (#784).

#[allow(clippy::too_many_arguments)]
fn collect_definitions(
    root: &tree_sitter::Node,
    source: &str,
    func_kinds: &[&str],
    type_kinds: &[&str],
    import_kinds_list: &[&str],
    lang: Language,
    funcs: &mut Vec<(String, String, u32, u32)>,
    types: &mut Vec<(String, String)>,
    imports: &mut Vec<(String, String)>,
) {
    for node in crate::parser::preorder(*root) {
        let kind = node.kind();
        let line1 = node.start_position().row as u32 + 1;
        let line2 = node.end_position().row as u32 + 1;

        // Language-aware name resolution: C/C++ function_definition has no `name`
        // field, so reading the field directly collected nothing and left
        // callee_signatures permanently empty for C++.
        if func_kinds.contains(&kind)
            && let Some(name_node) = crate::parser::function_name_node(node, lang)
        {
            let name = source[name_node.byte_range()].to_string();
            // Extract first line as signature
            let text = &source[node.byte_range()];
            let sig = text.lines().next().unwrap_or(text).to_string();
            funcs.push((name, sig, line1, line2));
        }

        if type_kinds.contains(&kind)
            && let Some(name_node) = node.child_by_field_name("name")
        {
            let name = source[name_node.byte_range()].to_string();
            let text = source[node.byte_range()].to_string();
            types.push((name, text));
        }

        if import_kinds_list.contains(&kind) {
            let text = source[node.byte_range()].to_string();
            // Extract imported names from the text
            let names = extract_imported_names(&text);
            for name in names {
                imports.push((name, text.clone()));
            }
        }
    }
}

fn extract_imported_names(import_text: &str) -> Vec<String> {
    let mut names = Vec::new();
    // Rust: use std::collections::HashMap; -> "HashMap"
    // Python: from os.path import join -> "join"
    // Python: import sys -> "sys"
    let text = import_text.trim().trim_end_matches(';');

    if text.starts_with("use ") {
        // Rust: handle grouped `use std::collections::{HashMap, BTreeSet}` first.
        if let (Some(open), Some(close)) = (text.find('{'), text.rfind('}'))
            && open < close
        {
            let inner = &text[open + 1..close];
            for part in inner.split(',') {
                let part = part.trim();
                if part.is_empty() || part == "*" {
                    continue;
                }
                // Handle `Foo as Bar` aliases inside the group.
                let name = if let Some(alias) = part.split(" as ").nth(1) {
                    alias.trim()
                } else {
                    // Handle nested paths like `io::{self, Read}` — take last segment.
                    part.rsplit("::").next().unwrap_or(part).trim()
                };
                if !name.is_empty() && name != "*" && name != "self" {
                    names.push(name.to_string());
                } else if name == "self" {
                    // `use foo::{self, ...}` brings `foo` into scope; surface the
                    // parent segment (between "use " and "::{").
                    let head = &text[..open];
                    if let Some(parent) = head.rsplit("::").next() {
                        let parent = parent.trim();
                        if !parent.is_empty() {
                            names.push(parent.to_string());
                        }
                    }
                }
            }
            return names;
        }
        // Rust: last segment after ::, handle `as` aliases
        if let Some(last) = text.rsplit("::").next() {
            let name = last.trim().trim_end_matches(';');
            // Handle `use foo::bar as baz` -> "baz"
            let name = if let Some(alias) = name.split(" as ").nth(1) {
                alias.trim()
            } else {
                name
            };
            if !name.is_empty() && name != "*" {
                names.push(name.to_string());
            }
        }
    } else if text.starts_with("from ") {
        // Python: from X import a, b, c  /  from X import (a, b as c)
        if let Some(after_import) = text.split(" import ").nth(1) {
            let cleaned = after_import
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')');
            for part in cleaned.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let name = if let Some(after_as) = part.split(" as ").nth(1) {
                    after_as.trim()
                } else {
                    part
                };
                if !name.is_empty() {
                    names.push(name.to_string());
                }
            }
        }
    } else if let Some(after_import) = text.strip_prefix("import ") {
        let has_from = text.contains(" from ");
        let has_quoted = text.contains('"');
        if !has_from && has_quoted {
            let body = after_import;
            let mut in_quote = false;
            let mut current = String::new();
            for ch in body.chars() {
                if ch == '"' {
                    if in_quote && !current.is_empty() {
                        let pkg_name = current.rsplit('/').next().unwrap_or(&current);
                        names.push(pkg_name.to_string());
                        current.clear();
                    }
                    in_quote = !in_quote;
                } else if in_quote {
                    current.push(ch);
                }
            }
            return names;
        }
        // TypeScript imports always include ` from `; Python `import sys` does not.
        // This lets us route the parse without language plumbing.
        let is_ts = has_from;
        if is_ts {
            // Strip the trailing ` from "module"` (or `' '`) clause so we only parse
            // the import-clause portion.
            let clause_end = text.rfind(" from ").unwrap_or(text.len());
            let clause = after_import[..clause_end.saturating_sub("import ".len())].trim();

            // Split on the first top-level `{` to separate the default/namespace
            // half from the named-import group. Default imports come BEFORE the
            // brace; named imports come INSIDE it.
            let (head, group) = match clause.find('{') {
                Some(open) => {
                    let close = clause.rfind('}').unwrap_or(clause.len());
                    let inner = if close > open {
                        Some(clause[open + 1..close].to_string())
                    } else {
                        None
                    };
                    let head = clause[..open]
                        .trim()
                        .trim_end_matches(',')
                        .trim()
                        .to_string();
                    (head, inner)
                }
                None => (clause.to_string(), None),
            };

            // Head may contain: "" | "foo" | "* as ns" | "foo, * as ns"
            for part in head.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some(after_as) = part.split(" as ").nth(1) {
                    // namespace or aliased default — local binding is after `as`.
                    let name = after_as.trim();
                    if !name.is_empty() && name != "*" {
                        names.push(name.to_string());
                    }
                } else if part != "*" {
                    // default import: bare identifier.
                    names.push(part.to_string());
                }
            }

            if let Some(inner) = group {
                for part in inner.split(',') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    // For `default as foo` re-export form OR `bar as baz`, prefer
                    // the local binding (after `as`).
                    let name = if let Some(after_as) = part.split(" as ").nth(1) {
                        after_as.trim()
                    } else {
                        part
                    };
                    if !name.is_empty() && name != "*" {
                        names.push(name.to_string());
                    }
                }
            }
            return names;
        }
        // Python: import sys / import os, sys / import foo.bar as baz
        let modules = after_import.trim();
        for part in modules.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let name = if let Some(after_as) = part.split(" as ").nth(1) {
                after_as.trim()
            } else {
                part.split('.').next_back().unwrap_or(part).trim()
            };
            if !name.is_empty() {
                names.push(name.to_string());
            }
        }
    }
    names
}

#[allow(clippy::too_many_arguments)]
fn collect_calls_in_range(
    root: &tree_sitter::Node,
    source: &str,
    _lang: Language,
    call_kinds: &[&str],
    start_line: u32,
    end_line: u32,
    all_funcs: &[(String, String, u32, u32)],
    out: &mut Vec<String>,
    qnames_out: &mut Vec<String>,
    seen: &mut std::collections::HashSet<String>,
    unresolved: &mut Vec<String>,
) {
    // Every node, regardless of whether its parent was in range: nested calls
    // f(g(h())) are each visited, and calls inside outer scopes that happen to
    // open before the changed range are still found.
    for node in crate::parser::preorder(*root) {
        let call_start = node.start_position().row as u32 + 1;
        let call_end = node.end_position().row as u32 + 1;

        // Overlap, not start-only: a multiline call expression like
        //     helper(
        //         1,
        //         2,
        //     )
        // starts before the changed range but its inner lines may be in-range.
        if call_kinds.contains(&node.kind()) && call_start <= end_line && call_end >= start_line {
            // Extract the function name being called
            if let Some(func_node) = node.child_by_field_name("function") {
                let func_text = &source[func_node.byte_range()];
                // Get the simple name (last identifier)
                let call_name = func_text
                    .rsplit('.')
                    .next()
                    .unwrap_or(func_text)
                    .rsplit("::")
                    .next()
                    .unwrap_or(func_text)
                    .trim();

                // Find matching definition
                if !seen.contains(call_name) {
                    for (name, sig, _, _) in all_funcs {
                        if name == call_name {
                            out.push(sig.clone());
                            qnames_out.push(call_name.to_string());
                            seen.insert(call_name.to_string());
                            break;
                        }
                    }
                }
                // `f::<T>()`: the name is the generic function's own
                // (#927; the same-file match above is left as it was).
                let (callee, name) = match func_node.kind() {
                    "generic_function" => {
                        let inner = func_node
                            .child_by_field_name("function")
                            .unwrap_or(func_node);
                        let text = &source[inner.byte_range()];
                        let last = text.rsplit('.').next().unwrap_or(text);
                        (text, last.rsplit("::").next().unwrap_or(last).trim())
                    }
                    _ => (func_text, call_name),
                };
                // A local function of the same name answers a plain call;
                // `module::f()` or `Type::f()` may still be another file's
                // (a qualifier the file defines is dropped in `hydrate`).
                let local = all_funcs.iter().any(|(n, ..)| n == name);
                let form = call_form(callee, name);
                let qualified = form
                    .rsplit_once("::")
                    .is_some_and(|(q, _)| !matches!(q, "self" | "Self" | "super" | "crate"));
                if is_identifier_like(name)
                    && (qualified || (!seen.contains(name) && !local))
                    && !unresolved.contains(&form)
                {
                    unresolved.push(form);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_type_refs_in_range(
    root: &tree_sitter::Node,
    source: &str,
    _lang: Language,
    _type_kinds: &[&str],
    start_line: u32,
    end_line: u32,
    all_types: &[(String, String)],
    out: &mut Vec<String>,
    seen: &mut std::collections::HashSet<String>,
    unresolved: &mut Vec<String>,
) {
    for node in crate::parser::preorder(*root) {
        let node_line = node.start_position().row as u32 + 1;
        // A type the file does not define (#927): `type_identifier` is the
        // kind Rust, TypeScript and Go give a name in type position.
        if node_line >= start_line && node_line <= end_line && node.kind() == "type_identifier" {
            let text = &source[node.byte_range()];
            if !all_types.iter().any(|(name, _)| name == text)
                && !unresolved.iter().any(|n| n == text)
            {
                unresolved.push(text.to_string());
            }
        }

        // Look for type identifiers in the changed range
        if node_line >= start_line && node_line <= end_line && node.child_count() == 0 {
            let text = &source[node.byte_range()];
            // Check if this identifier matches a known type definition
            if !seen.contains(text) {
                for (name, full_def) in all_types {
                    if name == text {
                        out.push(full_def.clone());
                        seen.insert(text.to_string());
                        break;
                    }
                }
            }
        }
    }
}

/// Walk identifier-like leaf nodes inside [start_line, end_line], excluding
/// comments and string-literal interiors. Used by `collect_import_refs_in_range`
/// to scope imports to identifiers actually referenced in the changed range
/// without false-matching tokens that appear in comments or string content.
fn collect_identifiers_in_range(
    root: &tree_sitter::Node,
    source: &str,
    start_line: u32,
    end_line: u32,
    out: &mut std::collections::HashSet<String>,
) {
    let mut walk = crate::parser::preorder(*root);
    while let Some(node) = walk.next() {
        let kind = node.kind();
        // Skip subtrees that cannot legitimately reference an imported name.
        // tree-sitter kind names are language-stable for these.
        if kind.contains("comment")
            || kind == "string_literal"
            || kind == "string"
            || kind == "raw_string_literal"
            || kind == "template_string"
        {
            walk.skip_children();
            continue;
        }

        let n_start = node.start_position().row as u32 + 1;
        let n_end = node.end_position().row as u32 + 1;
        if n_end < start_line || n_start > end_line {
            walk.skip_children();
            continue;
        }

        if node.child_count() == 0 {
            // Leaf — capture identifier-shaped text only when this leaf overlaps the range.
            if n_start <= end_line && n_end >= start_line {
                let text = &source[node.byte_range()];
                if is_identifier_like(text) {
                    out.insert(text.to_string());
                }
            }
        }
    }
}

fn is_identifier_like(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[allow(clippy::too_many_arguments)]
fn collect_import_refs_in_range(
    _node: &tree_sitter::Node,
    _source: &str,
    _import_kinds: &[&str],
    _start_line: u32,
    _end_line: u32,
    all_imports: &[(String, String)],
    idents_in_range: &std::collections::HashSet<String>,
    out: &mut Vec<String>,
    qnames_out: &mut Vec<String>,
) {
    // Per-call scoping: only surface imports whose imported name actually
    // appears as an identifier in the changed range. Avoids the previous
    // behaviour of dumping every file-level import on every review, which
    // dragged unrelated modules into the LLM prompt and broke import-target
    // filtering downstream.
    //
    // We rely on a tree-sitter identifier walk (collect_identifiers_in_range)
    // rather than a textual substring search, so identifier-shaped tokens
    // inside comments or string literals do not count as references.
    let mut seen = std::collections::HashSet::new();
    for (name, text) in all_imports {
        if seen.contains(name) {
            continue;
        }
        if idents_in_range.contains(name) {
            out.push(format!("{}: {}", name, text.trim()));
            qnames_out.push(name.clone());
            seen.insert(name.clone());
        }
    }
}

/// 1-based inclusive line spans of every function definition in the tree,
/// in source order. Used by the diff-first focus view to expand a changed
/// range to the function that contains it.
pub fn function_spans(tree: &tree_sitter::Tree, lang: Language) -> Vec<(u32, u32)> {
    let kinds = function_def_kinds(lang);
    crate::parser::preorder(tree.root_node())
        .filter(|node| kinds.contains(&node.kind()))
        .map(|node| {
            (
                node.start_position().row as u32 + 1,
                node.end_position().row as u32 + 1,
            )
        })
        .collect()
}

/// Parse a unified diff to extract changed line ranges per file.
/// Returns Vec<(file_path, Vec<(start_line, end_line)>)>
///
/// Read off [`crate::diff::ParsedDiff`], the one diff parser (#769); a
/// caller that also needs the hunk text parses once and keeps the
/// `ParsedDiff` instead.
///
/// #562: a file is recorded even when it has no ranges. A deletion-only
/// file legitimately contributes none, and dropping it made it
/// indistinguishable from a file the diff never mentioned -- which is what
/// let `classify_in_diff` stamp `Some(false)` on findings it could not
/// possibly attribute.
///
/// # Errors
/// [`crate::diff::MalformedDiff`] when a hunk's body disagrees with its
/// header's counts.
pub fn parse_unified_diff(diff: &str) -> Result<DiffRanges, crate::diff::MalformedDiff> {
    crate::diff::ParsedDiff::parse(diff).map(|p| p.ranges())
}

fn find_callers_of(
    root: &tree_sitter::Node,
    source: &str,
    _lang: Language,
    call_kinds: &[&str],
    target_name: &str,
    all_funcs: &[(String, String, u32, u32)],
    callers: &mut Vec<String>,
) {
    for node in crate::parser::preorder(*root) {
        if call_kinds.contains(&node.kind())
            && let Some(func_node) = node.child_by_field_name("function")
        {
            let func_text = &source[func_node.byte_range()];
            let call_name = func_text
                .rsplit('.')
                .next()
                .unwrap_or(func_text)
                .rsplit("::")
                .next()
                .unwrap_or(func_text)
                .trim();

            if call_name == target_name {
                // Find which function this call is inside
                let call_line = node.start_position().row as u32 + 1;
                for (fname, _, fstart, fend) in all_funcs {
                    if fname != target_name
                        && call_line >= *fstart
                        && call_line <= *fend
                        && !callers.contains(fname)
                    {
                        callers.push(fname.clone());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Language, parse};

    // -- Callee signatures --

    #[test]
    fn hydrate_callee_signature_rust() {
        let source = "\
fn validate(input: &str) -> bool {
    !input.is_empty()
}

fn process(data: &str) {
    if validate(data) {
        println!(\"ok\");
    }
}
";
        let tree = parse(source, Language::Rust).unwrap();
        // Changed lines: process() at lines 5-8
        let ctx = hydrate(&tree, source, Language::Rust, &[(5, 8)]);
        assert!(
            ctx.callee_signatures
                .iter()
                .any(|s| s.contains("validate") && s.contains("&str")),
            "Should find callee signature for validate(). Got: {:?}",
            ctx.callee_signatures
        );
    }

    #[test]
    fn hydrate_callee_signature_python() {
        let source = "\
def validate(text):
    return len(text) > 0

def process(data):
    if validate(data):
        print('ok')
";
        let tree = parse(source, Language::Python).unwrap();
        let ctx = hydrate(&tree, source, Language::Python, &[(4, 6)]);
        assert!(
            ctx.callee_signatures.iter().any(|s| s.contains("validate")),
            "Should find callee signature for validate(). Got: {:?}",
            ctx.callee_signatures
        );
    }

    #[test]
    fn hydrate_callee_signature_typescript() {
        let source = "\
function validate(input: string): boolean {
    return input.length > 0;
}

function process(data: string) {
    if (validate(data)) {
        console.log('ok');
    }
}
";
        let tree = parse(source, Language::TypeScript).unwrap();
        let ctx = hydrate(&tree, source, Language::TypeScript, &[(5, 9)]);
        assert!(
            ctx.callee_signatures.iter().any(|s| s.contains("validate")),
            "Should find callee signature for validate(). Got: {:?}",
            ctx.callee_signatures
        );
    }

    // -- Type definitions --

    #[test]
    fn hydrate_type_definition_rust() {
        let source = "\
struct Request {
    auth: Option<String>,
    path: String,
}

fn handle(req: Request) {
    println!(\"{}\", req.path);
}
";
        let tree = parse(source, Language::Rust).unwrap();
        // Changed lines: handle() at lines 6-8
        let ctx = hydrate(&tree, source, Language::Rust, &[(6, 8)]);
        assert!(
            ctx.type_definitions.iter().any(|s| s.contains("Request")),
            "Should find type definition for Request. Got: {:?}",
            ctx.type_definitions
        );
    }

    /// Spans are 1-based inclusive and cover nested functions too, which is
    /// what lets a change inside a closure-heavy body expand to its parent.
    /// Bash had no function kind, so a change inside a long shell function
    /// got 20 lines of context instead of the function. Found by CodeRabbit
    /// on #610.
    #[test]
    fn function_spans_cover_bash_functions() {
        let src = "#!/bin/bash\nset -e\n\ndeploy() {\n    echo one\n    echo two\n}\n\nfunction cleanup {\n    rm -f x\n}\n";
        let tree = crate::parser::parse(src, Language::Bash).unwrap();
        assert_eq!(function_spans(&tree, Language::Bash), vec![(4, 7), (9, 11)]);
    }

    #[test]
    fn function_spans_are_one_based_inclusive_in_source_order() {
        let src = "fn a() {\n    1\n}\n\nfn b() {\n    fn inner() {}\n    2\n}\n";
        let tree = crate::parser::parse(src, Language::Rust).unwrap();
        let spans = function_spans(&tree, Language::Rust);
        assert_eq!(spans, vec![(1, 3), (5, 8), (6, 6)]);
    }

    /// `collect_definitions` read the `name` field directly, which C++
    /// function_definition does not have, so callee_signatures was permanently
    /// empty for C++ while the func_kinds arm advertised support.
    #[test]
    fn hydrate_collects_cpp_function_definitions() {
        let source = "\
int helper(int a) {
    return a * 2;
}

void caller(int n) {
    helper(n);
}
";
        let tree = parse(source, Language::Cpp).unwrap();
        let ctx = hydrate(&tree, source, Language::Cpp, &[(5, 7)]);
        assert!(
            ctx.callee_signatures.iter().any(|s| s.contains("helper")),
            "C++ callee signature should be hydrated. Got: {:?}",
            ctx.callee_signatures
        );
    }

    /// Unions are a distinct node kind from struct/class in tree-sitter-cpp, so
    /// omitting `union_specifier` silently drops them from hydration context --
    /// and unions are exactly where a reviewer needs the layout to reason about
    /// type punning, which is common in embedded C.
    #[test]
    fn hydrate_type_definition_cpp_union() {
        let source = "\
union Packet {
    uint32_t raw;
    struct { uint16_t lo; uint16_t hi; } parts;
};

void handle(Packet p) {
    consume(p.raw);
}
";
        let tree = parse(source, Language::Cpp).unwrap();
        let ctx = hydrate(&tree, source, Language::Cpp, &[(6, 8)]);
        assert!(
            ctx.type_definitions.iter().any(|s| s.contains("Packet")),
            "Should find union definition for Packet. Got: {:?}",
            ctx.type_definitions
        );
    }

    #[test]
    fn hydrate_type_definition_typescript() {
        let source = "\
interface User {
    name: string;
    email: string;
}

function greet(user: User) {
    console.log(user.name);
}
";
        let tree = parse(source, Language::TypeScript).unwrap();
        let ctx = hydrate(&tree, source, Language::TypeScript, &[(6, 8)]);
        assert!(
            ctx.type_definitions.iter().any(|s| s.contains("User")),
            "Should find type definition for User. Got: {:?}",
            ctx.type_definitions
        );
    }

    // -- Caller blast radius --

    #[test]
    fn hydrate_caller_blast_radius_rust() {
        let source = "\
fn helper() -> i32 {
    42
}

fn caller_a() {
    let x = helper();
}

fn caller_b() {
    let y = helper();
}

fn no_call() {
    let z = 1;
}
";
        let tree = parse(source, Language::Rust).unwrap();
        // Changed lines: helper() signature at lines 1-3
        let ctx = hydrate(&tree, source, Language::Rust, &[(1, 3)]);
        assert!(
            ctx.callers.iter().any(|s| s.contains("caller_a")),
            "Should find caller_a. Got: {:?}",
            ctx.callers
        );
        assert!(
            ctx.callers.iter().any(|s| s.contains("caller_b")),
            "Should find caller_b. Got: {:?}",
            ctx.callers
        );
        assert!(
            !ctx.callers.iter().any(|s| s.contains("no_call")),
            "Should NOT find no_call"
        );
    }

    // -- Import targets --

    #[test]
    fn hydrate_import_targets_rust() {
        let source = "\
use std::collections::HashMap;
use std::io::Read;

fn process() {
    let mut map = HashMap::new();
}
";
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(4, 6)]);
        assert!(
            ctx.import_targets.iter().any(|s| s.contains("HashMap")),
            "Should find HashMap import. Got: {:?}",
            ctx.import_targets
        );
    }

    #[test]
    fn hydrate_import_targets_python() {
        let source = "\
from os.path import join
import sys

def process():
    path = join('/tmp', 'test')
";
        let tree = parse(source, Language::Python).unwrap();
        let ctx = hydrate(&tree, source, Language::Python, &[(4, 5)]);
        assert!(
            ctx.import_targets.iter().any(|s| s.contains("join")),
            "Should find join import. Got: {:?}",
            ctx.import_targets
        );
    }

    // -- Edge cases --

    #[test]
    fn hydrate_no_context_for_unchanged_lines() {
        let source = "\
fn foo() { }
fn bar() { foo(); }
";
        let tree = parse(source, Language::Rust).unwrap();
        // Changed lines: only foo() at line 1
        let ctx = hydrate(&tree, source, Language::Rust, &[(1, 1)]);
        // foo doesn't call anything, so callee_signatures should be empty
        assert!(ctx.callee_signatures.is_empty());
    }

    #[test]
    fn hydrate_recursive_call_no_infinite_loop() {
        let source = "\
fn recurse(n: i32) -> i32 {
    if n <= 0 { return 0; }
    recurse(n - 1)
}
";
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(1, 4)]);
        // Should not infinite loop; callee is itself
        assert!(ctx.callee_signatures.len() <= 1);
    }

    #[test]
    fn hydrate_missing_definition_graceful() {
        let source = "\
fn process() {
    external_crate_fn();
}
";
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(1, 3)]);
        // external_crate_fn not defined in file — should not crash, just empty
        assert!(
            ctx.callee_signatures.is_empty()
                || ctx
                    .callee_signatures
                    .iter()
                    .all(|s| !s.contains("fn external_crate_fn"))
        );
    }

    #[test]
    fn hydrate_empty_changed_lines() {
        let source = "fn foo() { }";
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[]);
        assert!(ctx.callee_signatures.is_empty());
        assert!(ctx.type_definitions.is_empty());
        assert!(ctx.callers.is_empty());
        assert!(ctx.import_targets.is_empty());
    }

    // -- Diff-aware hydration tests --

    #[test]
    fn hydrate_diff_range_smaller_than_full_file() {
        let source = "\
fn unrelated() -> i32 { 42 }

fn validate(input: &str) -> bool { !input.is_empty() }

fn process(data: &str) {
    if validate(data) {
        println!(\"ok\");
    }
}

fn another_unrelated() -> i32 { 99 }
";
        let tree = parse(source, Language::Rust).unwrap();

        // Full file hydration
        let total_lines = source.lines().count() as u32;
        let full = hydrate(&tree, source, Language::Rust, &[(1, total_lines)]);

        // Diff-aware: only lines 5-9 changed (the process function)
        let diff = hydrate(&tree, source, Language::Rust, &[(5, 9)]);

        // Diff hydration should find callee (validate) but NOT unrelated functions
        assert!(
            diff.callee_signatures
                .iter()
                .any(|s| s.contains("validate"))
        );
        // Full hydration gets everything
        assert!(full.callee_signatures.len() >= diff.callee_signatures.len());
    }

    // -- Diff parser tests --

    /// The original fixture of this test, unchanged: its first hunk promises
    /// 5 old-side and 8 new-side lines and carries 3, so db.py's headers sit
    /// inside auth.py's hunk. Reading by counts attributed db.py's hunk to
    /// auth.py and lost db.py (#769 review). That is a malformed diff: an
    /// error naming the line and the file, not a guess.
    #[test]
    fn parse_diff_short_hunk_before_the_next_file_is_an_error() {
        let diff = "\
--- a/src/auth.py
+++ b/src/auth.py
@@ -10,5 +10,8 @@ def login():
+    validate(user)
+    check_token(token)
+    return True
--- a/src/db.py
+++ b/src/db.py
@@ -20,3 +20,5 @@ def query():
+    cursor.execute(sql)
";
        let err = parse_unified_diff(diff).expect_err("a short hunk is malformed");
        assert_eq!(
            (err.line, err.hunk_line, err.file.as_str(), err.kind),
            (
                7,
                Some(3),
                "src/auth.py",
                crate::diff::MalformedKind::HunkEndsShort {
                    old_missing: 5,
                    new_missing: 5,
                    at_eof: false
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn parse_diff_empty() {
        assert!(parse_unified_diff("").unwrap().is_empty());
    }

    /// The original fixture's first hunk promises 3 old-side and 4 new-side
    /// lines and carries one: the next `@@` ends it short, an error. A
    /// well-formed two-hunk file gets both ranges.
    #[test]
    fn parse_diff_multiple_hunks_same_file() {
        let short = "\
--- a/src/main.rs
+++ b/src/main.rs
@@ -5,3 +5,4 @@ fn foo():
+    bar()
@@ -20,2 +21,5 @@ fn baz():
+    qux()
";
        let err = parse_unified_diff(short).expect_err("a short hunk is malformed");
        assert_eq!(
            (err.line, err.hunk_line, err.file.as_str()),
            (5, Some(3), "src/main.rs")
        );
        let diff = "\
--- a/src/main.rs
+++ b/src/main.rs
@@ -5,3 +5,4 @@ fn foo():
 a
 b
+    bar()
 c
@@ -20,2 +21,5 @@ fn baz():
 d
+    qux()
+    quux()
+    corge()
 e
";
        let parsed = parse_unified_diff(diff).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "src/main.rs");
        assert_eq!(parsed[0].1.len(), 2);
        assert_eq!(parsed[0].1[0], (5, 8)); // +5,4
        assert_eq!(parsed[0].1[1], (21, 25)); // +21,5
    }

    #[test]
    fn hydrate_exposes_bare_callee_qualified_names() {
        // Structural retrieval needs bare identifiers to match
        // chunks.qualified_name. The full signature is useful for
        // the LLM prompt; the bare name is useful for lookup.
        let source = "\
fn validate(input: &str) -> bool {
    !input.is_empty()
}

fn process(data: &str) {
    if validate(data) {
        println!(\"ok\");
    }
}
";
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(5, 8)]);
        assert!(
            ctx.qualified_names.iter().any(|n| n == "validate"),
            "expected bare 'validate' in qualified_names, got {:?}",
            ctx.qualified_names
        );
    }

    // -- #175: hydrate handles multi-byte UTF-8 source (paper-bug regression) --

    #[test]
    fn hydrate_correctly_processes_source_with_multibyte_utf8() {
        let source = "// Greeting: こんにちは 🦀\n\
                      fn helper() -> String { \"x\".to_string() }\n\
                      fn process(input: &str) -> String {\n\
                      \x20   let _ = helper();\n\
                      \x20   input.to_string()\n\
                      }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();

        // Range [(4,4)] covers `let _ = helper();`. Line 1's multibyte chars
        // would expose any line-to-byte arithmetic that ignored UTF-8 boundaries.
        let ctx = hydrate(&tree, source, Language::Rust, &[(4, 4)]);

        // Positive assertion: the function ran to completion AND produced
        // expected results. Without this, a swallowed panic returning
        // Default would pass a no-panic check vacuously.
        assert!(
            ctx.callee_signatures
                .iter()
                .any(|s| s.starts_with("fn helper")),
            "expected `helper` callee even when source contains multibyte UTF-8; got {:?}",
            ctx.callee_signatures
        );
    }

    #[test]
    fn hydrate_does_not_panic_when_change_range_contains_emoji() {
        let source = "fn greet() -> &'static str {\n\
                      \x20   \"こんにちは 🦀\"\n\
                      }\n\
                      fn caller() { greet(); }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(2, 2)]); // emoji line
        // Hydration may or may not pick up greet's signature here — but it MUST NOT panic.
        let _ = ctx;
    }

    // -- #174: import_targets scoping to changed range --

    #[test]
    fn import_targets_only_includes_imports_referenced_in_changed_range() {
        let source = "use std::collections::HashMap;\n\
                      use std::sync::Arc;\n\
                      fn touched() {\n\
                      \x20   let _: Arc<u32> = Arc::new(0);\n\
                      }\n\
                      fn untouched() {\n\
                      \x20   let _: HashMap<String, u32> = HashMap::new();\n\
                      }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        // Only line 4 (Arc usage in `touched`) changes.
        let ctx = hydrate(&tree, source, Language::Rust, &[(4, 4)]);
        let arc_count = ctx
            .import_targets
            .iter()
            .filter(|i| i.ends_with("::Arc") || i.as_str() == "Arc" || i.starts_with("Arc:"))
            .count();
        let hashmap_count = ctx
            .import_targets
            .iter()
            .filter(|i| {
                i.ends_with("::HashMap") || i.as_str() == "HashMap" || i.starts_with("HashMap:")
            })
            .count();
        assert_eq!(
            arc_count, 1,
            "Arc must be hydrated exactly once; got {:?}",
            ctx.import_targets
        );
        assert_eq!(
            hashmap_count, 0,
            "HashMap must NOT be hydrated; got {:?}",
            ctx.import_targets
        );
        assert!(
            !ctx.import_targets.is_empty(),
            "import_targets unexpectedly empty"
        );
    }

    #[test]
    fn import_targets_symmetric_when_changed_range_covers_other_function() {
        let source = "use std::collections::HashMap;\n\
                      use std::sync::Arc;\n\
                      fn touched() {\n\
                      \x20   let _: Arc<u32> = Arc::new(0);\n\
                      }\n\
                      fn untouched() {\n\
                      \x20   let _: HashMap<String, u32> = HashMap::new();\n\
                      }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(7, 7)]); // HashMap line
        let arc_count = ctx
            .import_targets
            .iter()
            .filter(|i| i.ends_with("::Arc") || i.as_str() == "Arc" || i.starts_with("Arc:"))
            .count();
        let hashmap_count = ctx
            .import_targets
            .iter()
            .filter(|i| {
                i.ends_with("::HashMap") || i.as_str() == "HashMap" || i.starts_with("HashMap:")
            })
            .count();
        assert_eq!(
            arc_count, 0,
            "Arc must NOT be hydrated when HashMap line is changed"
        );
        assert_eq!(
            hashmap_count, 1,
            "HashMap must be hydrated; got {:?}",
            ctx.import_targets
        );
    }

    // -- #173: TypeScript default/namespace import bindings --

    #[test]
    fn extract_imported_names_typescript_default_import_uses_local_binding() {
        let names = extract_imported_names("import foo from \"x\";");
        assert_eq!(names, vec!["foo".to_string()], "got {names:?}");
    }

    #[test]
    fn extract_imported_names_typescript_mixed_default_and_named() {
        let names = extract_imported_names("import foo, { bar, baz } from \"x\";");
        assert_eq!(
            names,
            vec!["foo".to_string(), "bar".to_string(), "baz".to_string()],
            "mixed default+named must yield local binding plus named members; got {names:?}"
        );
    }

    #[test]
    fn extract_imported_names_typescript_namespace_import() {
        let names = extract_imported_names("import * as ns from \"x\";");
        assert_eq!(names, vec!["ns".to_string()], "got {names:?}");
    }

    #[test]
    fn extract_imported_names_typescript_default_with_namespace() {
        let names = extract_imported_names("import foo, * as ns from \"x\";");
        assert_eq!(
            names,
            vec!["foo".to_string(), "ns".to_string()],
            "got {names:?}"
        );
    }

    // -- #172: extract_imported_names splits Rust grouped use --

    #[test]
    fn extract_imported_names_splits_rust_grouped_use() {
        let names = extract_imported_names("use std::collections::{HashMap, BTreeSet};");
        assert_eq!(names, vec!["HashMap".to_string(), "BTreeSet".to_string()]);
    }

    // -- #170: collect_calls_in_range overlap (not start-only) --

    #[test]
    fn collect_calls_in_range_finds_call_when_only_inner_line_changed() {
        let source = "fn helper(a: i32, b: i32) -> i32 { a + b }\n\
                      fn caller() {\n\
                      \x20   helper(\n\
                      \x20       1,\n\
                      \x20       2,\n\
                      \x20   );\n\
                      }\n";
        // helper() spans lines 3..=6 (the call expression). Only line 4 (the "1," argument) is in the changed range.
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(4, 4)]);
        let helper_sigs: Vec<_> = ctx
            .callee_signatures
            .iter()
            .filter(|s| s.starts_with("fn helper"))
            .collect();
        assert_eq!(
            helper_sigs.len(),
            1,
            "expected exactly one `fn helper` signature; got {:?}",
            ctx.callee_signatures
        );
    }

    #[test]
    fn collect_calls_in_range_negative_control_does_not_hydrate_callees_outside_range() {
        // Same source; range [(1,1)] covers only the `fn helper` definition line.
        // No CALL of helper exists in that range, so callee_signatures must be empty.
        let source = "fn helper(a: i32, b: i32) -> i32 { a + b }\n\
                      fn caller() {\n\
                      \x20   helper(\n\
                      \x20       1,\n\
                      \x20       2,\n\
                      \x20   );\n\
                      }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(1, 1)]);
        assert!(
            ctx.callee_signatures
                .iter()
                .all(|s| !s.starts_with("fn helper")),
            "range [(1,1)] should not hydrate `helper` as a callee; got {:?}",
            ctx.callee_signatures
        );
    }

    // -- #171: parse_unified_diff omitted-count handling --

    #[test]
    fn parse_unified_diff_handles_omitted_count_in_hunk_header() {
        // Single-line hunks omit the ",1" count: "@@ -10 +10 @@"
        let diff = "diff --git a/file.rs b/file.rs\n--- a/file.rs\n+++ b/file.rs\n@@ -10 +10 @@\n-old\n+new\n";
        let result = parse_unified_diff(diff).unwrap();
        assert_eq!(result.len(), 1, "expected one file");
        assert_eq!(result[0].0, "file.rs");
        assert_eq!(
            result[0].1,
            vec![(10, 10)],
            "single-line hunk should yield (10, 10)"
        );
    }

    #[test]
    fn parse_unified_diff_does_not_panic_on_signed_line_numbers() {
        // The "-" prefix in "-10" must not mis-parse as negative or panic.
        let diff = "+++ b/x.rs\n@@ -10 +10 @@\n";
        let _ = parse_unified_diff(diff); // must not panic
    }

    #[test]
    fn parse_unified_diff_handles_asymmetric_omitted_count() {
        // -1,3 has count, +5 omits count (single-line add).
        let diff = "+++ b/x.rs\n@@ -1,3 +5 @@\n-a\n-b\n-c\n+x\n";
        let result = parse_unified_diff(diff).unwrap();
        assert_eq!(result, vec![("x.rs".into(), vec![(5, 5)])]);
    }

    #[test]
    fn parse_unified_diff_handles_pure_deletion_hunk() {
        // +N,0 = pure deletion at line N. Must not produce a (N, N-1) garbage range.
        //
        // This asked the reader to "document and assert one" of two possible
        // behaviours and then asserted neither: both its guards were
        // conditional, so it ran zero assertions. Before #562 `first()` was
        // None because the file was dropped; after #562 the file is kept and
        // `ranges` is empty, so the loop body never runs. Vacuous either way.
        //
        // #562 settled the choice: the file is kept so that "deletion-only"
        // can be told from "not in the diff", and it contributes no
        // post-image range.
        let diff = "+++ b/y.rs\n@@ -10,3 +10,0 @@\n-a\n-b\n-c\n";
        let result = parse_unified_diff(diff).unwrap();

        let (path, ranges) = result
            .first()
            .expect("a deletion-only file is kept, not dropped");
        assert_eq!(path, "y.rs");
        assert!(
            ranges.is_empty(),
            "a +N,0 hunk contributes no post-image range; got {ranges:?}"
        );
    }

    #[test]
    fn hydrate_exposes_bare_import_qualified_names() {
        let source = "\
use std::collections::HashMap;

fn uses_map() {
    let _m: HashMap<String, u32> = HashMap::new();
}
";
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(3, 5)]);
        assert!(
            ctx.qualified_names.iter().any(|n| n == "HashMap"),
            "expected bare 'HashMap' in qualified_names, got {:?}",
            ctx.qualified_names
        );
    }

    // -- Caller blast radius scope tests (#178) --

    #[test]
    fn caller_blast_radius_ignores_body_only_edits() {
        let source = "fn helper() -> i32 {\n    42\n}\n\nfn caller() {\n    helper();\n}\n";
        // Line 1 = `fn helper()...`, line 2 = `    42`, line 3 = `}`
        // Only line 2 (body) is changed -- should NOT trigger caller search
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(2, 2)]);
        assert!(
            ctx.callers.is_empty(),
            "body-only edit should not trigger caller blast radius"
        );
    }

    #[test]
    fn caller_blast_radius_triggers_on_signature_edit() {
        let source = "fn helper() -> i32 {\n    42\n}\n\nfn caller() {\n    helper();\n}\n";
        // Line 1 = signature of `helper` -- SHOULD trigger caller search
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(1, 1)]);
        assert!(
            !ctx.callers.is_empty(),
            "signature edit should trigger caller blast radius"
        );
    }

    #[test]
    fn caller_blast_radius_wide_body_edit_no_trigger() {
        let source = "fn big_fn(x: i32) -> i32 {\n    let a = x + 1;\n    let b = a * 2;\n    let c = b - 3;\n    c\n}\n\nfn user() {\n    big_fn(5);\n}\n";
        // Lines 2-5 are body only, signature is line 1
        let tree = parse(source, Language::Rust).unwrap();
        let ctx = hydrate(&tree, source, Language::Rust, &[(2, 5)]);
        assert!(
            ctx.callers.is_empty(),
            "wide body edit should not trigger caller blast radius"
        );
    }

    // -- #179: Python import parsing returns correct local names --

    #[test]
    fn python_from_import_as_returns_local_binding() {
        let names = extract_imported_names("from os.path import join as pjoin, exists");
        assert_eq!(names, vec!["pjoin", "exists"]);
    }

    #[test]
    fn python_from_import_parenthesized() {
        let names = extract_imported_names("from os import (path, getcwd, listdir)");
        assert_eq!(names, vec!["path", "getcwd", "listdir"]);
    }

    #[test]
    fn python_from_import_parenthesized_with_alias_and_trailing_comma() {
        let names = extract_imported_names("from os import (path as p, getcwd,)");
        assert_eq!(names, vec!["p", "getcwd"]);
    }

    #[test]
    fn python_from_import_mixed_alias_and_plain() {
        let names = extract_imported_names("from x import foo, bar as b");
        assert_eq!(names, vec!["foo", "b"]);
    }

    #[test]
    fn python_import_as_returns_alias() {
        let names = extract_imported_names("import foo.bar as baz");
        assert_eq!(names, vec!["baz"]);
    }

    #[test]
    fn python_import_dotted_no_alias() {
        let names = extract_imported_names("import os.path");
        assert_eq!(names, vec!["path"]);
    }

    #[test]
    fn python_import_simple_no_alias() {
        let names = extract_imported_names("import sys");
        assert_eq!(names, vec!["sys"]);
    }

    #[test]
    fn python_from_importlib_not_split_on_module_name() {
        let names = extract_imported_names("from importlib import abc");
        assert_eq!(names, vec!["abc"]);
    }

    #[test]
    fn python_import_comma_separated_modules() {
        let names = extract_imported_names("import os, sys, json");
        assert_eq!(names, vec!["os", "sys", "json"]);
    }

    #[test]
    fn python_import_comma_separated_dotted_with_alias() {
        let names = extract_imported_names("import os.path, foo.bar as baz");
        assert_eq!(names, vec!["path", "baz"]);
    }

    // -- Batch 4 reality verification: regression pins for #168-#175 --

    // Test 1 (#175) — UTF-8 boundary safety
    #[test]
    fn hydrate_does_not_panic_on_multibyte_utf8_at_buffer_boundary() {
        // Adversarial: multi-byte UTF-8 immediately before EOF (no trailing newline),
        // a CJK char inside a comment, and a BOM-like prefix. If any &source[i..j]
        // slice were computed from a non-tree-sitter byte index, this would panic.
        let source = "\u{FEFF}// 测试 unwrap() — 🦀 こんにちは\n\
                      fn helper() -> u32 { 0 }\n\
                      fn caller() {\n\
                      \x20   let _ = helper();\n\
                      }";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hydrate(&tree, source, Language::Rust, &[(4, 4)])
        }));
        assert!(res.is_ok(), "hydrate panicked on multi-byte UTF-8 input");
        let ctx = res.unwrap();
        // Real behavior assertion — not vacuous: helper() must still hydrate.
        assert!(
            ctx.callee_signatures.iter().any(|s| s.contains("helper")),
            "expected helper() to hydrate even with multi-byte source; got {:?}",
            ctx.callee_signatures,
        );
    }

    // Test 2 (#171) — pure-deletion hunk
    #[test]
    fn parse_unified_diff_handles_pure_deletion_hunk_without_underflow() {
        // Hunk header "@@ -1 +0,0 @@" = full-file or single-line pure deletion.
        // count=0 must NOT push a (0, 0u32-1) underflow range, and must not panic.
        // That is the property this test exists for, and it is unchanged.
        let diff = "+++ b/foo.rs\n@@ -1 +0,0 @@\n-only line\n";
        let result = parse_unified_diff(diff).unwrap();

        // #562 changed the incidental half. This used to assert foo.rs was
        // dropped entirely, which was a consequence of the drop-empty
        // condition rather than something anyone wanted: it made
        // "deletion-only" indistinguishable from "not in the diff", so
        // `classify_in_diff` stamped `Some(false)` on findings it could not
        // attribute. The file is now kept with no ranges.
        let foo = result
            .iter()
            .find(|(p, _)| p == "foo.rs")
            .expect("a deletion-only file is kept so it can be told from an untouched one");
        assert!(
            foo.1.is_empty(),
            "no post-image range may be emitted for a +0,0 hunk; got {:?}",
            foo.1,
        );
    }

    // Test 3 (#172) — nested grouped use (known limit pin)
    #[test]
    fn extract_imported_names_handles_nested_grouped_use() {
        // Pre-#172 bug glued names with ", ". Post-fix grouped-use loop at
        // hydration.rs:191-220 splits on ',' then rsplit("::") on each part.
        // For `bar::{Baz}` rsplit("::") returns the literal "{Baz}" — i.e. nested
        // groups are a KNOWN LIMIT, not fixed by #172. Pin current shape exactly:
        let names = extract_imported_names("use foo::{bar::{Baz}, zot}");
        assert_eq!(
            names,
            vec!["{Baz}".to_string(), "zot".to_string()],
            "nested grouped use produces literal '{{Baz}}' — known limit; \
             a future AST-based extractor should yield ['Baz', 'zot']. \
             File follow-up issue if this assertion changes."
        );
    }

    // Test 4 (#173) — TypeScript default-import local binding
    #[test]
    fn extract_imported_names_typescript_default_import_uses_local_binding_pin() {
        // Pre-fix: returned ["default"]. Post-fix at hydration.rs:247-310:
        // emits the local binding identifier.
        let names = extract_imported_names("import foo from \"x\";");
        assert_eq!(names, vec!["foo".to_string()], "got {:?}", names);
    }

    // Test 5 (#170) — TS arrow-fn multi-line call site overlap
    #[test]
    fn collect_calls_in_range_finds_typescript_arrow_fn_multiline_call() {
        // gpt-5.4-named edge: arrow-fn const declaration whose call is multi-line.
        // Pre-fix: only the start line was checked; if changed range is the *inner*
        // line, the call was missed.
        let source = "function g(a: number, b: number): number { return a + b; }\n\
                      const f = () => g(\n\
                      \x20   1,\n\
                      \x20   2,\n\
                      );\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        // Only line 3 (the "1," argument) is in the changed range.
        let ctx = hydrate(&tree, source, Language::TypeScript, &[(3, 3)]);
        assert_eq!(
            ctx.callee_signatures
                .iter()
                .filter(|s| s.contains("g"))
                .count(),
            1,
            "expected exactly one signature containing 'g'; got {:?}",
            ctx.callee_signatures,
        );
    }

    /// #784: hydration of an ordinarily nested file, pinned on the recursive
    /// walk before it was made iterative. Order matters: callees, types and
    /// imports are rendered into the prompt in the order collected.
    const NESTED_RUST: &str = "\
use std::collections::{HashMap, BTreeSet};
use std::io::Read;

struct Config { depth: u32 }
enum Mode { Fast, Slow }

fn helper(c: &Config) -> u32 { c.depth }
fn other(m: Mode) -> bool { matches!(m, Mode::Fast) }

fn process(items: Vec<u32>) -> HashMap<u32, u32> {
    let mut out = HashMap::new();
    for i in items {
        if i > 0 {
            match i % 3 {
                0 => { out.insert(i, helper(&Config { depth: i })); }
                1 => { if other(Mode::Slow) { out.insert(i, (((i + 1) * 2) - 1)); } }
                _ => { let _ = (|| helper(&Config { depth: wrap(i) }))(); }
            }
        }
    }
    // Read is named here, BTreeSet only in this comment
    out
}

fn wrap(x: u32) -> u32 { x }

fn outer() { let _ = process(vec![1, 2, 3]); }
fn twice() { let _ = wrap(wrap(1)); }
";

    fn hydrate_nested(ranges: &[(u32, u32)]) -> HydrationContext {
        let tree = parse(NESTED_RUST, Language::Rust).unwrap();
        hydrate(&tree, NESTED_RUST, Language::Rust, ranges)
    }

    #[test]
    fn hydrate_nested_file_whole_range_is_unchanged() {
        let ctx = hydrate_nested(&[(1, 30)]);
        assert_eq!(
            ctx.callee_signatures,
            vec![
                "fn helper(c: &Config) -> u32 { c.depth }",
                "fn other(m: Mode) -> bool { matches!(m, Mode::Fast) }",
                "fn wrap(x: u32) -> u32 { x }",
                "fn process(items: Vec<u32>) -> HashMap<u32, u32> {",
            ]
        );
        assert_eq!(
            ctx.type_definitions,
            vec!["struct Config { depth: u32 }", "enum Mode { Fast, Slow }"]
        );
        assert_eq!(
            ctx.import_targets,
            vec![
                "HashMap: use std::collections::{HashMap, BTreeSet};",
                // The `use` line is in range, so BTreeSet is named there.
                "BTreeSet: use std::collections::{HashMap, BTreeSet};",
                "Read: use std::io::Read;",
            ]
        );
        assert_eq!(ctx.callers, vec!["process", "outer", "twice"]);
        assert_eq!(
            ctx.qualified_names,
            vec![
                "helper", "other", "wrap", "process", "HashMap", "BTreeSet", "Read"
            ]
        );
    }

    #[test]
    fn hydrate_nested_file_partial_ranges_are_unchanged() {
        // The innermost match arms, then the `wrap` definition alone.
        let ctx = hydrate_nested(&[(16, 17), (25, 25)]);
        assert_eq!(
            ctx.callee_signatures,
            vec![
                "fn other(m: Mode) -> bool { matches!(m, Mode::Fast) }",
                "fn helper(c: &Config) -> u32 { c.depth }",
                "fn wrap(x: u32) -> u32 { x }",
            ]
        );
        assert_eq!(
            ctx.type_definitions,
            vec!["enum Mode { Fast, Slow }", "struct Config { depth: u32 }"]
        );
        assert!(ctx.import_targets.is_empty(), "{:?}", ctx.import_targets);
        assert_eq!(ctx.callers, vec!["process", "twice"]);
        assert_eq!(
            function_spans(&parse(NESTED_RUST, Language::Rust).unwrap(), Language::Rust),
            vec![(7, 7), (8, 8), (10, 23), (25, 25), (27, 27), (28, 28)]
        );
    }
}

#[cfg(test)]
mod cross_file_tests {
    use super::*;
    use crate::parser::{Language, parse};
    use std::path::Path;
    use tempfile::TempDir;

    fn write(root: &Path, rel: &str, text: &str) -> std::path::PathBuf {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// `src/a.rs` (the reviewed file) calls `checked_total` and uses
    /// `Store`, both defined in `src/b.rs`; line 6 calls `far_away`.
    const A: &str = "\
fn report(s: &Store) -> u32 {
    checked_total(&s.items)
}

fn unrelated() {
    far_away();
}
";

    fn project() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/b.rs",
            "pub struct Store {\n    pub items: Vec<u32>,\n}\n\npub fn checked_total(xs: &[u32]) -> u32 {\n    xs.iter().sum()\n}\n",
        );
        write(dir.path(), "src/c.rs", "pub fn far_away() {}\n");
        let a = write(dir.path(), "src/a.rs", A);
        (dir, a)
    }

    fn traced(
        root: &Path,
        reviewing: &Path,
        ranges: &[(u32, u32)],
        skip: &dyn Fn(&Path) -> bool,
        budget: usize,
    ) -> HydrationContext {
        let source = std::fs::read_to_string(reviewing).unwrap();
        let tree = parse(&source, Language::Rust).unwrap();
        let mut ctx = hydrate(&tree, &source, Language::Rust, ranges);
        trace_across_files(
            &mut ctx,
            &CrossFile {
                root,
                reviewing,
                skip,
                budget,
            },
        );
        ctx
    }

    #[test]
    fn a_call_and_a_type_defined_in_another_file_are_added_with_path_and_line() {
        let (dir, a) = project();
        let ctx = traced(dir.path(), &a, &[(1, 3)], &|_| false, 4096);
        assert_eq!(
            ctx.callee_signatures,
            ["[src/b.rs:5] pub fn checked_total(xs: &[u32]) -> u32"]
        );
        assert_eq!(
            ctx.type_definitions,
            ["[src/b.rs:1]\npub struct Store {\n    pub items: Vec<u32>,\n}"]
        );
    }

    #[test]
    fn only_names_in_the_changed_region_are_traced() {
        let (dir, a) = project();
        let ctx = traced(dir.path(), &a, &[(5, 7)], &|_| false, 4096);
        assert_eq!(ctx.callee_signatures, ["[src/c.rs:1] pub fn far_away()"]);
        assert!(
            ctx.type_definitions.is_empty(),
            "{:?}",
            ctx.type_definitions
        );
    }

    #[test]
    fn a_name_with_many_definitions_is_listed_not_expanded() {
        let (dir, a) = project();
        for i in 0..4 {
            write(
                dir.path(),
                &format!("m{i}/x.rs"),
                "pub fn far_away() -> u8 { 0 }\n",
            );
        }
        let ctx = traced(dir.path(), &a, &[(5, 7)], &|_| false, 4096);
        assert_eq!(
            ctx.callee_signatures,
            ["Defined in other files, not shown: far_away (5 definitions)"]
        );
    }

    #[test]
    fn the_budget_keeps_the_nearest_and_names_what_it_cut() {
        let (dir, _) = project();
        // Called first, but further from src/a2.rs than src/b.rs is.
        write(
            dir.path(),
            "lib/deep/d.rs",
            "pub fn helper_far(x: u32) -> u32 {\n    x\n}\n",
        );
        write(
            dir.path(),
            "src/a2.rs",
            "fn go() {\n    helper_far(1);\n    checked_total(&[]);\n}\n",
        );
        let reviewing = dir.path().join("src/a2.rs");
        let ctx = traced(dir.path(), &reviewing, &[(1, 4)], &|_| false, 60);
        assert_eq!(
            ctx.callee_signatures,
            [
                "[src/b.rs:5] pub fn checked_total(xs: &[u32]) -> u32",
                "Defined in other files, not shown: helper_far (over the byte budget)"
            ]
        );
    }

    #[test]
    fn a_long_type_is_given_by_its_signature_only() {
        let (dir, a) = project();
        let fields: String = (0..40).map(|i| format!("    pub f{i}: u32,\n")).collect();
        write(
            dir.path(),
            "src/b.rs",
            &format!("pub struct Store {{\n{fields}}}\n"),
        );
        let ctx = traced(dir.path(), &a, &[(1, 3)], &|_| false, 4096);
        assert_eq!(ctx.type_definitions, ["[src/b.rs:1]\npub struct Store"]);
    }

    /// A definition must fit how the name was called: a method call is not
    /// a free function elsewhere, `Type::f` is `Type`'s member, `module::f`
    /// lives in that module's file.
    #[test]
    fn a_definition_must_fit_the_shape_of_the_call() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/hunk.rs",
            "pub struct Hunk;\nimpl Hunk {\n    pub fn open(n: u8) -> Self {\n        Hunk\n    }\n}\n",
        );
        write(
            dir.path(),
            "src/store.rs",
            "pub struct Store;\nimpl Store {\n    pub fn new() -> Self {\n        Store\n    }\n}\n",
        );
        write(
            dir.path(),
            "src/helpers.rs",
            "pub fn ok(x: u8) -> u8 {\n    x\n}\npub fn parse(t: &str) -> u8 {\n    0\n}\n",
        );
        write(
            dir.path(),
            "src/diff.rs",
            "pub fn parse(t: &str) -> u32 {\n    1\n}\n",
        );
        let a = write(
            dir.path(),
            "src/a.rs",
            "fn go(r: Result<u8, ()>) {\n    let _ = File::open(\"x\");\n    let _ = r.ok();\n    let _ = Store::new();\n    let _ = diff::parse(\"\");\n}\n",
        );
        let ctx = traced(dir.path(), &a, &[(1, 6)], &|_| false, 4096);
        assert_eq!(
            ctx.callee_signatures,
            [
                "[src/store.rs:3] pub fn new() -> Self",
                "[src/diff.rs:1] pub fn parse(t: &str) -> u32",
            ]
        );
    }

    /// A Rust file's calls are answered from Rust files only.
    #[test]
    fn only_files_in_the_reviewed_files_language_are_searched() {
        let (dir, a) = project();
        std::fs::remove_file(dir.path().join("src/c.rs")).unwrap();
        write(dir.path(), "src/c.py", "def far_away():\n    pass\n");
        let ctx = traced(dir.path(), &a, &[(5, 7)], &|_| false, 4096);
        assert!(
            ctx.callee_signatures.is_empty(),
            "{:?}",
            ctx.callee_signatures
        );
    }

    /// Review round 1 on #932: a turbofish call, a function inside a named
    /// module, and an upper-case extension are all traced; a `helpers`
    /// directory's submodule is not the `helpers` module.
    #[test]
    fn turbofish_module_members_and_extension_case() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/sum.rs",
            "pub fn checked_total(xs: &[u32]) -> u32 {\n    0\n}\n",
        );
        write(
            dir.path(),
            "src/api.rs",
            "pub mod inner {\n    pub fn check(x: u8) -> bool {\n        true\n    }\n}\n",
        );
        write(
            dir.path(),
            "src/helpers/sub.rs",
            "pub fn parse(t: &str) -> u8 {\n    0\n}\n",
        );
        let a = write(
            dir.path(),
            "src/A.RS",
            "fn go() {\n    let _ = checked_total::<u32>(&[]);\n    let _ = api::inner::check(1);\n    let _ = helpers::parse(\"\");\n}\n",
        );
        let ctx = traced(dir.path(), &a, &[(1, 5)], &|_| false, 4096);
        assert_eq!(
            ctx.callee_signatures,
            [
                "[src/sum.rs:1] pub fn checked_total(xs: &[u32]) -> u32",
                "[src/api.rs:2] pub fn check(x: u8) -> bool",
            ]
        );
    }

    /// Past the name cap, types are still looked up and the rest are named.
    #[test]
    fn many_calls_do_not_crowd_out_types_and_the_cut_is_named() {
        let (dir, _) = project();
        let calls: String = (0..45).map(|i| format!("    nothing_{i}();\n")).collect();
        let a = write(
            dir.path(),
            "src/a3.rs",
            &format!("fn go(s: &Store) {{\n{calls}}}\n"),
        );
        let ctx = traced(dir.path(), &a, &[(1, 47)], &|_| false, 4096);
        assert_eq!(
            ctx.type_definitions,
            ["[src/b.rs:1]\npub struct Store {\n    pub items: Vec<u32>,\n}"]
        );
        let last = ctx.callee_signatures.last().expect("a closing line");
        assert!(
            last.contains("nothing_44 (not looked up: over 40 names)"),
            "{last}"
        );
    }

    /// A trait and a `type` alias are types too (quorum's third review of #932).
    #[test]
    fn traits_and_type_aliases_are_traced() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/k.rs",
            "pub trait Sink {\n    fn put(&self);\n}\npub type Ids = Vec<u32>;\n",
        );
        let a = write(dir.path(), "src/a.rs", "fn go(s: &dyn Sink, i: Ids) {}\n");
        let ctx = traced(dir.path(), &a, &[(1, 1)], &|_| false, 4096);
        assert_eq!(
            ctx.type_definitions,
            [
                "[src/k.rs:1]\npub trait Sink {\n    fn put(&self);\n}",
                "[src/k.rs:4]\npub type Ids = Vec<u32>;"
            ]
        );
    }

    /// A known limit of name-only lookup, suggested on #917: two methods
    /// named `run` in different modules, and the call goes to the farther
    /// one through a type alias. The callee is `Engine::run`,
    /// `src/far/engine.rs` line 3: `Job` is an alias of `Engine`. Seeing
    /// that takes type resolution, which the lookup does not do.
    ///
    /// Today `job.run()` returns both methods, the nearest first, so the
    /// first answer is the wrong one; `Job::run(job)` returns neither,
    /// since no definition's parent is named `Job`. This pins that; if
    /// aliases are ever followed, both should return the `TRUE_CALLEE` only.
    #[test]
    fn known_limit_a_call_through_a_type_alias_finds_the_nearer_method_first() {
        const TRUE_CALLEE: &str = "[src/far/engine.rs:3] pub fn run(&self) -> u8";
        const NEARER: &str = "[src/app/worker.rs:3] pub fn run(&self) -> u8";
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/far/engine.rs",
            "pub struct Engine;\nimpl Engine {\n    pub fn run(&self) -> u8 {\n        1\n    }\n}\n",
        );
        write(
            dir.path(),
            "src/app/worker.rs",
            "pub struct Worker;\nimpl Worker {\n    pub fn run(&self) -> u8 {\n        2\n    }\n}\n",
        );
        write(
            dir.path(),
            "src/jobs.rs",
            "pub type Job = crate::far::engine::Engine;\n",
        );
        let a = write(
            dir.path(),
            "src/app/main.rs",
            "use crate::jobs::Job;\n\nfn method(job: &Job) -> u8 {\n    job.run()\n}\n\nfn path(job: &Job) -> u8 {\n    Job::run(job)\n}\n",
        );
        let method = traced(dir.path(), &a, &[(3, 5)], &|_| false, 4096);
        assert_eq!(method.callee_signatures, [NEARER, TRUE_CALLEE]);
        let path = traced(dir.path(), &a, &[(7, 9)], &|_| false, 4096);
        assert!(
            path.callee_signatures.is_empty(),
            "{:?}",
            path.callee_signatures
        );
    }

    /// Review round 2 on #932: a local `parse` does not hide `diff::parse`,
    /// a type parameter is not looked up, a qualifier this file defines is
    /// this file's, and the closing line is capped.
    #[test]
    fn local_collisions_type_parameters_and_a_capped_closing_line() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/diff.rs",
            "pub fn parse(t: &str) -> u32 {\n    1\n}\n",
        );
        write(dir.path(), "src/t.rs", "pub struct T {\n    x: u8,\n}\n");
        write(
            dir.path(),
            "src/own.rs",
            "pub struct Own;\nimpl Own {\n    pub fn make() -> u8 {\n        0\n    }\n}\n",
        );
        let crowd: String = (0..20).map(|i| format!("    crowded_{i}();\n")).collect();
        for i in 0..20 {
            for d in 0..4 {
                write(
                    dir.path(),
                    &format!("m{d}/c{i}.rs"),
                    &format!("pub fn crowded_{i}() {{}}\n"),
                );
            }
        }
        let a = write(
            dir.path(),
            "src/a.rs",
            &format!(
                "struct Own;\nimpl Own {{\n    fn make() -> Own {{\n        Own\n    }}\n}}\n\
                 fn parse() {{}}\n\
                 fn go<T: Clone>(x: T) -> T {{\n    parse();\n    let _ = diff::parse(\"\");\n    let _ = Own::make();\n{crowd}    x\n}}\n"
            ),
        );
        let ctx = traced(dir.path(), &a, &[(8, 33)], &|_| false, 4096);
        assert_eq!(
            ctx.type_definitions,
            ["struct Own;"],
            "T is the signature's own"
        );
        assert!(
            ctx.callee_signatures
                .iter()
                .any(|s| s == "[src/diff.rs:1] pub fn parse(t: &str) -> u32"),
            "{:?}",
            ctx.callee_signatures
        );
        assert!(
            !ctx.callee_signatures.iter().any(|s| s.contains("own.rs")),
            "{:?}",
            ctx.callee_signatures
        );
        let last = ctx.callee_signatures.last().unwrap();
        assert!(last.ends_with(", and 8 more"), "{last}");
    }

    /// The trust boundary (#891): a file the caller says to skip is never
    /// read, so its code cannot reach the prompt of another file.
    #[test]
    fn a_skipped_file_contributes_nothing() {
        let (dir, a) = project();
        let asked = std::sync::Mutex::new(Vec::new());
        let skip = |p: &Path| {
            asked.lock().unwrap().push(p.to_path_buf());
            p.ends_with("src/b.rs")
        };
        let ctx = traced(dir.path(), &a, &[(1, 3)], &skip, 4096);
        assert!(
            ctx.callee_signatures.is_empty(),
            "{:?}",
            ctx.callee_signatures
        );
        assert!(
            ctx.type_definitions.is_empty(),
            "{:?}",
            ctx.type_definitions
        );
        assert!(
            asked
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with("src/b.rs"))
        );
    }
}

/// [`related_files`] (#928): which changed files a review is shown.
#[cfg(test)]
mod related_files_tests {
    use super::*;
    use std::path::Path;

    /// The related pairs of `files` (path, source), by path.
    fn pairs(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let sources: Vec<SourceFile<'_>> = files
            .iter()
            .map(|(p, s)| SourceFile {
                path: Path::new(p),
                source: s,
                removed: "",
            })
            .collect();
        let related = related_files(&sources);
        let mut out = Vec::new();
        for (i, set) in related.iter().enumerate() {
            for &j in set {
                assert!(related[j].contains(&i), "the relation goes both ways");
                if i < j {
                    out.push((files[i].0.to_owned(), files[j].0.to_owned()));
                }
            }
        }
        out
    }

    fn pair(a: &str, b: &str) -> Vec<(String, String)> {
        vec![(a.to_owned(), b.to_owned())]
    }

    const OTHER: (&str, &str) = ("src/z.rs", "pub fn unrelated() {}\n");

    #[test]
    fn a_call_relates_the_caller_and_the_callees_file() {
        let a = ("src/a.rs", "fn go() {\n    checked_total(1);\n}\n");
        let b = (
            "src/b.rs",
            "pub fn checked_total(x: u32) -> u32 {\n    x\n}\n",
        );
        assert_eq!(pairs(&[a, b, OTHER]), pair("src/a.rs", "src/b.rs"));
        assert_eq!(pairs(&[b, a, OTHER]), pair("src/b.rs", "src/a.rs"));
    }

    #[test]
    fn a_type_use_relates_the_files() {
        let a = ("src/a.rs", "fn go(s: &Store) {}\n");
        let b = ("src/b.rs", "pub struct Store;\n");
        assert_eq!(pairs(&[a, b, OTHER]), pair("src/a.rs", "src/b.rs"));
    }

    /// An import relates files when it names the other file's module, or
    /// something defined there, even if neither is a call or a type.
    #[test]
    fn an_import_relates_the_files_in_each_language() {
        for (a, b) in [
            // The module, whose constant is all that is used.
            (
                (
                    "src/a.rs",
                    "use crate::limits;\nfn go() -> u32 { limits::MAX }\n",
                ),
                ("src/limits.rs", "pub const MAX: u32 = 1;\n"),
            ),
            // A name re-exported elsewhere: the path does not say `limits`.
            (
                ("src/a.rs", "use crate::MAX;\nfn go() -> u32 { MAX }\n"),
                ("src/limits.rs", "pub const MAX: u32 = 1;\n"),
            ),
            (
                ("pkg/a.py", "from pkg.limits import MAX\n\nprint(MAX)\n"),
                ("pkg/limits.py", "MAX = 1\n"),
            ),
            (
                (
                    "src/a.ts",
                    "import { MAX } from './my-limits';\nconst x = MAX;\n",
                ),
                ("src/my-limits.ts", "export const MAX = 1;\n"),
            ),
            (
                (
                    "src/a.rs",
                    "use crate::limits::*;\nfn go() -> u32 { MAX }\n",
                ),
                ("src/limits.rs", "pub const MAX: u32 = 1;\n"),
            ),
            // A default import binds a name of its own.
            (
                (
                    "src/a.ts",
                    "import svc from './user.service';\nconst x = svc;\n",
                ),
                ("src/user.service.ts", "export default {};\n"),
            ),
            (
                (
                    "cmd/a.go",
                    "package main\n\nimport \"example.com/x/limits\"\n\nvar X = limits.Max\n",
                ),
                ("limits/values.go", "package limits\n\nconst Max = 1\n"),
            ),
        ] {
            assert_eq!(pairs(&[a, b]), pair(a.0, b.0));
        }
    }

    /// Extensions the review itself does not parse still belong to a language
    /// family, so their calls count too (CodeRabbit on #935).
    #[test]
    fn a_call_relates_files_of_every_extension_in_the_family() {
        let ts = "export function go() {\n  checkedTotal(1);\n}\n";
        let b = (
            "src/b.ts",
            "export function checkedTotal(x: number) {\n  return x;\n}\n",
        );
        for a in ["src/a.mts", "src/a.cts"] {
            assert_eq!(pairs(&[(a, ts), b]), pair(a, "src/b.ts"));
        }
        let py = ("a.pyi", "x: int = checked_total(1)\n");
        let def = ("b.py", "def checked_total(x):\n    return x\n");
        assert_eq!(pairs(&[py, def]), pair("a.pyi", "b.py"));
    }

    /// `use std::path::Path` does not import a changed `src/path.rs`.
    #[test]
    fn a_standard_library_import_relates_nothing() {
        let a = ("src/a.rs", "use std::path::Path;\nfn go(p: &u8) {}\n");
        let b = ("src/path.rs", "pub fn join() {}\n");
        assert_eq!(pairs(&[a, b]), []);
        // Nor a changed file's own `Path`, by the name it brings in.
        let b = ("src/route.rs", "pub struct Path;\n");
        assert_eq!(pairs(&[a, b]), []);
        // Nor by using it, as a type or to call through (CodeRabbit on #935).
        let body = "pub struct Path;\nimpl Path {\n    pub fn new() {}\n}\n";
        for source in [
            "use std::path::Path;\nfn go(p: &Path) {}\n",
            "use std::path::Path;\nfn go() {\n    Path::new();\n}\n",
        ] {
            assert_eq!(
                pairs(&[("src/a.rs", source), ("src/route.rs", body)]),
                [],
                "{source}"
            );
        }
        // A name the file takes from its own crate still relates.
        let a = ("src/a.rs", "use crate::route::Path;\nfn go(p: &Path) {}\n");
        assert_eq!(
            pairs(&[a, ("src/route.rs", body)]),
            pair("src/a.rs", "src/route.rs")
        );
    }

    /// The rules `trace_across_files` matches by: the definition must fit
    /// the call's shape, and the languages must agree.
    #[test]
    fn a_shared_name_of_another_shape_or_language_relates_nothing() {
        let a = ("src/a.rs", "fn go(r: R) {\n    r.total();\n}\n");
        let free = ("src/b.rs", "pub fn total() {}\n");
        assert_eq!(pairs(&[a, free]), []);
        let call = ("src/a.rs", "fn go() {\n    total();\n}\n");
        let python = ("b.py", "def total():\n    pass\n");
        assert_eq!(pairs(&[call, python]), []);
    }

    /// A name defined in more than three of the files names none of them.
    #[test]
    fn a_name_many_files_define_relates_nothing() {
        let a = ("src/a.rs", "fn go(r: R) {\n    r.run();\n}\n");
        let body = "pub struct S;\nimpl S {\n    pub fn run(&self) {}\n}\n";
        let three = [
            a,
            ("src/b.rs", body),
            ("src/c.rs", body),
            ("src/d.rs", body),
        ];
        let from_a = |p: Vec<(String, String)>| p.iter().filter(|(x, _)| x == "src/a.rs").count();
        assert_eq!(from_a(pairs(&three)), 3);
        let mut four = three.to_vec();
        four.push(("src/e.rs", body));
        assert_eq!(from_a(pairs(&four)), 0);

        // Files count, not definitions: four in one file name that file.
        let one = "impl A { fn run(&self) {} }\n".repeat(4);
        assert_eq!(
            pairs(&[a, ("src/b.rs", &one)]),
            pair("src/a.rs", "src/b.rs")
        );
    }

    /// A Go import names a package, so all of its files, however many.
    #[test]
    fn a_go_import_relates_every_file_of_the_package() {
        let mut files = vec![(
            "cmd/a.go",
            "package main\n\nimport \"x/limits\"\n\nvar X = limits.Max\n",
        )];
        for f in ["limits/a.go", "limits/b.go", "limits/c.go", "limits/d.go"] {
            files.push((f, "package limits\n"));
        }
        assert_eq!(pairs(&files).len(), 4);
    }

    /// A rename that keeps the body removes only the signature.
    #[test]
    fn a_call_of_a_function_whose_signature_was_removed_relates_the_files() {
        for (ext, removed, call) in [
            (
                "rs",
                "pub fn old_total(x: u32) -> u32 {",
                "fn go() {\n    old_total(1);\n}\n",
            ),
            (
                "rs",
                "    pub fn old_total(&self) -> u32 {",
                "fn go(s: S) {\n    s.old_total();\n}\n",
            ),
            (
                "rs",
                "pub fn old_total(\n    x: u32,\n) -> u32 {",
                "fn go() {\n    old_total(1);\n}\n",
            ),
            // Only its first line: the new name keeps the parameters.
            (
                "rs",
                "pub fn old_total(",
                "fn go() {\n    old_total(1);\n}\n",
            ),
            (
                "rs",
                "pub fn old_total(x: (u32, u32),",
                "fn go() {\n    old_total(1);\n}\n",
            ),
            ("py", "def old_total(x):", "old_total(1)\n"),
            ("py", "def old_total(", "old_total(1)\n"),
            (
                "ts",
                "export function old_total(x: number) {",
                "old_total(1);\n",
            ),
            ("ts", "export function old_total(", "old_total(1);\n"),
            ("ts", "export function old_total({", "old_total({});\n"),
            ("py", "def old_total(x={", "old_total(1)\n"),
            (
                "go",
                "func old_total(",
                "package a\n\nfunc run() {\n\told_total(1)\n}\n",
            ),
            (
                "go",
                "func old_total(x int) int {",
                "package a\n\nfunc run() {\n\told_total(1)\n}\n",
            ),
        ] {
            let (a, b) = (format!("src/a.{ext}"), format!("src/b.{ext}"));
            let files =
                [(&a, call, ""), (&b, "", removed)].map(|(path, source, removed)| SourceFile {
                    path: Path::new(path),
                    source,
                    removed,
                });
            assert!(related_files(&files)[0].contains(&1), "{removed}");
        }
    }

    /// A removed line alone does not say it was inside a function; its
    /// indentation does.
    #[test]
    fn a_removed_local_variable_is_no_definition() {
        let user = "import { r } from \"./elsewhere\";\nr();\n";
        for (removed, related) in [
            ("    const r = old_total(", false),
            ("    const r = old_total({", false),
            ("export const r = old_total(", true),
            // Whole as removed: it may be inside a module.
            ("    export const r = 1;", true),
        ] {
            let files = [
                ("src/a.ts", "export const q = 1;\n", removed),
                ("src/b.ts", user, ""),
            ]
            .map(|(p, source, removed)| SourceFile {
                path: Path::new(p),
                source,
                removed,
            });
            assert_eq!(related_files(&files)[0].contains(&1), related, "{removed}");
        }
    }

    /// Only the last part of a Go import path names the package, before a
    /// version suffix.
    #[test]
    fn a_go_import_relates_only_the_package_it_names() {
        for import in ["example.com/team/limits", "example.com/team/limits/v2"] {
            let source = format!("package main\n\nimport \"{import}\"\n\nvar X = limits.Max\n");
            let a = ("cmd/a.go", source.as_str());
            let named = ("limits/a.go", "package limits\n");
            let other = ("team/b.go", "package team\n");
            assert_eq!(pairs(&[a, named, other]), pair("cmd/a.go", "limits/a.go"));
            // Kept in a directory of its own, a version has the same name.
            let named = ("limits/v2/a.go", "package limits\n");
            assert_eq!(
                pairs(&[a, named, other]),
                pair("cmd/a.go", "limits/v2/a.go")
            );
        }
    }

    /// An import under another name still names what it imports.
    #[test]
    fn an_aliased_import_relates_the_file_defining_the_original_name() {
        let def = ("src/limits.rs", "pub const MAX: u32 = 1;\n");
        for import in [
            "use crate::MAX as LIMIT;",
            "use crate::{MIN, MAX as LIMIT};",
        ] {
            let source = format!("{import}\nfn go() -> u32 {{ LIMIT }}\n");
            assert_eq!(
                pairs(&[("src/a.rs", &source), def]),
                pair("src/a.rs", "src/limits.rs"),
                "{import}"
            );
        }
        let a = (
            "src/a.ts",
            "import { MAX as LIMIT } from './index';\nconst x = LIMIT;\n",
        );
        let def = ("src/limits.ts", "export const MAX = 1;\n");
        assert_eq!(pairs(&[a, def]), pair("src/a.ts", "src/limits.ts"));
    }

    /// A call of a function the change removed relates to the file that had
    /// it, a method's too, though its `impl` is not among the lines.
    #[test]
    fn a_call_of_a_removed_function_relates_the_files() {
        let removed = "pub fn old_total() {\n}\n    pub fn old_method(&self) {\n    }\n";
        for call in [
            "crate::b::old_total()",
            "s.old_method()",
            "Store::old_method(&s)",
        ] {
            let source = format!("fn go(s: S) {{\n    {call};\n}}\n");
            let a = SourceFile {
                path: Path::new("src/a.rs"),
                source: &source,
                removed: "",
            };
            let b = |removed| SourceFile {
                path: Path::new("src/b.rs"),
                source: "pub struct Other;\n",
                removed,
            };
            assert!(related_files(&[a, b(removed)])[0].contains(&1), "{call}");
            let a = SourceFile {
                path: Path::new("src/a.rs"),
                source: &source,
                removed: "",
            };
            assert!(related_files(&[a, b("")])[0].is_empty(), "{call}");
        }
    }
}
