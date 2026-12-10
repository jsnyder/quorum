//! Diff-first review input.
//!
//! With `--diff-file`, each axis used to receive the whole file (a 260 KB
//! `main.rs` cost ~64k tokens per axis per review) while the diff itself was
//! never shown: the parser keeps only new-side line ranges. This module
//! renders a *focused view*: the enclosing function of every changed range
//! (or the range plus context when no function contains it), with absolute
//! line numbers on every line and omitted regions marked, followed by the
//! file's unified-diff hunks so the model sees the actual edit, deletions
//! included. If the view would keep most of the file anyway, [`diff_view`]
//! sends the whole file instead, still followed by the hunks (or, for a new
//! file, a note that every line is added): every view says what changed
//! (#762).

use crate::diff::ParsedDiff;

/// Lines of context kept around a changed range that no function contains.
pub const DEFAULT_CONTEXT_LINES: u32 = 20;
/// Above this fraction of the file kept, a focused view is not worth the
/// elision markers; send the whole file.
pub const MAX_KEPT_FRACTION: f64 = 0.6;
/// Hunk text is bounded so a mass rename cannot blow the prompt up: by
/// line count and, because one line can be a megabyte, by bytes.
pub const MAX_HUNK_LINES: usize = 400;
pub const MAX_HUNK_BYTES: usize = 64 * 1024;

/// What follows the code to say what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeNote {
    /// The file's unified-diff hunks.
    Hunks,
    /// Only the changed line numbers: the diff's ranges name lines in this
    /// file, but no hunk text could be cut out for it.
    LineList,
}

/// The shape of a view, and what it says about the change. A new file is
/// always whole and never followed by a diff, so that is a variant of its
/// own rather than a flag that could contradict the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    /// The enclosing functions of the change, omitted regions marked.
    Focused(ChangeNote),
    /// Every line of the file.
    Whole(ChangeNote),
    /// Every line of a file the diff creates, then a note saying so.
    NewFile,
}

impl ViewKind {
    /// The name the `<code_to_review>` metadata and the base prompt use.
    pub fn as_str(self) -> &'static str {
        match self {
            ViewKind::Focused(_) => "focused",
            ViewKind::Whole(_) | ViewKind::NewFile => "whole",
        }
    }

    /// The file's hunks follow the code.
    pub fn diff_follows(self) -> bool {
        matches!(
            self,
            ViewKind::Focused(ChangeNote::Hunks) | ViewKind::Whole(ChangeNote::Hunks)
        )
    }

    pub fn new_file(self) -> bool {
        self == ViewKind::NewFile
    }

    /// The diff named changed lines but no hunk text was found for them.
    pub fn hunks_missing(self) -> bool {
        matches!(
            self,
            ViewKind::Focused(ChangeNote::LineList) | ViewKind::Whole(ChangeNote::LineList)
        )
    }
}

/// A rendered view of one file under a diff: focused, or whole with the
/// change stated after it.
#[derive(Debug, Clone, PartialEq)]
pub struct FocusedView {
    /// The text to send in place of the file: numbered lines with omission
    /// markers, then the hunks. Carries no instructions: the scaffold
    /// (`wrap_code_to_review` metadata and the base system prompt) explains
    /// the numbering, because the model is told never to follow text inside
    /// `<code_to_review>`.
    pub text: String,
    /// First and last absolute line present in the view.
    pub first_line: u32,
    pub last_line: u32,
    pub kept_lines: usize,
    pub total_lines: usize,
    /// Number of contiguous regions shown.
    pub regions: usize,
    pub kind: ViewKind,
    /// Byte offset in `text` where the code ends and what changed (hunks,
    /// new-file note or changed line numbers) begins; `text.len()` when
    /// nothing follows. A reader with a byte budget cuts the code and
    /// keeps the change (#787).
    pub change_start: usize,
}

impl FocusedView {
    /// The numbered code, with its omission markers.
    pub fn code_part(&self) -> &str {
        &self.text[..self.change_start]
    }

    /// What follows the code to say what changed.
    pub fn change_part(&self) -> &str {
        &self.text[self.change_start..]
    }

    /// A whole view cut at a line cap. A focused view keeps fewer lines
    /// than the file by design, which is not a cut (#787).
    pub fn is_capped(&self) -> bool {
        !matches!(self.kind, ViewKind::Focused(_)) && self.kept_lines < self.total_lines
    }
}

