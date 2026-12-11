//! The one unified-diff parser (#769).
//!
//! Two parsers used to read the same `--diff-file`: one for the changed
//! line ranges, one for the hunk text. They disagreed about an added line
//! whose content is `++ b/x` (it renders as `+++ b/x`): the range parser
//! took it for a file header, so the ranges named a file the hunk text
//! never mentioned and the real file lost every later hunk. Both now come
//! from one [`ParsedDiff`], parsed once.
//!
//! Every hunk goes through one state machine ([`HunkState`]): its `@@`
//! header opens it with the old-side and new-side line counts it promises
//! (a zero-count hunk is complete at once), each body line is charged to
//! its side(s), and it is complete when both counts are used up. Inside a
//! hunk, a body line whose content starts with `-- ` or `++ ` renders as
//! `--- ` / `+++ ` and is body, not a header; outside one, `--- ` / `+++ `
//! are headers whether or not a `diff --git` line precedes them (plain
//! `diff -u` output has none).
//!
//! A diff whose hunks disagree with their headers is an error
//! ([`MalformedDiff`]), never a guess: a hunk that ends early, a body line
//! a hunk has no room for, a body line in a file's section with no hunk
//! open, a header that does not parse. Guessing is how one file's hunks
//! got attributed to another, and how a change got dropped unannounced.
//! What may sit between hunks is unchanged: blank lines,
//! `\ No newline at end of file`, extended header lines (`index`, modes,
//! renames, `Binary files ... differ`), and a `format-patch` signature.

use std::fmt;

/// `@@ -a,b +c,d @@`, both sides validated. A missing count means 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HunkHeader {
    /// `b`: old-side lines the hunk carries.
    pub old_count: u32,
    /// `c`: first new-side line.
    pub new_start: u32,
    /// `d`: new-side lines the hunk carries; 0 for a pure deletion.
    pub new_count: u32,
}

impl HunkHeader {
    /// `None` for any line that is not exactly `@@ -a[,b] +c[,d] @@`,
    /// optionally followed by ` <section heading>`, with every number a
    /// decimal `u32`.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let rest = line.strip_prefix("@@ -")?;
        let (old, rest) = rest.split_once(" +")?;
        let (new, tail) = rest.split_once(' ')?;
        let tail = tail.strip_prefix("@@")?;
        if !(tail.is_empty() || tail.starts_with(' ')) {
            return None;
        }
        let side = |s: &str| -> Option<(u32, u32)> {
            let (start, count) = s.split_once(',').unwrap_or((s, "1"));
            Some((number(start)?, number(count)?))
        };
        let (_, old_count) = side(old)?;
        let (new_start, new_count) = side(new)?;
        Some(Self {
            old_count,
            new_start,
            new_count,
        })
    }
}

/// A decimal `u32` with no sign, as `str::parse` alone would accept `+1`.
fn number(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// One hunk of a [`DiffSection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub header: HunkHeader,
    /// The `@@` header line, then every body line (and a trailing
    /// `\ No newline at end of file`).
    pub lines: Vec<String>,
}

/// One file's section of a diff: its `+++ b/` header and its hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSection {
    /// The path after `+++ b/`: unquoted when git C-quoted it, without a
    /// `\t<timestamp>` suffix or `\r`.
    pub path: String,
    /// The section's header says the diff creates the file (`new file
    /// mode`, or `--- /dev/null`). Not inferred from `@@ -0,0` hunks: with
    /// `-U0`, a line prepended to an existing file has that header too.
    pub creates_file: bool,
    pub hunks: Vec<Hunk>,
}

impl DiffSection {
    /// The new-side line ranges of the section's hunks, 1-based inclusive.
    /// A pure-deletion hunk (`+N,0`) has no new-side line and contributes
    /// none (a `(N, N-1)` range would be garbage).
    #[must_use]
    pub fn changed_ranges(&self) -> Vec<(u32, u32)> {
        self.hunks
            .iter()
            .map(|h| h.header)
            .filter(|h| h.new_count > 0)
            .map(|h| (h.new_start, h.new_start.saturating_add(h.new_count - 1)))
            .collect()
    }
}

