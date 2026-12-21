//! Definitions by name, from the outlines `ast-grep-outline` extracts (#917).
//!
//! The library half of `--deep`'s `find_definition` tool, kept free of tool
//! concerns (paths shown, budgets, notes) so cross-file call tracing (#927)
//! can use it too.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ast_grep_config::GlobalRules;
use ast_grep_language::{LanguageExt, SupportLang};
use ast_grep_outline::DEFAULT_OUTLINE_RULES;
use ast_grep_outline::combined_extractor::CombinedExtractors;
use ast_grep_outline::extractor::parse_outline_rules;
use ast_grep_outline::model::OutlineEntry;

/// One definition: a function, method, type, field, enum variant...
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// The file, relative to the root searched.
    pub path: PathBuf,
    /// The outline's symbol type, camelCase: `function`, `method`, `field`,
    /// `struct`, `enumMember`, ...
    pub kind: String,
    pub name: String,
    /// For a member, the item it belongs to (`Store` for `Store::total`).
    pub parent: Option<String>,
    /// The declaration's source-like signature, as the outline rule gives it.
    pub signature: String,
    /// 1-based, inclusive.
    pub start_line: usize,
    pub end_line: usize,
    /// The whole lines `start_line..=end_line`, without the final newline.
    pub body: String,
}

/// What [`find_definitions`] looks at, and how much it returns.
pub struct Lookup<'a> {
    /// The file under review: results nearest it in the tree come first.
    pub reviewing: Option<&'a Path>,
    /// Definitions returned at most.
    pub max_results: usize,
    /// Larger files are not read, and are listed in [`Found::too_large`].
    pub max_file_bytes: u64,
    /// Asked about each file before it is read; `true` leaves it out, and
    /// it is listed in [`Found::skipped`].
    pub skip: &'a dyn Fn(&Path) -> bool,
}

/// What [`find_definitions`] found. Paths are relative to the root.
#[derive(Debug, Default)]
pub struct Found {
    /// At most `max_results`, nearest first.
    pub definitions: Vec<Definition>,
    /// Every definition found, before the cap.
    pub total: usize,
    /// Files that contain the name in a language with no outline here.
    pub without_outline: Vec<PathBuf>,
    pub too_large: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    /// Files and directories that could not be read (permissions, not
    /// UTF-8): not searched, and said so rather than dropped.
    pub unreadable: Vec<PathBuf>,
}

/// The languages quorum compiles a grammar for that have outline rules.
/// The crate's default stream also has Kotlin, Java, Swift and others,
/// whose grammars this build does not carry: loading the whole stream fails
/// with `Kotlin is not supported!`, so it is split per document and only
/// these are kept.
const OUTLINED: &[(&str, SupportLang)] = &[
    ("Rust", SupportLang::Rust),
    ("TypeScript", SupportLang::TypeScript),
    ("Tsx", SupportLang::Tsx),
    ("JavaScript", SupportLang::JavaScript),
    ("Python", SupportLang::Python),
    ("Go", SupportLang::Go),
];

/// The outline language of a file, by extension.
fn language_of(path: &Path) -> Option<SupportLang> {
    let ext = path.extension()?.to_str()?;
    Some(match ext {
        "rs" => SupportLang::Rust,
        "ts" | "mts" | "cts" => SupportLang::TypeScript,
        "tsx" => SupportLang::Tsx,
        "js" | "jsx" | "mjs" | "cjs" => SupportLang::JavaScript,
        "py" | "pyi" => SupportLang::Python,
        "go" => SupportLang::Go,
        _ => return None,
    })
}

/// The documents of the crate's default rules written for `language`.
fn default_rules_for(language: &str) -> String {
    DEFAULT_OUTLINE_RULES
        .split("\n---\n")
        .filter(|doc| {
            doc.lines()
                .any(|line| line.strip_prefix("language:").map(str::trim) == Some(language))
        })
        .collect::<Vec<_>>()
        .join("\n---\n")
}

type Extractors = Vec<(SupportLang, CombinedExtractors<SupportLang>)>;