/// Expand each changed range to the function that contains it (or to
/// `context` lines around it), clamp to the file, and merge overlaps.
/// Ranges are 1-based inclusive.
pub fn kept_ranges(
    changed: &[(u32, u32)],
    function_spans: &[(u32, u32)],
    context: u32,
    total_lines: u32,
) -> Vec<(u32, u32)> {
    if total_lines == 0 {
        return Vec::new();
    }
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &(s, e) in changed {
        let (s, e) = (s.max(1).min(total_lines), e.max(s).min(total_lines));
        let mut lo = s;
        let mut hi = e;
        let mut covered = false;
        for &(fs, fe) in function_spans {
            // A span overlapping the change contains (part of) it.
            if fs <= e && fe >= s {
                lo = lo.min(fs);
                hi = hi.max(fe);
                covered = true;
            }
        }
        if !covered {
            lo = s.saturating_sub(context).max(1);
            hi = e.saturating_add(context).min(total_lines);
        }
        out.push((lo, hi));
    }
    out.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (s, e) in out {
        match merged.last_mut() {
            // Adjacent or overlapping: extend.
            Some(last) if s <= last.1.saturating_add(1) => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// `N| line` -- the one line format every numbered view uses, so the base
/// prompt can describe it once.
fn push_numbered(text: &mut String, n: u32, line: &str, width: usize) {
    text.push_str(&format!("{:>width$}| {}\n", n, line));
}

/// The whole of `source` with every line prefixed by its absolute number
/// (#652). Without this the model counts lines itself from inside a fenced
/// block and anchors findings a few lines early; the focused view has
/// always been numbered, so this makes the two inputs agree.
pub fn number_lines(source: &str) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let width = lines.len().max(1).to_string().len();
    let mut text = String::with_capacity(source.len() + lines.len() * (width + 2));
    for (i, line) in lines.iter().enumerate() {
        push_numbered(&mut text, i as u32 + 1, line, width);
    }
    text
}

/// Render the focused view, or `None` when the view would keep more than
/// [`MAX_KEPT_FRACTION`] of the file (send the whole file instead) or when
/// nothing is changed. Callers go through [`diff_view`], which keeps the
/// change on the fallback too.
fn focus_source(
    source: &str,
    changed: &[(u32, u32)],
    function_spans: &[(u32, u32)],
    hunks: Option<&str>,
) -> Option<FocusedView> {
    let lines: Vec<&str> = source.lines().collect();
    let total = lines.len();
    if total == 0 || changed.is_empty() {
        return None;
    }
    let ranges = kept_ranges(changed, function_spans, DEFAULT_CONTEXT_LINES, total as u32);
    let kept: usize = ranges.iter().map(|(s, e)| (e - s + 1) as usize).sum();
    if kept == 0 || (kept as f64) > MAX_KEPT_FRACTION * (total as f64) {
        return None;
    }
    let width = total.to_string().len();
    let mut text = String::new();
    let mut cursor: u32 = 1;
    for &(s, e) in &ranges {
        if s > cursor {
            text.push_str(&format!(
                "... lines {}-{} omitted (unchanged) ...\n",
                cursor,
                s - 1
            ));
        }
        for n in s..=e {
            push_numbered(&mut text, n, lines[(n - 1) as usize], width);
        }
        cursor = e + 1;
    }
    if (cursor as usize) <= total {
        text.push_str(&format!(
            "... lines {}-{} omitted (unchanged) ...\n",
            cursor, total
        ));
    }
    let change_start = text.len();
    push_change_note(&mut text, changed, hunks);
    let note = if hunks.is_some() {
        ChangeNote::Hunks
    } else {
        ChangeNote::LineList
    };
    Some(FocusedView {
        text,
        first_line: ranges[0].0,
        last_line: ranges[ranges.len() - 1].1,
        kept_lines: kept,
        total_lines: total,
        regions: ranges.len(),
        kind: ViewKind::Focused(note),
        change_start,
    })
}

const DIFF_HEADER: &str = "\n===== unified diff for this file (- removed, + added) =====\n";
const NEW_FILE_NOTE: &str = "\n===== new file: every line above is added =====\n";

/// Append what changed after the code: the hunks when there are any, else
/// the changed line numbers, so no view passes for one without a change.
fn push_change_note(text: &mut String, changed: &[(u32, u32)], hunks: Option<&str>) {
    match hunks {
        Some(h) => {
            text.push_str(DIFF_HEADER);
            text.push_str(h);
            if !h.ends_with('\n') {
                text.push('\n');
            }
        }
        None if !changed.is_empty() => {
            let list = changed
                .iter()
                .map(|&(s, e)| {
                    if s == e {
                        s.to_string()
                    } else {
                        format!("{s}-{e}")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "\n===== changed lines (no diff text found for this file): {list} =====\n"
            ));
        }
        None => {}
    }
}

/// The view the axes receive for a file under a diff (#762): the focused
/// view when [`focus_source`] renders one, otherwise the whole file,
/// numbered, followed by the same diff section. For a new file the hunks
/// would repeat every line with a `+`, so a one-line note replaces them.
/// When the diff's ranges name changed lines but no hunk text was found,
/// the changed line numbers follow instead ([`ViewKind::hunks_missing`]);
/// the caller announces that. The hunks are already bounded by
/// [`hunks_for_file`].
///
/// `None` only when the diff says nothing about the file: no changed line
/// and no hunk text.
///
/// `whole_cap` bounds the lines of code a whole view shows (see
/// [`whole_view`]); a focused view is already cut to the change.
pub fn diff_view(
    source: &str,
    changed: &[(u32, u32)],
    function_spans: &[(u32, u32)],
    hunks: Option<&FileHunks>,
    whole_cap: Option<usize>,
) -> Option<FocusedView> {
    let hunk_text = hunks.map(|h| h.text.as_str());
    if let Some(view) = focus_source(source, changed, function_spans, hunk_text) {
        return Some(view);
    }
    whole_view(source, changed, hunks, whole_cap)
}

/// The whole file, numbered, followed by what changed: the hunks, the
/// new-file note, or the changed line numbers, exactly as [`diff_view`]'s
/// fallback renders them. For a reader that must see every line (the
/// judge rules on findings anywhere in the file, #767).
///
/// With `cap`, only the first `cap` lines of code are shown, then a marker
/// for the rest; what changed still follows in full (the hunks are bounded
/// by [`hunks_for_file`]). `kept_lines < total_lines` tells the caller the
/// view was cut, so it can say so (#767).
///
/// `None` only when the diff says nothing about the file.
pub fn whole_view(
    source: &str,
    changed: &[(u32, u32)],
    hunks: Option<&FileHunks>,
    cap: Option<usize>,
) -> Option<FocusedView> {
    let hunk_text = hunks.map(|h| h.text.as_str());
    if changed.is_empty() && hunks.is_none() {
        return None;
    }
    let total = source.lines().count();
    let shown = cap.map_or(total, |c| total.min(c.max(1)));
    let mut text = if shown < total {
        // Numbered here, line by line: rejoining the head and numbering it
        // would lose a blank last line (CodeRabbit on #787).
        let width = shown.to_string().len();
        let mut t = String::new();
        for (i, line) in source.lines().take(shown).enumerate() {
            push_numbered(
                &mut t,
                u32::try_from(i + 1).unwrap_or(u32::MAX),
                line,
                width,
            );
        }
        t.push_str(&format!(
            "... lines {}-{} omitted (over the review line cap) ...\n",
            shown + 1,
            total
        ));
        t
    } else {
        number_lines(source)
    };
    let change_start = text.len();
    let kind = match hunks {
        Some(h) if h.creates_file => {
            text.push_str(NEW_FILE_NOTE);
            ViewKind::NewFile
        }
        Some(_) => ViewKind::Whole(ChangeNote::Hunks),
        None => ViewKind::Whole(ChangeNote::LineList),
    };
    if kind != ViewKind::NewFile {
        push_change_note(&mut text, changed, hunk_text);
    }
    Some(FocusedView {
        text,
        first_line: 1,
        last_line: u32::try_from(shown.max(1)).unwrap_or(u32::MAX),
        kept_lines: shown,
        total_lines: total,
        // An emptied file has no line to show, so no region either.
        regions: usize::from(total > 0),
        kind,
        change_start,
    })
}

/// One file's part of a diff, as [`hunks_for_file`] cuts it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHunks {
    /// The `@@` headers and body lines, capped.
    pub text: String,
    /// The file's header says the diff creates it (`new file mode`, or
    /// `--- /dev/null`). Not inferred from `@@ -0,0` hunks: with `-U0`, a
    /// line prepended to an existing file has that header too.
    pub creates_file: bool,
}

/// The hunk lines (`@@` headers and `-`/`+`/` ` body lines) of every
/// section of `diff` whose path satisfies `matches`, bounded by
/// [`MAX_HUNK_LINES`] and [`MAX_HUNK_BYTES`], and whether a matching
/// section's header says the diff creates the file. `Ok(None)` when no
/// matching file contributed hunk text (a file absent from the diff, or
/// present with a binary or empty section). Read off the same
/// [`ParsedDiff`] as the changed ranges, so the two agree on every file
/// (#769).
///
/// Every line shown is taken from a whole file redacted before anything is
/// cut (#787): `+` and context lines from `source` (the file under review,
/// the diff's new side), `-` lines from the old file, rebuilt by applying
/// the hunks to `source` in reverse. Redacting hunks as text failed
/// repeatedly: a key or a credential split across hunks, or across a hunk
/// edge, matches no pattern in any one of them.
///
/// `Err` when the diff does not match `source` (a stale `--diff-file`):
/// the old file cannot be rebuilt, so the hunks cannot be redacted, and
/// they are not sent. The message names a line number, never its text.
pub fn hunks_for_file(
    diff: &ParsedDiff,
    matches: &dyn Fn(&str) -> bool,
    source: &str,
) -> Result<Option<FileHunks>, String> {
    let sections: Vec<&crate::diff::DiffSection> =
        diff.sections.iter().filter(|s| matches(&s.path)).collect();
    let creates_file = sections.iter().any(|s| s.creates_file);
    let hunks: Vec<&crate::diff::Hunk> = sections.iter().flat_map(|s| &s.hunks).collect();
    if hunks.is_empty() {
        return Ok(None);
    }
    let rendered = redacted_hunks(&hunks, source)?;
    Ok(cap_hunks(&rendered, creates_file))
}

/// Where a hunk body line's text comes from in the two redacted files.
enum LineFrom {
    /// Context: both files (new line index, old line index).
    Both(usize, usize),
    New(usize),
    Old(usize),
    /// `\ No newline at end of file`: fixed text.
    Marker,
}

/// The hunks' lines, each taken from the redacted old or new file (see
/// [`hunks_for_file`]), prefixes and `@@` lines kept.
fn redacted_hunks(hunks: &[&crate::diff::Hunk], source: &str) -> Result<Vec<Vec<String>>, String> {
    let new_raw: Vec<&str> = source.lines().collect();
    let same = |file: &str, diff: &str| file.trim_end_matches('\r') == diff.trim_end_matches('\r');
    // Rebuild the old file: copy the unchanged stretches of `source`, and
    // each hunk's context and `-` lines in place of its context and `+`.
    let mut old_raw: Vec<&str> = Vec::with_capacity(new_raw.len());
    let mut cursor = 0usize;
    let mut sources: Vec<Vec<LineFrom>> = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        let h = hunk.header;
        // A pure deletion's header names the new line *before* the gap.
        let start = if h.new_count == 0 {
            h.new_start as usize
        } else {
            (h.new_start as usize).saturating_sub(1)
        };
        if start < cursor || start > new_raw.len() {
            return Err(format!(
                "the diff does not match this file: a hunk starts at line {} (hunks out of order or past the end of the file); regenerate the diff against the files under review",
                h.new_start
            ));
        }
        old_raw.extend_from_slice(&new_raw[cursor..start]);
        cursor = start;
        let mut from = Vec::with_capacity(hunk.lines.len());
        for line in hunk.lines.iter().skip(1) {
            if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('+')) {
                if !new_raw.get(cursor).is_some_and(|l| same(l, rest)) {
                    return Err(format!(
                        "the diff does not match this file at line {}; regenerate the diff against the files under review",
                        cursor + 1
                    ));
                }
                if line.starts_with(' ') {
                    old_raw.push(new_raw[cursor]);
                    from.push(LineFrom::Both(cursor, old_raw.len() - 1));
                } else {
                    from.push(LineFrom::New(cursor));
                }
                cursor += 1;
            } else if let Some(rest) = line.strip_prefix('-') {
                old_raw.push(rest);
                from.push(LineFrom::Old(old_raw.len() - 1));
            } else {
                from.push(LineFrom::Marker);
            }
        }
        sources.push(from);
    }
    old_raw.extend_from_slice(&new_raw[cursor..]);

    let new_red = crate::redact::redact_keeping_lines(&new_raw.join("\n"));
    let new_red: Vec<&str> = new_red.split('\n').collect();
    let old_red = crate::redact::redact_keeping_lines(&old_raw.join("\n"));
    let old_red: Vec<&str> = old_red.split('\n').collect();
    let pick = |red: &[&str], i: usize| red.get(i).copied().unwrap_or("[REDACTED]").to_string();
    // A redacted old line, if it is what git put after an `@@` line as the
    // hunk's heading (the nearest preceding line that looks like a
    // definition: inside a key, a key line), must not go out there either.
    let redacted_old: std::collections::HashSet<&str> = old_raw
        .iter()
        .zip(&old_red)
        .filter(|(raw, red)| raw != red)
        .map(|(raw, _)| raw.trim())
        .collect();

    Ok(hunks
        .iter()
        .zip(&sources)
        .map(|(hunk, from)| {
            let mut lines = Vec::with_capacity(hunk.lines.len());
            lines.push(header_without_secret(&hunk.lines[0], &redacted_old));
            for (line, f) in hunk.lines.iter().skip(1).zip(from) {
                lines.push(match *f {
                    LineFrom::Both(n, o) => {
                        // Redacted in either file, it is redacted.
                        let old = pick(&old_red, o);
                        if old == old_raw[o] {
                            format!(" {}", pick(&new_red, n))
                        } else {
                            format!(" {old}")
                        }
                    }
                    LineFrom::New(n) => format!("+{}", pick(&new_red, n)),
                    LineFrom::Old(o) => format!("-{}", pick(&old_red, o)),
                    LineFrom::Marker => line.clone(),
                });
            }
            lines
        })
        .collect())
}