/// What is wrong with a [`MalformedDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MalformedKind {
    /// The hunk ended (at `line`, or at the end of the diff) with lines its
    /// header promised still missing.
    HunkEndsShort {
        old_missing: u32,
        new_missing: u32,
        at_eof: bool,
    },
    /// A body line for a side whose count is already used up.
    HunkOverflows { old_left: u32, new_left: u32 },
    /// A `+`/`-`/` ` body line in a file's section with no hunk open.
    LineOutsideHunk,
    /// An `@@` line in a file's section that is not a hunk header.
    BadHunkHeader,
    /// A `--- `/`+++ ` path in git's C quoting that does not unquote.
    BadQuotedPath,
    /// A `+++ ` path that is neither `/dev/null` nor `b/`-prefixed
    /// (`git diff --no-prefix`, `--dst-prefix`, `diff.mnemonicPrefix`). Its
    /// section would be dropped, and the file would look absent from the
    /// diff (CodeRabbit on #794).
    UnprefixedNewPath,
}

impl fmt::Display for MalformedKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::HunkEndsShort {
                old_missing,
                new_missing,
                at_eof,
            } => write!(
                f,
                "the {} with {old_missing} old-side and {new_missing} new-side line(s) its hunk header declares still missing",
                if at_eof { "diff ends" } else { "hunk ends" }
            ),
            Self::HunkOverflows { old_left, new_left } => write!(
                f,
                "the hunk has more lines than its header declares ({old_left} old-side and {new_left} new-side left)"
            ),
            Self::LineOutsideHunk => write!(f, "a body line with no hunk open for it"),
            Self::BadHunkHeader => {
                write!(f, "a hunk header that does not parse (`@@ -a,b +c,d @@`)")
            }
            Self::BadQuotedPath => write!(f, "a quoted path that does not unquote"),
            Self::UnprefixedNewPath => write!(
                f,
                "a `+++` path without git's `b/` prefix (made with --no-prefix, --dst-prefix or diff.mnemonicPrefix); regenerate it with `git diff --src-prefix=a/ --dst-prefix=b/`"
            ),
        }
    }
}

/// A diff whose hunks disagree with their headers, or that cannot be read
/// as a diff where it claims to be one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedDiff {
    /// 1-based line of the diff where the disagreement shows (one past the
    /// last line for the end of the diff).
    pub line: usize,
    /// 1-based line of the `@@` header of the hunk concerned, if any.
    pub hunk_line: Option<usize>,
    /// The file the line belongs to, as its headers name it.
    pub file: String,
    pub kind: MalformedKind,
}

impl fmt::Display for MalformedDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "malformed diff at line {} of {}: {}",
            self.line, self.file, self.kind
        )?;
        if let Some(h) = self.hunk_line {
            write!(f, " (hunk at line {h})")?;
        }
        Ok(())
    }
}

impl std::error::Error for MalformedDiff {}

/// Every file section of a diff with a `+++ b/` header, in diff order.
/// A section whose new side names no `b/` file (`+++ /dev/null` for a
/// deletion) is not kept, and neither are hunks outside a kept section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDiff {
    pub sections: Vec<DiffSection>,
    /// The `--- a/` path of every section whose new side is `/dev/null`
    /// (a deleted file), in diff order. Its hunks are not kept; the names
    /// are, so the whole diff (#800) can say what the change removed.
    pub deleted: Vec<String>,
    /// The path of every `diff --git` change with no `---`/`+++` lines
    /// that is not a deletion: a rename with no edit, a mode change, a
    /// binary change, an empty new file. Named so the whole diff (#800)
    /// can say it does not show them (codex on #806).
    pub without_text: Vec<String>,
}

/// Where the parser is relative to hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HunkState {
    /// No hunk since the last boundary or file header.
    Header,
    /// Inside the hunk whose `@@` is at `line`, owing these lines.
    Body {
        line: usize,
        old_left: u32,
        new_left: u32,
    },
    /// The hunk whose `@@` is at `line` has all its lines.
    Complete { line: usize },
}

impl HunkState {
    /// The state after a hunk header at `line`: a zero-count hunk has
    /// nothing to wait for.
    fn open(line: usize, h: HunkHeader) -> Self {
        if h.old_count == 0 && h.new_count == 0 {
            Self::Complete { line }
        } else {
            Self::Body {
                line,
                old_left: h.old_count,
                new_left: h.new_count,
            }
        }
    }

    fn hunk_line(self) -> Option<usize> {
        match self {
            Self::Header => None,
            Self::Body { line, .. } | Self::Complete { line } => Some(line),
        }
    }
}

