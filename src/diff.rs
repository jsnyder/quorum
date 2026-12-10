//! The one unified-diff parser (#769).
//!
//! Two parsers used to read the same `--diff-file`: one for the changed
//! line ranges, one for the hunk text. They disagreed about an added line
//! whose content is `++ b/x` (it renders as `+++ b/x`): the range parser
//! took it for a file header, so the ranges named a file the hunk text
//! never mentioned and the real file lost every later hunk. Both now come
//! from one [`ParsedDiff`], parsed once.
//!
//! A hunk's extent comes from its own header: `@@ -a,b +c,d @@` promises
//! `b` old-side and `d` new-side lines, and the hunk is over when both are
//! consumed. Inside it, a body line whose content starts with `-- ` or
//! `++ ` renders as `--- ` / `+++ ` and is body, not a header; outside it,
//! `--- ` / `+++ ` are headers whether or not a `diff --git` line precedes
//! them (plain `diff -u` output has none).
//!
//! A hunk whose body disagrees with its header's counts is an error
//! ([`MalformedDiff`]), never a guess: ending early (EOF, a line that
//! cannot be body, or a `--- `/`+++ `/`@@` file header) or carrying more
//! lines of a side than it declared. Guessing is how one file's hunks got
//! attributed to another.

use std::fmt;

/// `@@ -a,b +c,d @@`, the parts the parser uses. A missing count means 1.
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
    /// `None` for any line that is not a hunk header.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let rest = line.strip_prefix("@@ -")?;
        let (old, rest) = rest.split_once(" +")?;
        let (new, tail) = rest.split_once(' ')?;
        if !tail.starts_with("@@") {
            return None;
        }
        let count = |s: &str| -> Option<u32> {
            match s.split_once(',') {
                Some((_, c)) => c.parse().ok(),
                None => Some(1),
            }
        };
        Some(Self {
            old_count: count(old)?,
            new_start: new.split(',').next()?.parse().ok()?,
            new_count: count(new)?,
        })
    }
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
    /// The path after `+++ b/`, without a `\t<timestamp>` suffix or `\r`.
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

/// A diff whose hunk bodies disagree with their headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedDiff {
    /// 1-based line of the diff where the disagreement shows.
    pub line: usize,
    /// 1-based line of the hunk's `@@` header.
    pub hunk_line: usize,
    /// The file the hunk belongs to, as its headers name it.
    pub file: String,
    pub reason: String,
}

impl fmt::Display for MalformedDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "malformed diff at line {}: {} (hunk at line {} of {})",
            self.line, self.reason, self.hunk_line, self.file
        )
    }
}

impl std::error::Error for MalformedDiff {}

/// Every file section of a diff with a `+++ b/` header, in diff order.
/// A section whose new side names no `b/` file (`+++ /dev/null` for a
/// deletion) is not kept, and neither are hunks outside a kept section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDiff {
    pub sections: Vec<DiffSection>,
}

/// The hunk being read: where it started and what it still owes.
struct OpenHunk {
    line: usize,
    old_left: u32,
    new_left: u32,
}