/// One extractor set per language: node kind ids differ between grammars,
/// so languages cannot share one. Built once; a bundled rule that does not
/// load is a bug in this build, not in the user's input.
fn extractors() -> &'static Extractors {
    static EXTRACTORS: OnceLock<Extractors> = OnceLock::new();
    EXTRACTORS.get_or_init(|| {
        let globals = GlobalRules::default();
        OUTLINED
            .iter()
            .map(|(name, lang)| {
                let rules = parse_outline_rules::<SupportLang>(&default_rules_for(name))
                    .unwrap_or_else(|e| panic!("bundled {name} outline rules do not parse: {e}"));
                let combined = CombinedExtractors::try_from(rules, &globals)
                    .unwrap_or_else(|e| panic!("bundled {name} outline rules do not load: {e}"));
                (*lang, combined)
            })
            .collect()
    })
}

/// The definitions in one file, imports and re-exports left out. `None`
/// when the file's language has no outline rules here.
pub fn outline_file(path: &Path, source: &str) -> Option<Vec<Definition>> {
    outline_named(path, source, |_| true)
}

/// [`outline_file`], keeping only the definitions whose name `keep`
/// accepts. A body is copied only for those (PR #929: a long one-line file
/// copied the whole file once per symbol).
pub(crate) fn outline_named(
    path: &Path,
    source: &str,
    keep: impl Fn(&str) -> bool,
) -> Option<Vec<Definition>> {
    let lang = language_of(path)?;
    let (_, combined) = extractors().iter().find(|(l, _)| *l == lang)?;
    let tree = lang.ast_grep(source);
    let mut out = Vec::new();
    for item in combined.extract(tree.root()) {
        if item.is_import {
            continue;
        }
        if keep(&item.entry.name) {
            out.push(definition(path, source, &item.entry, None));
        }
        for member in &item.members {
            if keep(&member.entry.name) {
                out.push(definition(
                    path,
                    source,
                    &member.entry,
                    Some(&item.entry.name),
                ));
            }
        }
    }
    Some(out)
}

fn definition(
    path: &Path,
    source: &str,
    entry: &OutlineEntry<'_>,
    parent: Option<&str>,
) -> Definition {
    // A unit variant serializes to its camelCase name; nothing else happens.
    let kind = serde_json::to_value(entry.symbol_type)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .expect("a SymbolType serializes to a string");
    Definition {
        path: path.to_path_buf(),
        kind,
        name: entry.name.to_string(),
        parent: parent.map(str::to_string),
        signature: entry.signature.to_string(),
        start_line: entry.range.start.line + 1,
        end_line: entry.range.end.line + 1,
        body: whole_lines(source, entry.range.byte_offset.clone()).to_string(),
    }
}