impl ParsedDiff {
    /// Parse `diff`. See the module documentation for what is an error.
    ///
    /// # Errors
    /// [`MalformedDiff`] naming the line, the file and what is wrong.
    #[allow(clippy::too_many_lines)]
    pub fn parse(diff: &str) -> Result<Self, MalformedDiff> {
        let lines: Vec<&str> = diff.lines().collect();
        let mut sections: Vec<DiffSection> = Vec::new();
        let mut deleted: Vec<String> = Vec::new();
        let mut without_text: Vec<String> = Vec::new();
        // Hunks go to the last section only while it is open.
        let mut open = false;
        // Inside a file's section (from its `--- `/`+++ ` header to the next
        // boundary), where a body line needs a hunk to belong to. Before
        // the first header, a format-patch preamble (commit message,
        // diffstat) is free text.
        let mut in_file = false;
        // Set by this section's header lines, settled at its `+++ ` line.
        let mut section_creates = false;
        // The file the lines belong to, for errors: the `+++ ` path, or the
        // `--- ` path when the new side is `/dev/null`.
        let mut old_name = String::new();
        let mut name = String::from("(no file header)");
        let mut state = HunkState::Header;
        // The current `diff --git` change (its path, and whether it is a
        // deletion) until a `--- ` header settles it: a change with no text
        // hunks (an empty or binary file, a pure rename) has none.
        let mut pending: Option<(String, bool)> = None;
        let mut settle = |p: Option<(String, bool)>, deleted: &mut Vec<String>| match p {
            Some((path, true)) => deleted.push(path),
            Some((path, false)) => without_text.push(path),
            None => {}
        };
        for (i, &line) in lines.iter().enumerate() {
            let n = i + 1;
            let first = line.as_bytes().first().copied();
            let fail = |kind: MalformedKind, state: HunkState, name: &str| MalformedDiff {
                line: n,
                hunk_line: state.hunk_line(),
                file: name.to_string(),
                kind,
            };
            if let HunkState::Body {
                line: hunk_line,
                old_left,
                new_left,
            } = state
            {
                // `--- `, `+++ `, `@@`: a file header. No hunk body is
                // followed by a `@@` line (it is never body), so this is the
                // next file starting inside a short hunk. Only a hunk that
                // ends exactly on the `+++ ` line can read the pair as body,
                // and there the counts say it is.
                let header_triple = line.starts_with("--- ")
                    && lines.get(i + 1).is_some_and(|l| l.starts_with("+++ "))
                    && lines
                        .get(i + 2)
                        .is_some_and(|l| HunkHeader::parse(l).is_some())
                    && !(old_left == 1 && new_left == 1);
                let is_body = matches!(first, Some(b'-' | b'+' | b' ' | b'\\') | None);
                if header_triple || !is_body {
                    return Err(fail(
                        MalformedKind::HunkEndsShort {
                            old_missing: old_left,
                            new_missing: new_left,
                            at_eof: false,
                        },
                        state,
                        &name,
                    ));
                }
                let (old, new) = match first {
                    Some(b'-') => (1, 0),
                    Some(b'+') => (0, 1),
                    Some(b'\\') => (0, 0),
                    _ => (1, 1),
                };
                if old > old_left || new > new_left {
                    return Err(fail(
                        MalformedKind::HunkOverflows { old_left, new_left },
                        state,
                        &name,
                    ));
                }
                if open && let Some(last) = sections.last_mut().and_then(|s| s.hunks.last_mut()) {
                    last.lines.push(line.to_string());
                }
                state = if old_left == old && new_left == new {
                    HunkState::Complete { line: hunk_line }
                } else {
                    HunkState::Body {
                        line: hunk_line,
                        old_left: old_left - old,
                        new_left: new_left - new,
                    }
                };
                continue;
            }
            // Between hunks: headers, boundaries and the allowed tolerances.
            if let Some(rest) = line.strip_prefix("diff --git ") {
                settle(pending.take(), &mut deleted);
                pending = git_header_path(rest).map(|p| (p, false));
                open = false;
                in_file = false;
                section_creates = false;
                state = HunkState::Header;
            } else if line.starts_with("new file mode ") {
                section_creates = true;
            } else if !in_file && line.starts_with("deleted file mode ") {
                if let Some(p) = pending.as_mut() {
                    p.1 = true;
                }
            } else if !in_file
                && let Some(to) = line
                    .strip_prefix("rename to ")
                    .or_else(|| line.strip_prefix("copy to "))
            {
                pending = header_path(to).map(|p| (p, false));
            } else if let Some(header) = line.strip_prefix("--- ") {
                pending = None;
                let Some(path) = header_path(header) else {
                    return Err(fail(MalformedKind::BadQuotedPath, state, &name));
                };
                open = false;
                in_file = true;
                state = HunkState::Header;
                section_creates |= path == "/dev/null";
                old_name = strip_side(&path, "a/").to_string();
            } else if let Some(header) = line.strip_prefix("+++ ") {
                let Some(path) = header_path(header) else {
                    return Err(fail(MalformedKind::BadQuotedPath, state, &name));
                };
                open = false;
                in_file = true;
                state = HunkState::Header;
                name = if path == "/dev/null" {
                    old_name.clone()
                } else {
                    strip_side(&path, "b/").to_string()
                };
                if path != "/dev/null" && !path.starts_with("b/") {
                    return Err(fail(MalformedKind::UnprefixedNewPath, state, &name));
                }
                if path == "/dev/null" && !old_name.is_empty() && old_name != "/dev/null" {
                    deleted.push(old_name.clone());
                }
                if let Some(path) = path.strip_prefix("b/") {
                    sections.push(DiffSection {
                        path: path.to_string(),
                        creates_file: section_creates,
                        hunks: Vec::new(),
                    });
                    open = true;
                }
                section_creates = false;
            } else if let Some(header) = HunkHeader::parse(line) {
                state = HunkState::open(n, header);
                if open && let Some(section) = sections.last_mut() {
                    section.hunks.push(Hunk {
                        header,
                        lines: vec![line.to_string()],
                    });
                }
            } else if in_file && line == "-- " {
                // A format-patch signature: what follows is not the diff.
                open = false;
                in_file = false;
                state = HunkState::Header;
            } else if in_file && line.starts_with("@@") {
                // Skipping it would skip its body with it, unannounced.
                return Err(fail(MalformedKind::BadHunkHeader, state, &name));
            } else if in_file && matches!(first, Some(b'-' | b'+' | b' ')) {
                // No hunk is open for it: dropping it would drop a change.
                return Err(fail(MalformedKind::LineOutsideHunk, state, &name));
            } else if first == Some(b'\\') {
                // `\ No newline at end of file` after a hunk's last line.
                if matches!(state, HunkState::Complete { .. })
                    && open
                    && let Some(last) = sections.last_mut().and_then(|s| s.hunks.last_mut())
                {
                    last.lines.push(line.to_string());
                }
            }
        }
        if let HunkState::Body {
            old_left, new_left, ..
        } = state
        {
            return Err(MalformedDiff {
                line: lines.len() + 1,
                hunk_line: state.hunk_line(),
                file: name,
                kind: MalformedKind::HunkEndsShort {
                    old_missing: old_left,
                    new_missing: new_left,
                    at_eof: true,
                },
            });
        }
        settle(pending, &mut deleted);
        Ok(Self {
            sections,
            deleted,
            without_text,
        })
    }