impl ParsedDiff {
    /// Parse `diff`. See the module documentation for what is an error.
    ///
    /// # Errors
    /// [`MalformedDiff`] when a hunk's body disagrees with its header.
    pub fn parse(diff: &str) -> Result<Self, MalformedDiff> {
        let lines: Vec<&str> = diff.lines().collect();
        let mut sections: Vec<DiffSection> = Vec::new();
        // Hunks go to the last section only while it is open.
        let mut open = false;
        // Set by this section's header lines, settled at its `+++ ` line.
        let mut section_creates = false;
        // The file the next hunks belong to, for errors: the `+++ ` path, or
        // the `--- ` path when the new side is `/dev/null`.
        let mut old_name = String::new();
        let mut name = String::from("(no file header)");
        let mut hunk: Option<OpenHunk> = None;
        // The `@@` line of the hunk that just completed, until a line that is
        // neither blank nor `\ No newline at end of file` follows it.
        let mut finished: Option<usize> = None;
        for (i, &line) in lines.iter().enumerate() {
            let n = i + 1;
            if let Some(h) = hunk.as_mut() {
                let first = line.as_bytes().first().copied();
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
                    && !(h.old_left == 1 && h.new_left == 1);
                let is_body = matches!(first, Some(b'-' | b'+' | b' ' | b'\\') | None);
                let (old, new) = match first {
                    Some(b'-') => (1, 0),
                    Some(b'+') => (0, 1),
                    Some(b'\\') => (0, 0),
                    _ => (1, 1),
                };
                let reason = if header_triple || !is_body {
                    Some(format!(
                        "the hunk ends with {} old-side and {} new-side line(s) its header declares still missing",
                        h.old_left, h.new_left
                    ))
                } else if old > h.old_left || new > h.new_left {
                    Some(format!(
                        "the hunk has more lines than its header declares ({} old-side and {} new-side left)",
                        h.old_left, h.new_left
                    ))
                } else {
                    None
                };
                if let Some(reason) = reason {
                    return Err(MalformedDiff {
                        line: n,
                        hunk_line: h.line,
                        file: name,
                        reason,
                    });
                }
                h.old_left -= old;
                h.new_left -= new;
                if open && let Some(last) = sections.last_mut().and_then(|s| s.hunks.last_mut()) {
                    last.lines.push(line.to_string());
                }
                if h.old_left == 0 && h.new_left == 0 {
                    finished = Some(h.line);
                    hunk = None;
                }
                continue;
            }
            if let Some(hunk_line) = finished {
                // Right after a complete hunk (blank lines and `\ No newline`
                // aside), a body line is one the header has no room for:
                // dropping it would drop a change unannounced. `--- `/`+++ `
                // are the next file's headers; `-- ` is a format-patch
                // signature.
                let surplus = matches!(line.as_bytes().first(), Some(b'-' | b'+' | b' '))
                    && !line.starts_with("--- ")
                    && !line.starts_with("+++ ")
                    && line != "-- ";
                if surplus {
                    return Err(MalformedDiff {
                        line: n,
                        hunk_line,
                        file: name,
                        reason: "a body line after the hunk's header counts are used up"
                            .to_string(),
                    });
                }
                if !line.is_empty() && !line.starts_with('\\') {
                    finished = None;
                }
            }
            if line.starts_with("diff --git ") {
                open = false;
                section_creates = false;
            } else if line.starts_with("new file mode ") {
                section_creates = true;
            } else if let Some(header) = line.strip_prefix("--- ") {
                open = false;
                section_creates |= header_path(header) == "/dev/null";
                old_name = strip_side(header_path(header), "a/").to_string();
            } else if let Some(header) = line.strip_prefix("+++ ") {
                open = false;
                let path = header_path(header);
                name = if path == "/dev/null" {
                    old_name.clone()
                } else {
                    strip_side(path, "b/").to_string()
                };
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
                if header.old_count > 0 || header.new_count > 0 {
                    hunk = Some(OpenHunk {
                        line: n,
                        old_left: header.old_count,
                        new_left: header.new_count,
                    });
                }
                if open && let Some(section) = sections.last_mut() {
                    section.hunks.push(Hunk {
                        header,
                        lines: vec![line.to_string()],
                    });
                }
            } else if open && line.starts_with("@@") {
                // Skipping it would skip its body with it, unannounced.
                return Err(MalformedDiff {
                    line: n,
                    hunk_line: n,
                    file: name,
                    reason: "a hunk header that does not parse (`@@ -a,b +c,d @@`)".to_string(),
                });
            } else if line.starts_with('\\')
                && open
                && let Some(last) = sections.last_mut().and_then(|s| s.hunks.last_mut())
            {
                // `\ No newline at end of file` after a hunk's last line.
                last.lines.push(line.to_string());
            }
        }
        if let Some(h) = hunk {
            return Err(MalformedDiff {
                line: lines.len() + 1,
                hunk_line: h.line,
                file: name,
                reason: format!(
                    "the diff ends with {} old-side and {} new-side line(s) the hunk's header declares still missing",
                    h.old_left, h.new_left
                ),
            });
        }
        Ok(Self { sections })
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

/// A `--- `/`+++ ` header's path: `diff -u` appends `\t<timestamp>`, and a
/// CRLF patch can leave a `\r`.
fn header_path(header: &str) -> &str {
    let header = header.trim_end_matches('\r');
    header.split('\t').next().unwrap_or(header)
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

    /// A header with no closing `@@` is not a header; inside a file's
    /// section it is a malformed diff, not a line to skip with its body.
    #[test]
    fn an_unclosed_hunk_header_is_an_error() {
        assert_eq!(HunkHeader::parse("@@ -1 +1"), None);
        assert_eq!(HunkHeader::parse("@@ -1 +1 fn x() @@"), None);
        let err = ParsedDiff::parse("--- a/x.rs\n+++ b/x.rs\n@@ -1 +1\n-a\n+b\n")
            .expect_err("an unclosed header is malformed");
        assert_eq!((err.line, err.file.as_str()), (3, "x.rs"), "{err}");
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
                (err.line, err.hunk_line, err.file.as_str()),
                (line, 3, "x.rs"),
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
        let cases = [
            (
                head.to_string(),
                5,
                "the diff ends with 1 old-side and 2 new-side",
            ),
            (
                format!("{head}diff --git a/y b/y\n"),
                5,
                "the hunk ends with 1 old-side and 2 new-side",
            ),
            (
                format!("{head}--- a/y.rs\n+++ b/y.rs\n@@ -1 +1 @@\n-p\n+q\n"),
                5,
                "the hunk ends with 1 old-side and 2 new-side",
            ),
            (
                format!("{head}-b\n-c\n"),
                6,
                "more lines than its header declares (0 old-side and 2 new-side left)",
            ),
        ];
        for (diff, line, reason) in cases {
            let err = ParsedDiff::parse(&diff).expect_err(&diff);
            assert_eq!(
                (err.line, err.hunk_line, err.file.as_str()),
                (line, 3, "x.rs"),
                "{err}"
            );
            assert!(err.to_string().contains(reason), "{err}");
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
