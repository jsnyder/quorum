//! Issue #784: no function under `src/` walks a tree-sitter tree by calling
//! itself.
//!
//! A walk that recurses once per nesting level overflows the stack on a
//! deeply nested file, and a stack overflow is not an error quorum can
//! report: the process aborts with SIGABRT, mid-review. Every such walk the
//! review ran (the local-AST checks, the complexity count, hydration, the
//! diff view's function spans) now goes through `parser::preorder`, which
//! keeps its position on the heap. `tests/deep_nesting.rs` proves the review
//! survives a 100,000-level file; this guard keeps the next walk from
//! recursing again, including one in a check the deep fixture does not
//! happen to reach.
//!
//! The rule: a function whose signature mentions `tree_sitter::Node` or
//! `tree_sitter::TreeCursor` must not call itself. Test modules are exempt
//! (a recursive oracle is how `preorder` is tested).
//!
//! Scope: source text, so it catches the ordinary mistake and not a
//! determined evasion (mutual recursion, a closure) -- the same ceiling as
//! `tests/state_dir_guard.rs`. Walks over `ast_grep_core::Node` (the context
//! index's fingerprint extractors) are not covered: they do not run during a
//! review.

use std::path::{Path, PathBuf};

const TREE_TYPES: &[&str] = &["tree_sitter::Node", "tree_sitter::TreeCursor"];

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `src` with comments, string literals and char literals blanked to spaces,
/// so braces and names inside them cannot confuse the brace matching below.
/// Line structure is kept.
fn strip_literals(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let blank = |out: &mut String, s: &[u8]| {
        for &c in s {
            out.push(if c == b'\n' { '\n' } else { ' ' });
        }
    };
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            let end = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
            blank(&mut out, &rest[..end]);
            i += end;
        } else if rest.starts_with(b"/*") {
            let end = src[i + 2..].find("*/").map_or(rest.len(), |e| e + 4);
            blank(&mut out, &rest[..end]);
            i += end;
        } else if rest[0] == b'r'
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
            && let Some(hashes) = rest[1..].iter().position(|&c| c != b'#')
            && rest[1 + hashes] == b'"'
        {
            let close = format!("\"{}", "#".repeat(hashes));
            let body = 2 + hashes;
            let end = src[i + body..]
                .find(&close)
                .map_or(rest.len(), |e| body + e + close.len());
            blank(&mut out, &rest[..end]);
            i += end;
        } else if rest[0] == b'"' {
            let mut j = 1;
            while j < rest.len() && rest[j] != b'"' {
                j += if rest[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(rest.len());
            blank(&mut out, &rest[..end]);
            i += end;
        } else if rest[0] == b'\'' {
            // A char literal ('{', '\n', '\''), not a lifetime ('a).
            let len = if rest.get(1) == Some(&b'\\') {
                rest[2..].iter().position(|&c| c == b'\'').map(|p| p + 3)
            } else {
                let ch = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                (rest.get(1 + ch) == Some(&b'\'')).then_some(2 + ch)
            };
            let end = len.unwrap_or(1);
            blank(&mut out, &rest[..end]);
            i += end;
        } else {
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Production code only: everything from the first `#[cfg(test)]` module on
/// is cut.
fn production_part(stripped: &str) -> &str {
    let mut search = 0;
    while let Some(at) = stripped[search..].find("#[cfg(test)]") {
        let at = search + at;
        let after = stripped[at + "#[cfg(test)]".len()..].trim_start();
        if after.starts_with("mod ") {
            return &stripped[..at];
        }
        search = at + 1;
    }
    stripped
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `(name, signature, body)` of every `fn` with a body in `src`.
fn functions(src: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut search = 0;
    while let Some(at) = src[search..].find("fn ") {
        let at = search + at;
        search = at + 3;
        if at > 0 && src[..at].chars().next_back().is_some_and(is_ident) {
            continue;
        }
        let name: String = src[at + 3..]
            .trim_start()
            .chars()
            .take_while(|&c| is_ident(c))
            .collect();
        if name.is_empty() {
            continue;
        }
        let Some(open) = src[at..].find(['{', ';']).map(|o| at + o) else {
            continue;
        };
        if src.as_bytes()[open] == b';' {
            continue; // a declaration without a body
        }
        let mut depth = 0usize;
        let mut close = src.len();
        for (k, c) in src[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = open + k;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push((
            name,
            src[at..open].to_string(),
            src[open + 1..close].to_string(),
        ));
    }
    out
}

/// Whether `body` calls `name(` as a free function or `Self::name(`, not a
/// same-named method on something else (`node.walk()` inside `fn walk`).
fn calls_itself(name: &str, body: &str) -> bool {
    let mut search = 0;
    while let Some(at) = body[search..].find(name) {
        let at = search + at;
        search = at + name.len();
        let before = body[..at].trim_end();
        if before.chars().next_back().is_some_and(is_ident) && !before.ends_with("Self::") {
            continue;
        }
        if before.ends_with('.') || (before.ends_with("::") && !before.ends_with("Self::")) {
            continue;
        }
        if body[..at].ends_with("fn ") {
            continue; // a nested fn of the same name is a definition, not a call
        }
        let after = &body[at + name.len()..];
        if after.chars().next().is_some_and(is_ident) {
            continue;
        }
        if after.trim_start().starts_with('(') {
            return true;
        }
    }
    false
}

/// Functions that take a tree-sitter node or cursor and call themselves.
fn recursive_tree_walks(src: &str) -> Vec<String> {
    let stripped = strip_literals(src);
    functions(production_part(&stripped))
        .into_iter()
        .filter(|(_, sig, _)| TREE_TYPES.iter().any(|t| sig.contains(t)))
        .filter(|(name, _, body)| calls_itself(name, body))
        .map(|(name, _, _)| name)
        .collect()
}

/// The detector itself: without this, a detector that matched nothing would
/// pass every tree in the repository.
#[test]
fn detector_flags_a_recursive_walk_and_passes_an_iterative_one() {
    let recursive = r#"
/// Find "{" in a node.
fn count(node: &tree_sitter::Node, n: &mut u32) {
    let brace = '{';
    *n += 1;
    for i in 0..node.child_count() {
        count(&node.child(i as u32).unwrap(), n);
    }
}
pub fn spans(tree: &tree_sitter::Tree) -> Vec<u32> {
    fn walk(node: tree_sitter::Node, out: &mut Vec<u32>) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk(child, out);
        }
    }
    Vec::new()
}
"#;
    assert_eq!(recursive_tree_walks(recursive), vec!["count", "walk"]);

    let iterative = r#"
fn count(node: &tree_sitter::Node, n: &mut u32) {
    // count(node) would recurse
    let _ = "count(&child)";
    for _ in crate::parser::preorder(*node) {
        *n += 1;
    }
}
fn walk(node: tree_sitter::Node) -> usize {
    let cursor = node.walk();
    0
}
fn unrelated(depth: u32) -> u32 { if depth == 0 { 0 } else { unrelated(depth - 1) } }
#[cfg(test)]
mod tests {
    fn oracle(node: tree_sitter::Node) { oracle(node) }
}
"#;
    assert!(
        recursive_tree_walks(iterative).is_empty(),
        "{:?}",
        recursive_tree_walks(iterative)
    );
}

#[test]
fn no_tree_walk_under_src_calls_itself() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&root, &mut files);

    let mut walks_seen = 0usize;
    let mut offenders = Vec::new();
    for path in &files {
        let src = std::fs::read_to_string(path).unwrap();
        let rel = path.strip_prefix(&root).unwrap().display().to_string();
        let stripped = strip_literals(&src);
        walks_seen += functions(production_part(&stripped))
            .iter()
            .filter(|(_, sig, _)| TREE_TYPES.iter().any(|t| sig.contains(t)))
            .count();
        for name in recursive_tree_walks(&src) {
            offenders.push(format!("src/{rel}: fn {name}"));
        }
    }

    // The scan must be looking at the tree walks it exists to guard; a
    // signature filter that matched nothing would pass vacuously.
    assert!(
        walks_seen >= 20,
        "only {walks_seen} functions taking a tree-sitter node found under src/"
    );
    assert!(
        offenders.is_empty(),
        "these functions walk a syntax tree by calling themselves, which \
         overflows the stack on a deeply nested file and aborts the review \
         (#784). Visit the subtree with `crate::parser::preorder` instead \
         (`skip_children` for an early return):\n  {}",
        offenders.join("\n  ")
    );
}