    /// The changed line ranges per file, one entry per section in diff
    /// order. A deletion-only file is kept with no ranges (#562): dropping
    /// it made it indistinguishable from a file the diff never mentioned.
    #[must_use]
    pub fn ranges(&self) -> Vec<(String, Vec<(u32, u32)>)> {
        self.sections
            .iter()
            .map(|s| (s.path.clone(), s.changed_ranges()))
            .collect()
    }
}

/// A `--- `/`+++ ` header's path. Git C-quotes a path holding a control
/// character, `"`, `\` or a non-ASCII byte (`"b/caf\303\251.rs"`); that is
/// unquoted, and `None` when the quoting is broken. Otherwise `diff -u`
/// appends `\t<timestamp>` (git appends a bare `\t` to a path with a
/// space), and a CRLF patch can leave a `\r`; both go.
/// The path of a `diff --git` line whose two sides name the same file (a
/// deletion's always do), quoted or not; `None` otherwise. Both sides have
/// the same length, so the split is in the middle.
fn git_header_path(rest: &str) -> Option<String> {
    let rest = rest.trim_end_matches('\r');
    let half = rest.len() / 2;
    let (old, new) = (rest.get(..half)?, rest.get(half + 1..)?);
    if rest.len().is_multiple_of(2) || rest.as_bytes()[half] != b' ' {
        return None;
    }
    let (old, new, quoted) = match (old.strip_prefix('"'), new.strip_prefix('"')) {
        (Some(o), Some(n)) => (o, n, true),
        _ => (old, new, false),
    };
    let body = old.strip_prefix("a/")?;
    if new.strip_prefix("b/")? != body {
        return None;
    }
    if quoted {
        unquote_c(body)
    } else {
        Some(body.to_owned())
    }
}