/// The lines `range` touches, whole: from the start of its first line to the
/// end of its last, without the final newline.
fn whole_lines(source: &str, range: std::ops::Range<usize>) -> &str {
    let start = source[..range.start.min(source.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let end = source[range.end.min(source.len())..]
        .find('\n')
        .map_or(source.len(), |i| range.end + i);
    &source[start..end]
}

/// The definitions of `name` under `root` (a directory, or one file),
/// nearest to `lookup.reviewing` first, at most `lookup.max_results` of
/// them; [`Found::total`] counts them all. Only files that contain `name`
/// are parsed.
pub fn find_definitions(root: &Path, name: &str, lookup: &Lookup<'_>) -> Found {
    find_definitions_of(root, &[name], lookup, &|_| true)
        .pop()
        .expect("one Found per name")
}

/// [`find_definitions`] for several names in one walk of `root` (#927:
/// cross-file context asks for dozens per file, and a walk per name read
/// the whole tree each time). One [`Found`] per name, in order; each
/// counts and returns only the definitions `keep` accepts. The file lists
/// (`skipped`, `too_large`, ...) are the walk's, the same in each.
pub fn find_definitions_of(
    root: &Path,
    names: &[&str],
    lookup: &Lookup<'_>,
    keep: &dyn Fn(&Definition) -> bool,
) -> Vec<Found> {
    // Distances on whole paths, so a search narrowed to a subtree the
    // reviewed file is not in still ranks from it.
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let base = canonical(root);
    let base = if base.is_file() {
        base.parent().map(Path::to_path_buf).unwrap_or(base)
    } else {
        base
    };
    let reviewing = lookup.reviewing.map(canonical);
    let rank = |all: &mut Vec<Definition>| {
        all.sort_by(|a, b| {
            let near = |d: &Definition| {
                reviewing
                    .as_deref()
                    .map_or(0, |r| tree_distance(r, &base.join(&d.path)))
            };
            near(a)
                .cmp(&near(b))
                .then_with(|| a.path.cmp(&b.path))
                .then(a.start_line.cmp(&b.start_line))
        });
    };
    let mut files = Found::default();
    let mut all: Vec<Vec<Definition>> = vec![Vec::new(); names.len()];
    // Definitions ranked out while the walk ran (PR #929): only the best
    // `max_results` keep their bodies past each prune.
    let mut dropped = vec![0; names.len()];
    let mut unreadable_dirs = Vec::new();
    walk(root, root, &mut unreadable_dirs, &mut |abs, rel| {
        if (lookup.skip)(abs) {
            files.skipped.push(rel.to_path_buf());
            return;
        }
        let Ok(meta) = std::fs::metadata(abs) else {
            files.unreadable.push(rel.to_path_buf());
            return;
        };
        if meta.len() > lookup.max_file_bytes {
            files.too_large.push(rel.to_path_buf());
            return;
        }
        let Ok(source) = std::fs::read_to_string(abs) else {
            files.unreadable.push(rel.to_path_buf());
            return;
        };
        let present: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| source.contains(n))
            .collect();
        if present.is_empty() {
            return;
        }
        match outline_named(rel, &source, |n| present.contains(&n)) {
            Some(defs) => {
                for def in defs.into_iter().filter(|d| keep(d)) {
                    let Some(i) = names.iter().position(|n| *n == def.name) else {
                        continue;
                    };
                    all[i].push(def);
                    if all[i].len() > 2 * lookup.max_results.max(1) {
                        rank(&mut all[i]);
                        dropped[i] += all[i].len() - lookup.max_results;
                        all[i].truncate(lookup.max_results);
                    }
                }
            }
            None => files.without_outline.push(rel.to_path_buf()),
        }
    });
    files.unreadable.extend(unreadable_dirs);
    all.into_iter()
        .zip(dropped)
        .map(|(mut defs, dropped)| {
            rank(&mut defs);
            let total = dropped + defs.len();
            defs.truncate(lookup.max_results);
            Found {
                definitions: defs,
                total,
                without_outline: files.without_outline.clone(),
                too_large: files.too_large.clone(),
                skipped: files.skipped.clone(),
                unreadable: files.unreadable.clone(),
            }
        })
        .collect()
}

/// Steps through the tree from file `a` to file `b`: up out of the
/// directories they do not share, then down.
pub fn tree_distance(a: &Path, b: &Path) -> usize {
    let (a, b): (Vec<_>, Vec<_>) = (a.components().collect(), b.components().collect());
    let shared = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    a.len() + b.len() - 2 * shared
}

/// Every regular file under `dir`, with its path from `root`, skipping what
/// the deep agent's `grep` skips: names starting with `.`, symlinks, and
/// the dependency and build directories in [`skipped_name`].
fn walk(
    root: &Path,
    dir: &Path,
    unreadable: &mut Vec<PathBuf>,
    visit: &mut dyn FnMut(&Path, &Path),
) {
    if dir == root && dir.is_file() {
        // A file as the root: that file alone, by its name.
        if let Some(name) = dir.file_name() {
            visit(dir, Path::new(name));
        }
        return;
    }
    let rel = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_path_buf();
    let Ok(entries) = std::fs::read_dir(dir) else {
        unreadable.push(rel(dir));
        return;
    };
    let mut kept = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => kept.push(entry),
            Err(_) => unreadable.push(rel(dir)),
        }
    }
    kept.sort_by_key(|e| e.file_name());
    for entry in kept {
        if skipped_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            unreadable.push(rel(&path));
            continue;
        };
        if kind.is_dir() {
            walk(root, &path, unreadable, visit);
        } else if kind.is_file() {
            visit(&path, &rel(&path));
        }
    }
}