/// The `@@` line with its heading replaced when the heading is a line the
/// old file's redaction took.
fn header_without_secret(header: &str, redacted_old: &std::collections::HashSet<&str>) -> String {
    let Some(close) = header.get(2..).and_then(|r| r.find("@@")).map(|i| i + 2) else {
        return header.to_string();
    };
    let heading = header[close + 2..].trim();
    if !heading.is_empty() && redacted_old.contains(heading) {
        format!("{} [REDACTED]", &header[..close + 2])
    } else {
        header.to_string()
    }
}

/// The rendered hunks, bounded by [`MAX_HUNK_LINES`] and
/// [`MAX_HUNK_BYTES`], with a marker saying how much was dropped.
fn cap_hunks(hunks: &[Vec<String>], creates_file: bool) -> Option<FileHunks> {
    let mut out = String::new();
    let mut emitted = 0usize;
    let mut truncated = false;
    // Past the cap the scan goes on, counting what this file loses, so the
    // marker can say how much is missing rather than only where it stopped.
    let mut dropped_lines = 0usize;
    let mut dropped_hunks = 0usize;
    for lines in hunks {
        for (i, line) in lines.iter().enumerate() {
            if truncated || emitted >= MAX_HUNK_LINES || out.len() + line.len() + 1 > MAX_HUNK_BYTES
            {
                // A cut inside a hunk loses the rest of that hunk too.
                if i == 0 || !truncated {
                    dropped_hunks += 1;
                }
                truncated = true;
                dropped_lines += 1;
                continue;
            }
            out.push_str(line);
            out.push('\n');
            emitted += 1;
        }
    }
    if out.is_empty() {
        return None;
    }
    if truncated {
        let hunks = if dropped_hunks == 1 { "hunk" } else { "hunks" };
        out.push_str(&format!(
            "... diff truncated after {emitted} lines: {dropped_lines} more lines in {dropped_hunks} {hunks} not shown ({MAX_HUNK_LINES} lines / {MAX_HUNK_BYTES} bytes cap) ...\n"
        ));
    }
    Some(FileHunks {
        text: out,
        creates_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(n: usize) -> String {
        (1..=n)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    #[test]
    fn kept_ranges_uses_enclosing_function_and_merges_neighbours() {
        // Change at 12 sits inside fn 10-30; change at 31 has no fn, gets context.
        let r = kept_ranges(&[(12, 12), (31, 31)], &[(10, 30), (50, 60)], 5, 100);
        // 10-30 and 26-36 overlap -> one merged region.
        assert_eq!(r, vec![(10, 36)]);
    }

    #[test]
    fn kept_ranges_context_is_clamped_to_the_file() {
        let r = kept_ranges(&[(2, 2), (99, 100)], &[], 20, 100);
        assert_eq!(r, vec![(1, 22), (79, 100)]);
    }

    #[test]
    fn focus_numbers_lines_absolutely_and_marks_omissions() {
        let src = numbered(100);
        let v = focus_source(&src, &[(50, 51)], &[(45, 55)], None).unwrap();
        assert!(v.text.contains("... lines 1-44 omitted (unchanged) ..."));
        assert!(v.text.contains(" 45| line 45"));
        assert!(v.text.contains(" 55| line 55"));
        assert!(!v.text.contains("| line 44"), "line 44 must be omitted");
        assert!(v.text.contains("... lines 56-100 omitted (unchanged) ..."));
        assert_eq!(
            (v.first_line, v.last_line, v.kept_lines, v.total_lines),
            (45, 55, 11, 100)
        );
    }

    #[test]
    fn focus_falls_back_to_whole_file_when_most_of_it_is_kept() {
        let src = numbered(100);
        // 70 of 100 lines would be kept: above the fraction, so no view.
        assert!(focus_source(&src, &[(1, 70)], &[], None).is_none());
        // Nothing changed: nothing to focus.
        assert!(focus_source(&src, &[], &[], None).is_none());
    }

    #[test]
    fn focus_appends_hunks_after_the_code() {
        let src = numbered(100);
        let v = focus_source(
            &src,
            &[(50, 50)],
            &[],
            Some("@@ -50,1 +50,1 @@\n-old\n+line 50\n"),
        )
        .unwrap();
        let code_end = v
            .text
            .find("===== unified diff")
            .expect("diff header present");
        let hunk = v.text.find("+line 50").expect("hunk body present");
        assert!(hunk > code_end, "hunks come after the code");
    }

    fn parsed(diff: &str) -> ParsedDiff {
        ParsedDiff::parse(diff).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The capping and path matching of [`hunks_for_file`] over the hunks'
    /// own lines, for tests of those alone (no file to redact against).
    fn raw_hunks(diff: &ParsedDiff, matches: &dyn Fn(&str) -> bool) -> Option<FileHunks> {
        let sections: Vec<_> = diff.sections.iter().filter(|s| matches(&s.path)).collect();
        let creates_file = sections.iter().any(|s| s.creates_file);
        let lines: Vec<Vec<String>> = sections
            .iter()
            .flat_map(|s| &s.hunks)
            .map(|h| h.lines.clone())
            .collect();
        cap_hunks(&lines, creates_file)
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,3 @@\n fn a() {\n+    x();\n }\ndiff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -5,1 +5,1 @@\n-old\n+new\n";

    #[test]
    fn hunks_for_file_returns_only_that_files_hunks() {
        let h = raw_hunks(&parsed(DIFF), &|p| p == "src/b.rs").unwrap().text;
        assert_eq!(h, "@@ -5,1 +5,1 @@\n-old\n+new\n");
        assert!(raw_hunks(&parsed(DIFF), &|p| p == "src/zzz.rs").is_none());
    }

    #[test]
    fn hunks_for_file_is_bounded() {
        let mut big = String::from("--- a/x.rs\n+++ b/x.rs\n@@ -0,0 +1,1000 @@\n");
        for i in 0..1000 {
            big.push_str(&format!("+l{i}\n"));
        }
        let h = raw_hunks(&parsed(&big), &|_| true).unwrap().text;
        assert_eq!(h.lines().count(), MAX_HUNK_LINES + 1);
        assert!(h.contains(&format!("... diff truncated after {MAX_HUNK_LINES} lines")));
    }

    #[test]
    fn hunks_for_file_is_bounded_by_bytes_too() {
        let big_line = "+".to_string() + &"x".repeat(MAX_HUNK_BYTES);
        let diff = format!("--- a/x.rs\n+++ b/x.rs\n@@ -0,0 +1,2 @@\n+first\n{big_line}\n");
        let h = raw_hunks(&parsed(&diff), &|_| true).unwrap().text;
        assert!(
            h.len() < MAX_HUNK_BYTES + 200,
            "one oversized line must not blow the cap"
        );
        assert!(h.contains("... diff truncated after 2 lines"), "{h}");
    }

    /// A removed SQL comment `-- x` renders as `--- x`; an added `++ b/y`
    /// renders as `+++ b/y`. Neither is a header, and dropping the rest of
    /// the hunk on them lost the edit the model was meant to see.
    #[test]
    fn hunks_for_file_keeps_body_lines_that_look_like_headers() {
        let diff = "--- a/q.sql\n+++ b/q.sql\n@@ -1,3 +1,3 @@\n-- select\n--- old comment\n+++ b/not a header\n index_line_kept\n+select 1;\n";
        let h = raw_hunks(&parsed(diff), &|p| p == "q.sql").unwrap().text;
        assert!(h.contains("--- old comment"), "removed line kept: {h}");
        assert!(h.contains("+++ b/not a header"), "added line kept: {h}");
        assert!(h.contains("+select 1;"), "hunk continues to its end: {h}");
        // And a second file after a real header is still separated.
        let two = format!(
            "{diff}diff --git a/z.rs b/z.rs\n--- a/z.rs\n+++ b/z.rs\n@@ -1,1 +1,1 @@\n-a\n+b\n"
        );
        assert!(
            !raw_hunks(&parsed(&two), &|p| p == "q.sql")
                .unwrap()
                .text
                .contains("+b")
        );
        assert_eq!(
            raw_hunks(&parsed(&two), &|p| p == "z.rs").unwrap().text,
            "@@ -1,1 +1,1 @@\n-a\n+b\n"
        );
    }

    /// Plain `diff -u` output has no `diff --git` separator: the next file's
    /// `--- a/..` header follows the last body line directly. The hunk's own
    /// counts say where it ends, so the header is not swallowed as body.
    #[test]
    fn hunks_for_file_separates_files_without_diff_git_lines() {
        let diff = "--- a/src/first.rs\n+++ b/src/first.rs\n@@ -10,5 +9,0 @@\n-removed one\n-r2\n-r3\n-r4\n-r5\n--- a/src/last.rs\n+++ b/src/last.rs\n@@ -3,2 +2,0 @@\n-removed two\n-r7\n";
        assert_eq!(
            raw_hunks(&parsed(diff), &|p| p == "src/first.rs")
                .unwrap()
                .text,
            "@@ -10,5 +9,0 @@\n-removed one\n-r2\n-r3\n-r4\n-r5\n"
        );
        assert_eq!(
            raw_hunks(&parsed(diff), &|p| p == "src/last.rs")
                .unwrap()
                .text,
            "@@ -3,2 +2,0 @@\n-removed two\n-r7\n"
        );
    }

    /// #762: a file over the kept fraction used to go as a bare numbered
    /// file, so the model never learned what changed. The whole-file view
    /// still carries the hunks, after the code, as the focused view does.
    #[test]
    fn whole_file_fallback_carries_the_hunks_after_the_code() {
        let src = numbered(100);
        let hunks = "@@ -1,70 +1,70 @@\n-old 1\n+line 1\n";
        let v = diff_view(&src, &[(1, 70)], &[], Some(&edit(hunks)), None).expect("a view");
        assert_eq!(v.kind, ViewKind::Whole(ChangeNote::Hunks));
        assert!(v.text.contains("  1| line 1\n"), "{}", v.text);
        assert!(v.text.contains("100| line 100\n"), "{}", v.text);
        assert!(!v.text.contains("omitted"), "{}", v.text);
        let code_end = v.text.find("100| line 100").unwrap();
        let header = v
            .text
            .find("===== unified diff for this file (- removed, + added) =====")
            .expect("diff header present");
        assert!(header > code_end, "hunks come after the code");
        assert!(v.text.ends_with(hunks), "{}", v.text);
        assert!(v.kind.diff_follows() && !v.kind.new_file());
        assert_eq!(
            (v.first_line, v.last_line, v.kept_lines, v.total_lines),
            (1, 100, 100, 100)
        );
    }

    /// A new file is one hunk of `+` lines: repeating it as a diff doubles
    /// the prompt to say "everything". Say so instead.
    #[test]
    fn new_file_says_every_line_is_added_instead_of_repeating_the_diff() {
        let src = numbered(5);
        let hunks = "@@ -0,0 +1,5 @@\n+line 1\n+line 2\n+line 3\n+line 4\n+line 5\n";
        let v = diff_view(&src, &[(1, 5)], &[], Some(&created(hunks)), None).expect("a view");
        assert_eq!(v.kind, ViewKind::NewFile);
        assert!(v.kind.new_file() && !v.kind.diff_follows());
        assert!(v.text.contains("5| line 5\n"), "{}", v.text);
        assert!(
            v.text
                .ends_with("\n===== new file: every line above is added =====\n"),
            "{}",
            v.text
        );
        assert!(!v.text.contains("unified diff"), "{}", v.text);
        assert!(!v.text.contains("+line 1"), "{}", v.text);
    }

    /// A deletion-only hunk leaves no new-side line to focus on; the
    /// deletion is still the change, so it still goes.
    #[test]
    fn deletion_only_change_sends_the_whole_file_with_its_hunks() {
        let src = numbered(20);
        let hunks = "@@ -10,2 +9,0 @@\n-gone 1\n-gone 2\n";
        let v = diff_view(&src, &[], &[], Some(&edit(hunks)), None).expect("a view");
        assert_eq!(v.kind, ViewKind::Whole(ChangeNote::Hunks));
        assert!(v.kind.diff_follows() && !v.kind.new_file());
        assert!(v.text.ends_with(hunks), "{}", v.text);
    }

    #[test]
    fn diff_view_keeps_the_focused_view_when_it_is_small() {
        let src = numbered(100);
        let hunks = "@@ -50,1 +50,1 @@\n-old\n+line 50\n";
        let v = diff_view(&src, &[(50, 50)], &[(45, 55)], Some(&edit(hunks)), None).unwrap();
        assert_eq!(v.kind, ViewKind::Focused(ChangeNote::Hunks));
        assert_eq!(
            Some(v),
            focus_source(&src, &[(50, 50)], &[(45, 55)], Some(hunks))
        );
    }

    /// A change that empties the file: the view has no line to show, so it
    /// claims no region and keeps nothing. `line_range` stays `(1, 1)`, the
    /// convention the plain whole-file path already uses for an empty file.
    #[test]
    fn emptied_file_view_claims_no_region() {
        let hunks = "@@ -1,2 +0,0 @@\n-a\n-b\n";
        let v = diff_view("", &[], &[], Some(&edit(hunks)), None).expect("a view");
        assert_eq!(v.kind, ViewKind::Whole(ChangeNote::Hunks));
        assert_eq!((v.regions, v.kept_lines, v.total_lines), (0, 0, 0));
        assert!(v.text.ends_with(hunks), "{}", v.text);
    }

    #[test]
    fn diff_view_is_none_when_the_diff_says_nothing_about_the_file() {
        assert!(diff_view(&numbered(10), &[], &[], None, None).is_none());
        assert!(whole_view(&numbered(10), &[], None, None).is_none());
    }

    /// A key line for the fixtures: base64-shaped and distinctive.
    fn key_line(i: usize) -> String {
        format!("KEYBODY{i:03}{}", "Ab9+/".repeat(11))
    }

    /// The hunks of `diff` for `source`, as change_view gets them.
    fn shown(diff: &str, source: &str) -> String {
        hunks_for_file(&parsed(diff), &|_| true, source)
            .expect("the diff matches the file")
            .expect("hunk text")
            .text
    }

    /// Codex on #787: a multiline credential removed and replaced with a
    /// line inserted before the new one. The old value is in no file on
    /// disk, and the hunk's `-` prefixes broke the pattern's whitespace
    /// match; it is taken from the rebuilt old file, redacted whole.
    #[test]
    fn a_replaced_multiline_credential_is_redacted_on_both_sides() {
        let source =
            "fn a() {}\nlet note = 1;\nlet password =\n    \"new-secret-value-xyz\";\nfn b() {}\n";
        let diff = "--- a/c.rs\n+++ b/c.rs\n@@ -2,2 +2,3 @@\n-let password =\n-    \"old-secret-value-xyz\";\n+let note = 1;\n+let password =\n+    \"new-secret-value-xyz\";\n";
        let h = shown(diff, source);
        // Messages carry no fixture text: it is credential-shaped.
        assert!(!h.contains("old-secret-value"), "old value survived");
        assert!(!h.contains("new-secret-value"), "new value survived");
        let prefixes: String = h.lines().skip(1).filter_map(|l| l.chars().next()).collect();
        assert_eq!(prefixes, "--+++", "every line keeps its side");
        assert!(
            h.contains("+let note = 1;\n"),
            "unchanged lines stay as they were"
        );
    }

    /// Codex round 5 on #787: with `-U0`, the keyword and the value of a
    /// replaced credential, an unchanged blank line apart, are two hunks;
    /// no hunk holds both. The old file holds both.
    #[test]
    fn a_credential_split_across_hunks_is_redacted() {
        let source = "fn a() {}\nlet message =\n\n    \"hello world\";\nfn b() {}\n";
        let diff = "--- a/c.rs\n+++ b/c.rs\n@@ -2 +2 @@\n-let password =\n+let message =\n@@ -4 +4 @@\n-    \"old-secret-value-xyz\";\n+    \"hello world\";\n";
        let h = shown(diff, source);
        assert!(!h.contains("old-secret-value"), "old value survived");
        assert!(
            h.contains("+let message =\n") && h.contains("-let password =\n"),
            "the change is shown"
        );
    }

    /// Codex on #787: a zero-context hunk deleting one line inside a key.
    /// The rebuilt old file has the whole key, so its redaction takes the
    /// deleted line; outside any key the line goes as it is.
    #[test]
    fn a_zero_context_deletion_inside_a_key_is_redacted() {
        let mut source = String::from("const K: &str = \"-----BEGIN RSA PRIVATE KEY-----\n");
        for i in 0..100 {
            source.push_str(&key_line(i));
            source.push('\n');
        }
        source.push_str("-----END RSA PRIVATE KEY-----\";\nfn after() {}\n");
        let diff = format!(
            "--- a/k.rs\n+++ b/k.rs\n@@ -52,1 +51,0 @@\n-OLD{}\n",
            key_line(999)
        );
        let h = shown(&diff, &source);
        assert!(!h.contains("KEYBODY"), "in-key deletion: key line survived");
        assert!(h.contains("-[REDACTED]"), "in-key deletion: not redacted");
        let plain = "fn a() {}\nfn b() {}\n";
        let diff = "--- a/p.rs\n+++ b/p.rs\n@@ -2,1 +1,0 @@\n-fn gone() {}\n";
        assert!(
            shown(diff, plain).contains("-fn gone() {}\n"),
            "plain deletion altered"
        );
    }

    /// A diff whose new side is not the file cannot be undone onto it, so
    /// its old side cannot be redacted: an error naming the line.
    #[test]
    fn a_diff_that_does_not_match_the_file_is_an_error() {
        let diff =
            "--- a/c.rs\n+++ b/c.rs\n@@ -1,2 +1,2 @@\n fn a() {}\n-fn old() {}\n+fn new() {}\n";
        let err = hunks_for_file(&parsed(diff), &|_| true, "fn a() {}\nfn other() {}\n")
            .expect_err("mismatch");
        assert!(err.contains("does not match this file at line 2"), "{err}");
        let past = "--- a/c.rs\n+++ b/c.rs\n@@ -9,1 +9,1 @@\n-x\n+y\n";
        assert!(hunks_for_file(&parsed(past), &|_| true, "a\n").is_err());
    }

    /// CodeRabbit on #787: a blank line at the cap was lost (the head was
    /// rejoined and `lines()` dropped the trailing empty one), so the view
    /// showed one line and claimed two.
    #[test]
    fn whole_view_cap_keeps_a_blank_line_at_the_boundary() {
        let src = "a\n\nb\n";
        let hunks = "@@ -3,1 +3,1 @@\n-old\n+b\n";
        let v = whole_view(src, &[(3, 3)], Some(&edit(hunks)), Some(2)).unwrap();
        assert!(
            v.text.starts_with("1| a\n2| \n... lines 3-3 omitted"),
            "{:?}",
            v.text
        );
        assert_eq!((v.kept_lines, v.last_line), (2, 2));
    }

    /// #767: a capped whole view shows the first `cap` lines, marks the
    /// rest, keeps the whole change after it, and reports the cut.
    #[test]
    fn whole_view_cap_cuts_the_code_and_keeps_the_change() {
        let src = numbered(10);
        let hunks = "@@ -9,1 +9,1 @@\n-old\n+line 9\n";
        let v = whole_view(&src, &[(9, 9)], Some(&edit(hunks)), Some(3)).unwrap();
        assert!(v.text.contains("3| line 3\n") && !v.text.contains("| line 4\n"));
        assert!(v.text.contains("... lines 4-10 omitted"), "{}", v.text);
        assert!(v.text.ends_with(hunks), "{}", v.text);
        assert_eq!((v.last_line, v.kept_lines, v.total_lines), (3, 3, 10));
        let uncut = whole_view(&src, &[(9, 9)], Some(&edit(hunks)), Some(10)).unwrap();
        assert_eq!(uncut.kept_lines, uncut.total_lines);
    }

    /// #767: the judge rules on findings anywhere in the file, so it gets
    /// the whole file even where the axes would get a focused view, with
    /// the same change note after it.
    #[test]
    fn whole_view_keeps_every_line_where_diff_view_would_focus() {
        let src = numbered(100);
        let hunks = "@@ -50,1 +50,1 @@\n-old\n+line 50\n";
        let focused = diff_view(&src, &[(50, 50)], &[(45, 55)], Some(&edit(hunks)), None).unwrap();
        assert_eq!(focused.kind, ViewKind::Focused(ChangeNote::Hunks));
        let v = whole_view(&src, &[(50, 50)], Some(&edit(hunks)), None).expect("a view");
        assert_eq!(v.kind, ViewKind::Whole(ChangeNote::Hunks));
        assert!(v.text.contains("  1| line 1\n") && v.text.contains("100| line 100\n"));
        assert!(!v.text.contains("omitted"), "{}", v.text);
        assert!(v.text.ends_with(hunks), "{}", v.text);
        let created_view = whole_view(&src, &[(1, 100)], Some(&created(hunks)), None).unwrap();
        assert_eq!(created_view.kind, ViewKind::NewFile);
        let listed = whole_view(&src, &[(50, 50)], None, None).unwrap();
        assert_eq!(listed.kind, ViewKind::Whole(ChangeNote::LineList));
    }

    fn edit(text: &str) -> FileHunks {
        FileHunks {
            text: text.to_string(),
            creates_file: false,
        }
    }

    fn created(text: &str) -> FileHunks {
        FileHunks {
            text: text.to_string(),
            creates_file: true,
        }
    }

    /// Creation is read off the file header, not the hunk counts: with
    /// `git diff -U0`, prepending a line to an existing file is also
    /// `@@ -0,0 +1 @@`.
    #[test]
    fn hunks_for_file_reads_creation_from_the_file_header() {
        let prepend = "diff --git a/x.rs b/x.rs\nindex 1..2 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -0,0 +1 @@\n+// header\n";
        let h = raw_hunks(&parsed(prepend), &|p| p == "x.rs").unwrap();
        assert!(!h.creates_file, "a -U0 prepend is an edit");
        let git_new = "diff --git a/x.rs b/x.rs\nnew file mode 100644\nindex 0000000..2\n--- /dev/null\n+++ b/x.rs\n@@ -0,0 +1,2 @@\n+a\n+b\n";
        assert!(
            raw_hunks(&parsed(git_new), &|p| p == "x.rs")
                .unwrap()
                .creates_file
        );
        // Plain `diff -u` has no `new file mode`; `--- /dev/null` says it.
        let plain_new = "--- /dev/null\n+++ b/x.rs\n@@ -0,0 +1 @@\n+a\n";
        assert!(
            raw_hunks(&parsed(plain_new), &|p| p == "x.rs")
                .unwrap()
                .creates_file
        );
        // A new file elsewhere in the diff does not make this one new.
        let two = format!("{git_new}{}", prepend.replace("x.rs", "y.rs"));
        assert!(
            !raw_hunks(&parsed(&two), &|p| p == "y.rs")
                .unwrap()
                .creates_file
        );
        assert!(
            raw_hunks(&parsed(&two), &|p| p == "x.rs")
                .unwrap()
                .creates_file
        );
    }

    /// CodeRabbit on #773: `in_file` survived into the next file's section
    /// when that file was deleted (`+++ /dev/null` is no `+++ b/` line), so
    /// the deleted file's hunks were sent as a.rs's diff. Every section
    /// boundary ends the previous file, with or without `diff --git`.
    #[test]
    fn hunks_for_file_stops_at_a_deleted_files_section() {
        let own = "@@ -1,1 +1,1 @@\n-a\n+b\n";
        let git = format!(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n{own}diff --git a/z.rs b/z.rs\ndeleted file mode 100644\n--- a/z.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-z1\n-z2\n"
        );
        let plain = format!(
            "--- a/a.rs\n+++ b/a.rs\n{own}--- a/z.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-z1\n-z2\n"
        );
        for (name, diff) in [("git", git), ("plain", plain)] {
            let h = raw_hunks(&parsed(&diff), &|p| p == "a.rs").unwrap();
            assert_eq!(h.text, own, "{name}: only a.rs's own hunks");
            assert!(!h.creates_file, "{name}");
        }
    }

    /// Codex on #773: a prepend-only `-U0` change on the whole-file
    /// fallback was labelled a new file and its diff dropped.
    #[test]
    fn prepend_to_an_existing_file_keeps_its_diff() {
        let src = numbered(2);
        let hunks = "@@ -0,0 +1 @@\n+line 1\n";
        let v = diff_view(&src, &[(1, 1)], &[], Some(&edit(hunks)), None).expect("a view");
        assert_eq!(v.kind, ViewKind::Whole(ChangeNote::Hunks));
        assert!(v.text.ends_with(hunks), "{}", v.text);
    }

    /// The diff names changed lines in the file, but no hunk text could be
    /// cut out for it (nothing of it fit the cap). The view must not
    /// pass for one without a change: it lists the changed lines instead,
    /// and says the diff text is missing.
    #[test]
    fn changed_lines_without_hunk_text_are_listed_in_place_of_the_diff() {
        let whole = diff_view(&numbered(10), &[(2, 3), (7, 7)], &[], None, None).expect("a view");
        assert_eq!(whole.kind, ViewKind::Whole(ChangeNote::LineList));
        assert!(whole.kind.hunks_missing() && !whole.kind.diff_follows());
        assert!(
            whole.text.ends_with(
                "\n===== changed lines (no diff text found for this file): 2-3, 7 =====\n"
            ),
            "{}",
            whole.text
        );
        let focused =
            diff_view(&numbered(100), &[(50, 50)], &[(45, 55)], None, None).expect("a view");
        assert_eq!(focused.kind, ViewKind::Focused(ChangeNote::LineList));
        assert!(
            focused
                .text
                .ends_with("\n===== changed lines (no diff text found for this file): 50 =====\n"),
            "{}",
            focused.text
        );
    }

    /// The cap used to stop at the first line over it and say only how many
    /// lines were kept; the model could not tell a cut at the end of one
    /// hunk from a cut that dropped forty more. It now counts what it
    /// dropped, for this file only.
    #[test]
    fn truncated_hunks_say_how_much_was_dropped() {
        let mut diff = String::from("--- a/x.rs\n+++ b/x.rs\n@@ -1,500 +1,500 @@\n");
        for i in 0..500 {
            diff.push_str(&format!(" l{i}\n"));
        }
        diff.push_str("@@ -900,1 +900,1 @@\n-a\n+b\n@@ -990,1 +990,1 @@\n-c\n+d\n");
        // Another file after the cut: its lines are not this file's loss.
        diff.push_str("--- a/y.rs\n+++ b/y.rs\n@@ -1,1 +1,1 @@\n-e\n+f\n");
        let h = raw_hunks(&parsed(&diff), &|p| p == "x.rs").unwrap().text;
        // Shown: the first header and 399 body lines. Dropped: 101 body
        // lines of hunk one, then hunks two and three (3 lines each).
        assert!(
            h.ends_with(&format!(
                "... diff truncated after {MAX_HUNK_LINES} lines: 107 more lines in 3 hunks not shown ({MAX_HUNK_LINES} lines / {MAX_HUNK_BYTES} bytes cap) ...\n"
            )),
            "{}",
            &h[h.len().saturating_sub(300)..]
        );
    }

    /// #769: an added line whose content is `++ b/src/other.rs` renders as
    /// `+++ b/src/other.rs`. The range parser read it as a file header and
    /// the hunk reader (which counts hunk lengths) as body, so the changed
    /// ranges named a file the hunks never mentioned. One parser now feeds
    /// both: they agree on every file, and no phantom file appears.
    #[test]
    fn ranges_and_hunks_agree_on_a_body_line_that_looks_like_a_header() {
        let own = "@@ -1,1 +1,3 @@\n fn a() {}\n+++ b/src/other.rs\n+@@ -9,9 +9,9 @@\n";
        let diff = format!(
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n{own}diff --git a/src/z.rs b/src/z.rs\n--- a/src/z.rs\n+++ b/src/z.rs\n@@ -4,1 +4,1 @@\n-x\n+y\n"
        );
        let ranges = parsed(&diff).ranges();
        assert_eq!(
            ranges,
            vec![
                ("src/a.rs".to_string(), vec![(1, 3)]),
                ("src/z.rs".to_string(), vec![(4, 4)]),
            ],
            "no phantom file, and a.rs keeps its range"
        );
        for (path, _) in &ranges {
            assert!(
                raw_hunks(&parsed(&diff), &|p| p == path).is_some(),
                "{path}: ranges without hunk text"
            );
        }
        assert_eq!(
            raw_hunks(&parsed(&diff), &|p| p == "src/a.rs")
                .unwrap()
                .text,
            own
        );
        assert!(raw_hunks(&parsed(&diff), &|p| p == "src/other.rs").is_none());
    }

    #[test]
    fn kept_ranges_does_not_overflow_near_u32_max() {
        let r = kept_ranges(&[(u32::MAX - 1, u32::MAX)], &[], 20, u32::MAX);
        assert_eq!(r, vec![(u32::MAX - 21, u32::MAX)]);
    }
}

#[cfg(test)]
mod number_lines_tests {
    use super::number_lines;

    #[test]
    fn numbers_every_line_with_a_width_for_the_total() {
        assert_eq!(number_lines("a\nb\nc\n"), "1| a\n2| b\n3| c\n");
        let ten = (0..10).map(|_| "x\n").collect::<String>();
        let out = number_lines(&ten);
        assert!(out.starts_with(" 1| x\n"), "{out}");
        assert!(out.ends_with("10| x\n"), "{out}");
        assert_eq!(number_lines(""), "");
    }
}