fn header_path(header: &str) -> Option<String> {
    let header = header.trim_end_matches('\r');
    if let Some(quoted) = header.strip_prefix('"') {
        return unquote_c(quoted);
    }
    Some(header.split('\t').next().unwrap_or(header).to_string())
}

/// The body of a git C-quoted string after its opening `"`, up to the
/// closing one: `\ooo` octal bytes (UTF-8 once collected), `\t`, `\n`,
/// `\"`, `\\` and the other C escapes. `None` for an unterminated string,
/// an unknown escape or bytes that are not UTF-8.
fn unquote_c(s: &str) -> Option<String> {
    let mut out: Vec<u8> = Vec::new();
    let mut bytes = s.bytes();
    loop {
        match bytes.next()? {
            b'"' => break,
            b'\\' => {
                let b = match bytes.next()? {
                    d @ b'0'..=b'3' => {
                        let mut v = u32::from(d - b'0');
                        for _ in 0..2 {
                            let d = bytes.next()?;
                            if !(b'0'..=b'7').contains(&d) {
                                return None;
                            }
                            v = v * 8 + u32::from(d - b'0');
                        }
                        u8::try_from(v).ok()?
                    }
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' => b'"',
                    b'\\' => b'\\',
                    _ => return None,
                };
                out.push(b);
            }
            b => out.push(b),
        }
    }
    String::from_utf8(out).ok()
}