/// A file or directory name the deep agent's search tools do not enter.
fn skipped_name(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target" | "__pycache__" | "venv")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn lookup() -> Lookup<'static> {
        Lookup {
            reviewing: None,
            max_results: 20,
            max_file_bytes: 1 << 20,
            skip: &|_| false,
        }
    }

    #[test]
    fn a_rust_method_is_found_with_its_parent_lines_and_body() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/store.rs",
            "pub struct Store {\n    items: Vec<u32>,\n}\n\nimpl Store {\n    pub fn total(&self) -> u32 {\n        self.items.iter().sum()\n    }\n}\n",
        );
        let found = find_definitions(dir.path(), "total", &lookup());
        assert_eq!(found.total, 1, "{found:?}");
        let d = &found.definitions[0];
        assert_eq!(d.path, PathBuf::from("src/store.rs"));
        assert_eq!(d.kind, "method");
        assert_eq!(d.parent.as_deref(), Some("Store"));
        assert_eq!((d.start_line, d.end_line), (6, 8));
        assert_eq!(
            d.body,
            "    pub fn total(&self) -> u32 {\n        self.items.iter().sum()\n    }"
        );
        assert!(
            d.signature.contains("fn total(&self) -> u32"),
            "{}",
            d.signature
        );
    }

    #[test]
    fn the_definition_nearest_the_reviewed_file_comes_first() {
        let dir = TempDir::new().unwrap();
        let f = "pub fn render() -> u32 {\n    1\n}\n";
        write(dir.path(), "a/render.rs", f);
        write(dir.path(), "web/ui/render.rs", f);
        write(dir.path(), "web/api/render.rs", f);
        write(dir.path(), "web/ui/page.rs", "fn page() { render(); }\n");
        let reviewing = dir.path().join("web/ui/page.rs");
        let found = find_definitions(
            dir.path(),
            "render",
            &Lookup {
                reviewing: Some(&reviewing),
                ..lookup()
            },
        );
        let order: Vec<_> = found.definitions.iter().map(|d| d.path.clone()).collect();
        assert_eq!(
            order,
            ["web/ui/render.rs", "web/api/render.rs", "a/render.rs"].map(PathBuf::from)
        );
    }

    #[test]
    fn results_past_the_cap_are_counted_not_returned() {
        let dir = TempDir::new().unwrap();
        for i in 0..5 {
            write(dir.path(), &format!("m{i}.py"), "def run():\n    pass\n");
        }
        let found = find_definitions(
            dir.path(),
            "run",
            &Lookup {
                max_results: 2,
                ..lookup()
            },
        );
        assert_eq!(found.definitions.len(), 2);
        assert_eq!(found.total, 5);
    }

    #[test]
    fn a_file_without_outline_rules_that_contains_the_name_is_reported() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "deploy.sh", "run_tasks() {\n  echo hi\n}\n");
        write(dir.path(), "notes.txt", "nothing here\n");
        let found = find_definitions(dir.path(), "run_tasks", &lookup());
        assert!(found.definitions.is_empty());
        assert_eq!(found.without_outline, [PathBuf::from("deploy.sh")]);
    }

    #[test]
    fn large_and_kept_files_are_not_read_and_are_reported() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "big.rs",
            &format!("fn hidden() {{}}\n{}", "// pad\n".repeat(200)),
        );
        write(dir.path(), "secret/keys.rs", "fn hidden() {}\n");
        write(dir.path(), "ok.rs", "fn hidden() {}\n");
        let kept = |p: &Path| p.to_string_lossy().contains("secret");
        let found = find_definitions(
            dir.path(),
            "hidden",
            &Lookup {
                max_file_bytes: 100,
                skip: &kept,
                ..lookup()
            },
        );
        let paths: Vec<_> = found.definitions.iter().map(|d| d.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("ok.rs")]);
        assert_eq!(found.too_large, [PathBuf::from("big.rs")]);
        assert_eq!(found.skipped, [PathBuf::from("secret/keys.rs")]);
    }

    /// PR #929 (CodeRabbit): a file or directory that cannot be read is
    /// reported, not dropped without a word.
    #[test]
    fn a_file_or_directory_that_cannot_be_read_is_reported() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "ok.rs", "fn lost() {}\n");
        std::fs::write(dir.path().join("latin1.rs"), b"fn lost() {} // caf\xe9\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write(dir.path(), "locked/x.rs", "fn lost() {}\n");
            std::fs::set_permissions(
                dir.path().join("locked"),
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
        }
        // A privileged process (root in a container) reads mode 000 anyway.
        let locked_is_readable = std::fs::read_dir(dir.path().join("locked")).is_ok();
        let found = find_definitions(dir.path(), "lost", &lookup());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join("locked"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let paths: Vec<_> = found.definitions.iter().map(|d| d.path.clone()).collect();
        let mut unreadable = found.unreadable.clone();
        unreadable.sort();
        if locked_is_readable {
            assert_eq!(paths, ["locked/x.rs", "ok.rs"].map(PathBuf::from));
            assert_eq!(unreadable, [PathBuf::from("latin1.rs")]);
        } else {
            assert_eq!(paths, [PathBuf::from("ok.rs")]);
            #[cfg(unix)]
            assert_eq!(
                unreadable,
                [PathBuf::from("latin1.rs"), PathBuf::from("locked")]
            );
        }
    }

    /// PR #929 (quorum): bodies are kept only for the best results while
    /// the walk runs; the nearest is kept wherever the walk finds it.
    #[test]
    fn the_nearest_definition_survives_the_cap_when_found_mid_walk() {
        let dir = TempDir::new().unwrap();
        // Walk order: a0, a1, m (the nearest), then z0..z4.
        for d in ["a0", "a1", "z0", "z1", "z2", "z3", "z4"] {
            write(dir.path(), &format!("{d}/far.py"), "def run():\n    pass\n");
        }
        write(dir.path(), "m/near.py", "def run():\n    pass\n");
        write(dir.path(), "m/page.py", "run()\n");
        let reviewing = dir.path().join("m/page.py");
        let found = find_definitions(
            dir.path(),
            "run",
            &Lookup {
                reviewing: Some(&reviewing),
                max_results: 1,
                ..lookup()
            },
        );
        let paths: Vec<_> = found.definitions.iter().map(|d| d.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("m/near.py")]);
        assert_eq!(found.total, 8);
    }

    /// PR #929 (CodeRabbit): a search narrowed to a subtree the reviewed
    /// file is not in still ranks by distance from it.
    #[test]
    fn a_narrowed_search_still_ranks_from_the_reviewed_file() {
        let dir = TempDir::new().unwrap();
        let f = "pub fn render() -> u32 {\n    1\n}\n";
        write(dir.path(), "src/core/a/deep/render.rs", f);
        write(dir.path(), "src/core/z.rs", f);
        write(dir.path(), "src/page.rs", "fn page() {}\n");
        let reviewing = dir.path().join("src/page.rs");
        let found = find_definitions(
            &dir.path().join("src/core"),
            "render",
            &Lookup {
                reviewing: Some(&reviewing),
                ..lookup()
            },
        );
        let order: Vec<_> = found.definitions.iter().map(|d| d.path.clone()).collect();
        assert_eq!(order, ["z.rs", "a/deep/render.rs"].map(PathBuf::from));
    }

    #[test]
    fn dot_dependency_build_directories_and_symlinks_are_not_searched() {
        let dir = TempDir::new().unwrap();
        for d in [".git", "node_modules", "target", "__pycache__", "venv"] {
            write(dir.path(), &format!("{d}/x.py"), "def lost():\n    pass\n");
        }
        write(dir.path(), "real/x.py", "def lost():\n    pass\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
        let found = find_definitions(dir.path(), "lost", &lookup());
        let paths: Vec<_> = found.definitions.iter().map(|d| d.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("real/x.py")]);
    }
}