fn strip_side<'a>(path: &'a str, side: &str) -> &'a str {
    path.strip_prefix(side).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(diff: &str) -> ParsedDiff {
        ParsedDiff::parse(diff).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn hunk_header_parses_headers_with_and_without_counts() {
        let h = |o, s, n| {
            Some(HunkHeader {
                old_count: o,
                new_start: s,
                new_count: n,
            })
        };
        assert_eq!(HunkHeader::parse("@@ -10,5 +9,0 @@"), h(5, 9, 0));
        assert_eq!(HunkHeader::parse("@@ -10 +12 @@ fn x()"), h(1, 12, 1));
        assert_eq!(HunkHeader::parse("@@ -1,3 +5 @@"), h(3, 5, 1));
        assert_eq!(HunkHeader::parse("--- a/x"), None);
    }

    /// CodeRabbit on #794: a `git diff --no-prefix` patch (`+++ a.rs`), or
    /// one with another destination prefix, kept no section, so every file
    /// looked absent from the diff and the review ran unscoped. It is an
    /// error naming the way out. `+++ /dev/null` (a deletion) is not.
    #[test]
    fn a_new_side_path_without_the_b_prefix_is_an_error() {
        let err = ParsedDiff::parse("--- a.rs\n+++ a.rs\n@@ -1 +1 @@\n-a\n+b\n")
            .expect_err("an unprefixed new-side path is refused");
        assert_eq!(
            (err.line, err.file.as_str(), err.kind),
            (2, "a.rs", MalformedKind::UnprefixedNewPath),
            "{err}"
        );
        assert!(err.to_string().contains("--dst-prefix=b/"), "{err}");
        let deletion = parse("--- a/z.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-z\n");
        assert!(deletion.ranges().is_empty());
    }

    /// #800: a deleted file keeps no section, but its name is kept, so the
    /// whole diff can say the change removed it.
    #[test]
    fn a_deleted_file_is_named() {
        let d = parse(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/z.rs b/z.rs\ndeleted file mode 100644\n--- a/z.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-z\n",
        );
        assert_eq!(d.deleted, vec!["z.rs".to_owned()]);
        assert_eq!(d.sections.len(), 1);
        // quorum on #806: an empty or binary file's deletion has no `---`
        // / `+++` lines; its name comes from `diff --git`.
        let d = parse(
            "diff --git a/e.txt b/e.txt\ndeleted file mode 100644\nindex e69de29..0000000\ndiff --git a/b.png b/b.png\ndeleted file mode 100644\nindex 1111111..0000000\nBinary files a/b.png and /dev/null differ\n",
        );
        assert_eq!(d.deleted, vec!["e.txt".to_owned(), "b.png".to_owned()]);
        // quorum on #806: git quotes a name with a tab or non-ASCII bytes.
        let d = parse(
            "diff --git \"a/caf\\303\\251 x\" \"b/caf\\303\\251 x\"\ndeleted file mode 100644\nindex e69de29..0000000\n",
        );
        assert_eq!(d.deleted, vec!["caf\u{e9} x".to_owned()]);
    }

    /// codex on #806: a rename with no edit, a binary change and an empty
    /// new file have no `---`/`+++` lines either; they are named, so the
    /// whole diff can say it does not show them.
    #[test]
    fn a_change_with_no_text_hunks_is_named() {
        let d = parse(concat!(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/old.rs b/new.rs\nsimilarity index 100%\nrename from old.rs\nrename to new.rs\n",
            "diff --git a/i.png b/i.png\nindex 1111111..2222222 100644\nBinary files a/i.png and b/i.png differ\n",
            "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\nindex 0000000..e69de29\n",
        ));
        assert_eq!(d.sections.len(), 1);
        assert!(d.deleted.is_empty());
        assert_eq!(
            d.without_text,
            vec![
                "new.rs".to_owned(),
                "i.png".to_owned(),
                "empty.txt".to_owned()
            ]
        );
        assert!(
            parse("--- /dev/null\n+++ b/n.rs\n@@ -0,0 +1 @@\n+n\n")
                .deleted
                .is_empty()
        );
    }

    /// A header with no closing `@@` is not a header; inside a file's
    /// section it is a malformed diff, not a line to skip with its body.
    #[test]
    fn an_unclosed_hunk_header_is_an_error() {
        assert_eq!(HunkHeader::parse("@@ -1 +1"), None);
        assert_eq!(HunkHeader::parse("@@ -1 +1 fn x() @@"), None);
        let err = ParsedDiff::parse("--- a/x.rs\n+++ b/x.rs\n@@ -1 +1\n-a\n+b\n")
            .expect_err("an unclosed header is malformed");
        assert_eq!(
            (err.line, err.hunk_line, err.file.as_str(), err.kind),
            (3, None, "x.rs", MalformedKind::BadHunkHeader),
            "{err}"
        );
    }

    /// Codex on #785: once a hunk's counts were used up the parser forgot
    /// it, so a surplus body line was dropped from the ranges and the hunk
    /// text without a word. It is a malformed diff. What may follow a
    /// complete hunk is unchanged: `\ No newline at end of file`, blank
    /// lines, the next header, and a `format-patch` signature (`-- `).
    #[test]
    fn a_body_line_after_a_complete_hunk_is_an_error() {
        for (surplus, line) in [("+extra", 6), (" ctx", 6), ("-gone", 6), ("+extra", 7)] {
            let gap = if line == 7 { "\n" } else { "" };
            let diff = format!("--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n{gap}{surplus}\n");
            let err = ParsedDiff::parse(&diff).expect_err(&diff);
            assert_eq!(
                (err.line, err.hunk_line, err.file.as_str(), err.kind),
                (line, Some(3), "x.rs", MalformedKind::LineOutsideHunk),
                "{err}"
            );
        }
        let fine = "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n\\ No newline at end of file\n\n-- \n2.47.0\n";
        assert_eq!(
            parse(fine).ranges(),
            vec![("x.rs".to_string(), vec![(1, 1)])]
        );
    }

    /// An empty line inside a hunk is a context line whose leading space a
    /// mailer or editor stripped; `git apply` takes it as one, so it is
    /// counted. After a complete hunk it is nothing: a diff ending in blank
    /// lines is not malformed.
    #[test]
    fn blank_lines_are_context_inside_a_hunk_and_ignored_after_it() {
        let inside = "--- a/x.rs\n+++ b/x.rs\n@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n";
        assert_eq!(
            parse(inside).ranges(),
            vec![("x.rs".to_string(), vec![(1, 3)])]
        );
        let after = "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-b\n+c\n\n\n--- a/y.rs\n+++ b/y.rs\n@@ -2 +2 @@\n-d\n+e\n\n";
        assert_eq!(
            parse(after).ranges(),
            vec![
                ("x.rs".to_string(), vec![(1, 1)]),
                ("y.rs".to_string(), vec![(2, 2)])
            ]
        );
    }

    fn paths(p: &ParsedDiff) -> Vec<(&str, usize)> {
        p.sections
            .iter()
            .map(|s| (s.path.as_str(), s.hunks.len()))
            .collect()
    }

    /// A deleted file's section ends the file before it, with or without
    /// `diff --git`: its hunks are not a.rs's, and it has no section.
    #[test]
    fn a_deleted_files_section_closes_the_previous_file() {
        let own = "@@ -1,1 +1,1 @@\n-a\n+b\n";
        let git = format!(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n{own}diff --git a/z.rs b/z.rs\ndeleted file mode 100644\n--- a/z.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-z1\n-z2\n"
        );
        let plain = format!(
            "--- a/a.rs\n+++ b/a.rs\n{own}--- a/z.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-z1\n-z2\n"
        );
        for (name, diff) in [("git", git), ("plain", plain)] {
            let p = parse(&diff);
            assert_eq!(paths(&p), vec![("a.rs", 1)], "{name}");
            assert_eq!(
                p.ranges(),
                vec![("a.rs".to_string(), vec![(1, 1)])],
                "{name}"
            );
        }
    }

    /// `diff -u` puts a `\t<timestamp>` after the path, and a CRLF patch
    /// ends every line, headers included, with `\r`.
    #[test]
    fn header_paths_drop_a_timestamp_and_a_carriage_return() {
        let timestamped = "--- a/x.rs\t2026-12-10 10:00:00.000000000 +0000\n+++ b/x.rs\t2026-12-10 10:00:01.000000000 +0000\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            parse(timestamped).ranges(),
            vec![("x.rs".to_string(), vec![(1, 1)])]
        );
        let crlf = "diff --git a/x.rs b/x.rs\r\n--- a/x.rs\r\n+++ b/x.rs\r\n@@ -1,2 +1,2 @@\r\n-a\r\n+b\r\n c\r\n";
        let p = parse(crlf);
        assert_eq!(p.ranges(), vec![("x.rs".to_string(), vec![(1, 2)])]);
        assert!(
            p.sections[0].hunks[0]
                .lines
                .iter()
                .all(|l| !l.ends_with('\r'))
        );
        // A last line with no `\n` keeps its `\r` through `str::lines`.
        assert_eq!(paths(&parse("--- a/x.rs\n+++ b/x.rs\r")), vec![("x.rs", 0)]);
    }

    /// What `git diff` writes: `index`, mode lines, `-U0` hunks, and a
    /// `\ No newline at end of file` both inside a hunk and after its last
    /// line. None of it is an error, and the marker stays with its hunk.
    #[test]
    fn git_diff_forms_parse() {
        let diff = "diff --git a/x.rs b/x.rs\nindex 1111111..2222222 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -0,0 +1 @@\n+// header\n@@ -3 +4 @@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\ndiff --git a/bin.png b/bin.png\nBinary files a/bin.png and b/bin.png differ\n";
        let p = parse(diff);
        assert_eq!(p.ranges(), vec![("x.rs".to_string(), vec![(1, 1), (4, 4)])]);
        assert_eq!(
            p.sections[0].hunks[1].lines,
            vec![
                "@@ -3 +4 @@",
                "-old",
                "\\ No newline at end of file",
                "+new",
                "\\ No newline at end of file"
            ]
        );
    }

    /// A short hunk is an error wherever it ends: at EOF, at a line that
    /// cannot be body, at the next file's headers. So is a body with more
    /// lines of a side than declared.
    #[test]
    fn a_body_that_disagrees_with_its_header_is_an_error() {
        let head = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-a\n";
        let short = |at_eof| MalformedKind::HunkEndsShort {
            old_missing: 1,
            new_missing: 2,
            at_eof,
        };
        let cases = [
            (head.to_string(), 5, short(true)),
            (format!("{head}diff --git a/y b/y\n"), 5, short(false)),
            (
                format!("{head}--- a/y.rs\n+++ b/y.rs\n@@ -1 +1 @@\n-p\n+q\n"),
                5,
                short(false),
            ),
            (
                format!("{head}-b\n-c\n"),
                6,
                MalformedKind::HunkOverflows {
                    old_left: 0,
                    new_left: 2,
                },
            ),
        ];
        for (diff, line, kind) in cases {
            let err = ParsedDiff::parse(&diff).expect_err(&diff);
            assert_eq!(
                (err.line, err.hunk_line, err.file.as_str(), err.kind),
                (line, Some(3), "x.rs", kind),
                "{err}"
            );
        }
    }

    /// Codex on #785: a zero-count hunk is complete at its header, so a
    /// body line after it has no hunk to belong to. It used to parse and
    /// drop the line.
    #[test]
    fn a_body_line_after_a_zero_count_hunk_is_an_error() {
        let err =
            ParsedDiff::parse("--- a/x.rs\n+++ b/x.rs\n@@ -1,0 +1,0 @@\n+unaccounted change\n")
                .expect_err("no hunk is open for the line");
        assert_eq!(
            (err.line, err.hunk_line, err.file.as_str(), err.kind),
            (4, Some(3), "x.rs", MalformedKind::LineOutsideHunk),
            "{err}"
        );
        // A body line before any hunk in a file's section, likewise; a
        // format-patch preamble before the first header is free text.
        let err = ParsedDiff::parse("--- a/x.rs\n+++ b/x.rs\n+stray\n").expect_err("stray");
        assert_eq!(
            (err.line, err.hunk_line, err.kind),
            (3, None, MalformedKind::LineOutsideHunk)
        );
        let patch = "Subject: [PATCH] x\n\n- a bullet\n---\n x.rs | 2 +-\n\ndiff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n-- \n2.47.0\n";
        assert_eq!(
            parse(patch).ranges(),
            vec![("x.rs".to_string(), vec![(1, 1)])]
        );
    }

    /// Quorum on #785: git C-quotes a path holding a non-ASCII byte, a
    /// tab, `"` or `\`; those sections were dropped (as they were before
    /// this branch: the old range parser matched `+++ b/` only). A space
    /// is not quoted; git ends that path with a tab instead.
    #[test]
    fn git_quoted_and_spaced_paths_are_read() {
        let section = |minus: &str, plus: &str| {
            format!("diff --git x y\n--- {minus}\n+++ {plus}\n@@ -1 +1 @@\n-a\n+b\n")
        };
        for (minus, plus, want) in [
            (r#""a/caf\303\251.rs""#, r#""b/caf\303\251.rs""#, "café.rs"),
            (r#""a/x\ty.rs""#, r#""b/x\ty.rs""#, "x\ty.rs"),
            (r#""a/q\"\\.rs""#, r#""b/q\"\\.rs""#, "q\"\\.rs"),
            ("a/x y.rs\t", "b/x y.rs\t", "x y.rs"),
        ] {
            assert_eq!(
                parse(&section(minus, plus)).ranges(),
                vec![(want.to_string(), vec![(1, 1)])],
                "{plus}"
            );
        }
        for broken in [r#""b/unterminated"#, r#""b/bad\q""#, r#""b/\377.rs""#] {
            let err = ParsedDiff::parse(&section("a/x", broken)).expect_err(broken);
            assert_eq!(
                (err.line, err.kind),
                (3, MalformedKind::BadQuotedPath),
                "{broken}"
            );
        }
    }

    /// Quorum on #785: both sides of a hunk header are validated, the old
    /// side's start included.
    #[test]
    fn hunk_headers_are_strict_on_both_sides() {
        for bad in [
            "@@ -x,1 +1 @@",
            "@@ -1,y +1 @@",
            "@@ - +1 @@",
            "@@ -+1 +1 @@",
            "@@ -1 +1,z @@",
            "@@ -1 ++1 @@",
            "@@ -1 +1 @@@",
            "@@ -1,2,3 +1 @@",
        ] {
            assert_eq!(HunkHeader::parse(bad), None, "{bad}");
            let err =
                ParsedDiff::parse(&format!("--- a/x.rs\n+++ b/x.rs\n{bad}\n")).expect_err(bad);
            assert_eq!(err.kind, MalformedKind::BadHunkHeader, "{bad}");
        }
    }

    /// A hunk that ends exactly on a `-- x` / `++ y` pair reads them as
    /// body, as the counts say; the `@@` after it is the same file's next
    /// hunk.
    #[test]
    fn a_header_like_pair_that_ends_the_hunk_is_body() {
        let diff = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n a\n--- a/y.rs\n+++ b/y.rs\n@@ -9 +9 @@\n-p\n+q\n";
        assert_eq!(
            parse(diff).ranges(),
            vec![("x.rs".to_string(), vec![(1, 2), (9, 9)])]
        );
    }
}