#[cfg(test)]
mod language_tests {
    use super::*;
    use test_case::test_case;

    /// Each language outlined here finds a member (method or field) and a
    /// top-level definition by name, with its kind and parent.
    #[test_case(
        "a.ts",
        "export class Cart {\n  count: number = 0;\n  add(n: number): void {\n    this.count += n;\n  }\n}\n",
        "add",
        "method",
        Some("Cart"),
        3,
        5
    )]
    #[test_case(
        "a.ts",
        "export class Cart {\n  count: number = 0;\n}\n",
        "count",
        "field",
        Some("Cart"),
        2,
        2
    )]
    #[test_case(
        "a.tsx",
        "export function Badge(props: { n: number }) {\n  return <b>{props.n}</b>;\n}\n",
        "Badge",
        "function",
        None,
        1,
        3
    )]
    #[test_case(
        "a.js",
        "class Queue {\n  push(x) {\n    return x;\n  }\n}\n",
        "push",
        "method",
        Some("Queue"),
        2,
        4
    )]
    #[test_case(
        "a.mjs",
        "export function load(path) {\n  return path;\n}\n",
        "load",
        "function",
        None,
        1,
        3
    )]
    #[test_case(
        "a.py",
        "class Repo:\n    def save(self, row):\n        return row\n",
        "save",
        "method",
        Some("Repo"),
        2,
        3
    )]
    #[test_case(
        "a.py",
        "def parse(text):\n    return text\n",
        "parse",
        "function",
        None,
        1,
        2
    )]
    #[test_case(
        "a.go",
        "package a\n\ntype Server struct {\n\tPort int\n}\n\nfunc (s *Server) Start() error {\n\treturn nil\n}\n",
        "Start",
        "method",
        None,
        7,
        9
    )]
    #[test_case(
        "a.go",
        "package a\n\ntype Server struct {\n\tPort int\n}\n",
        "Port",
        "field",
        Some("Server"),
        4,
        4
    )]
    #[test_case(
        "a.rs",
        "pub enum Mode {\n    Fast,\n    Slow,\n}\n",
        "Slow",
        "enumMember",
        Some("Mode"),
        3,
        3
    )]
    #[test_case(
        "a.rs",
        "pub trait Store {\n    fn get(&self) -> u32;\n}\n",
        "get",
        "method",
        Some("Store"),
        2,
        2
    )]
    #[test_case(
        "a.rs",
        "mod tests {\n    fn helper() -> u32 {\n        1\n    }\n}\n",
        "helper",
        "function",
        Some("tests"),
        2,
        4
    )]
    fn each_outlined_language_finds_members_and_items(
        file: &str,
        source: &str,
        name: &str,
        kind: &str,
        parent: Option<&str>,
        start: usize,
        end: usize,
    ) {
        let defs = outline_file(Path::new(file), source).expect("language is outlined");
        let hits: Vec<_> = defs.iter().filter(|d| d.name == name).collect();
        assert_eq!(hits.len(), 1, "{file} {name}: {defs:#?}");
        let d = hits[0];
        assert_eq!(d.kind, kind, "{d:#?}");
        assert_eq!(d.parent.as_deref(), parent, "{d:#?}");
        assert_eq!((d.start_line, d.end_line), (start, end), "{d:#?}");
    }

    #[test_case("a.rs", "use crate::store::Store;\npub use crate::store::total;\n")]
    #[test_case(
        "a.ts",
        "import { Store } from './store';\nexport { total } from './store';\n"
    )]
    #[test_case("a.py", "from store import Store\nimport total\n")]
    fn imports_and_re_exports_are_not_definitions(file: &str, source: &str) {
        let defs = outline_file(Path::new(file), source).expect("language is outlined");
        assert!(
            defs.iter()
                .all(|d| d.name != "Store" && d.name != "total" && !d.name.contains("Store")),
            "{defs:#?}"
        );
    }

    #[test_case("a.rb")]
    #[test_case("a.sh")]
    #[test_case("a.yaml")]
    #[test_case("Makefile")]
    fn a_language_without_outline_rules_is_none(file: &str) {
        assert_eq!(outline_file(Path::new(file), "def x\nend\n"), None);
    }
}
