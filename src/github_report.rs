use crate::finding::{Finding, Severity, Source};
use crate::hydration::DiffRanges;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

const GITHUB_BODY_LIMIT: usize = 60_000;
const REVIEW_BODY_LIMIT: usize = 55_000;

fn truncate_utf8_safe(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

// Matches @mention not preceded by a word char (e.g. not user@example.com).
// Uses a capturing group with an optional non-word boundary prefix character.
static RE_MENTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^a-zA-Z0-9_.])@([a-zA-Z0-9][-a-zA-Z0-9]*)").unwrap());

// Matches #123 not preceded by a word char or dot (e.g. not docs.md#section).
static RE_ISSUE_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^a-zA-Z0-9_.])#(\d+)").unwrap());

static RE_MD_IMAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap());

static RE_HTML_IMG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<img[^>]*>").unwrap());

static RE_HTML_ANCHOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<a[^>]*>(.*?)</a>").unwrap());

static RE_BACKTICK_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(`{3,})").unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostingTarget {
    Inline,
    Body,
}

fn is_line_in_diff_ranges(file_path: &str, line: u32, diff_ranges: &DiffRanges) -> bool {
    for (path, ranges) in diff_ranges {
        if path == file_path {
            return ranges
                .iter()
                .any(|&(start, end)| line >= start && line <= end);
        }
    }
    false
}

pub fn classify_posting_target(
    finding: &Finding,
    file_path: &str,
    diff_ranges: &DiffRanges,
) -> PostingTarget {
    if finding.in_diff != Some(true) {
        return PostingTarget::Body;
    }

    let anchor = finding.anchor_line();
    if !is_line_in_diff_ranges(file_path, anchor, diff_ranges) {
        return PostingTarget::Body;
    }

    // #572: a multiline comment must sit inside ONE contiguous commentable
    // range, not merely have both endpoints commentable.
    //
    // This checked the two endpoints independently. With hunks at 1-5 and
    // 20-25, a finding from 3 to 22 passed: both ends are in the diff and
    // every line between them is not. GitHub rejects that range, and because
    // the comment travels inside the create-review POST it fails the whole
    // review rather than just that finding -- which is why this is a
    // correctness bug and not a cosmetic one.
    //
    // Checking range containment rather than walking the lines keeps this
    // O(ranges) and is the same guarantee: if one range covers both ends it
    // covers everything between them.
    // The posted range is `start_line = line_start` to `line = anchor_line()`,
    // so that is the span to validate -- not `line_start..line_end`, which is
    // merely what decides whether the comment is multiline at all.
    if finding.line_start < anchor {
        let (lo, hi) = (finding.line_start, anchor);
        let spanned_by_one_range = diff_ranges.iter().any(|(path, ranges)| {
            path == file_path && ranges.iter().any(|&(start, end)| start <= lo && hi <= end)
        });
        if !spanned_by_one_range {
            return PostingTarget::Body;
        }
    }

    PostingTarget::Inline
}

pub fn sanitize_for_github(s: &str) -> String {
    // 1. Strip control characters (keep \n, \t)
    let mut out: String = s
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect();

    // 2. Break backtick runs of 3+ by inserting a zero-width space after the second backtick.
    // This prevents them from being interpreted as fenced code block delimiters.
    out = RE_BACKTICK_RUN
        .replace_all(&out, |caps: &regex::Captures| {
            let ticks = &caps[1];
            // Insert a zero-width space (U+200B) after the 2nd backtick to break the fence.
            format!("``\u{200B}{}", &ticks[2..])
        })
        .into_owned();

    // 3. Strip HTML anchors (keep inner text)
    out = RE_HTML_ANCHOR.replace_all(&out, "$1").into_owned();

    // 4. Strip image tags
    out = RE_MD_IMAGE.replace_all(&out, "").into_owned();
    out = RE_HTML_IMG.replace_all(&out, "").into_owned();

    // 5. Neutralize @mentions (but not emails) and #refs (but not URL
    // fragments) by wrapping them in backticks. Group 1 is the non-word
    // prefix char (or empty at start), group 2 is the username or number.
    // Only outside code spans (#911): inside one they are inert already,
    // and the added backticks close the span, which made `@app.route(..)`
    // in a suggested fix a live mention of `@app`.
    out = outside_code_spans(&out, |text| {
        // A backslash before the added backtick would escape it and leave
        // the mention live; a zero-width space after the backslash makes
        // the backslash literal, whatever the length of its run.
        let wrap = |sigil: char| {
            move |c: &regex::Captures| {
                let gap = if &c[1] == "\\" { "\u{200B}" } else { "" };
                format!("{}{gap}`{sigil}{}`", &c[1], &c[2])
            }
        };
        let text = RE_MENTION.replace_all(text, wrap('@'));
        RE_ISSUE_REF.replace_all(&text, wrap('#')).into_owned()
    });

    // 7. Truncate
    truncate_utf8_safe(&mut out, GITHUB_BODY_LIMIT);

    out
}

/// `s` with `f` applied to the text outside its code spans; the spans are
/// kept as they are. A span is a run of backticks up to the next run of the
/// same length in the same paragraph, as GitHub reads it; a run with no
/// such closer is ordinary text, and so is a backtick behind a backslash.
/// A backtick in the text is written escaped, so it stays ordinary text
/// whatever `f` adds after it.
/// Fences do not occur here: `sanitize_for_github` has already broken
/// every run of three or more.
///
/// Reading a stretch as a span when GitHub does not leaves a mention in it
/// live, so the two cases a model's prose reaches are followed: the escape
/// and the blank line. Other block boundaries (a list item, a heading)
/// are not; not fixed here: #913.
fn outside_code_spans(s: &str, f: impl Fn(&str) -> String) -> String {
    static RE_BLANK_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*\n").unwrap());
    let run_len = |at: usize| s[at..].bytes().take_while(|&b| b == b'`').count();
    let escaped = |at: usize| {
        let slashes = s[..at].bytes().rev().take_while(|&b| b == b'\\').count();
        slashes % 2 == 1
    };
    let mut out = String::with_capacity(s.len());
    // `f`'s output for the text before a span, then the span. When `f` put
    // a backtick at the end of the text, a space keeps it from joining the
    // span's opening run: `@a` before a two-backtick span would otherwise
    // make a run of three, which closes nothing, and every span after it
    // would be read differently from here.
    let push_text = |out: &mut String, text: &str, next_is_span: bool| {
        // A backtick left in the text closes nothing, and would pair with
        // the first backtick `f` adds after it: in "a ` b @c" the span
        // would be " b " and `@c` live. Escaped, it is a literal backtick.
        let mut literal = String::with_capacity(text.len());
        let mut slashes = 0usize;
        for c in text.chars() {
            if c == '`' && slashes.is_multiple_of(2) {
                literal.push('\\');
            }
            slashes = if c == '\\' { slashes + 1 } else { 0 };
            literal.push(c);
        }
        let text = literal.as_str();
        let neutralised = f(text);
        let added_backtick = neutralised.ends_with('`') && !text.ends_with('`');
        // The same on the other side: a span just written, then a
        // backtick `f` added at the start of this text.
        if out.ends_with('`') && neutralised.starts_with('`') {
            out.push(' ');
        }
        out.push_str(&neutralised);
        if next_is_span && added_backtick {
            out.push(' ');
        }
    };
    // Start of the text not yet written, and where the search continues.
    let (mut text_start, mut from) = (0, 0);
    // Found once per paragraph, not once per backtick.
    let mut paragraph_end = 0;
    while let Some(open) = s[from..].find('`').map(|i| from + i) {
        if escaped(open) {
            from = open + 1;
            continue;
        }
        let n = run_len(open);
        if open >= paragraph_end {
            paragraph_end = RE_BLANK_LINE.find_at(s, open).map_or(s.len(), |m| m.end());
        }
        let mut search = open + n;
        let close = loop {
            match s[search..paragraph_end].find('`').map(|i| search + i) {
                Some(at) if run_len(at) == n => break Some(at),
                Some(at) => search = at + run_len(at),
                None => break None,
            }
        };
        match close {
            Some(close) => {
                push_text(&mut out, &s[text_start..open], true);
                out.push_str(&s[open..close + n]);
                text_start = close + n;
                from = text_start;
            }
            None => from = open + n,
        }
    }
    push_text(&mut out, &s[text_start..], false);
    out
}

fn severity_icon(sev: &Severity) -> &'static str {
    match sev {
        Severity::Critical | Severity::High => "!",
        Severity::Medium => "~",
        Severity::Low | Severity::Info => "-",
    }
}

fn source_label(source: &Source) -> &str {
    source.provider_name()
}

pub fn render_inline_comment(finding: &Finding, version: &str) -> String {
    let icon = severity_icon(&finding.severity);
    let cat = finding.category.as_str();
    let source = source_label(&finding.source);
    // Cut before sanitising, like the fix: a cut after it can fall inside
    // the backticks put round a mention, or inside a code span, and leave
    // the mention live. The cap also leaves the fix and the evidence their
    // room under GitHub's limit, where a long description used to push
    // them (and the footer) off the end.
    let mut description = finding.description.clone();
    if description.len() > DESCRIPTION_BYTES {
        truncate_utf8_safe(&mut description, DESCRIPTION_BYTES);
        description.push_str("...");
    }
    let mut out = format!(
        "{}\n**{}** {} — `{}`\n\n{}\n\n{}",
        inline_fingerprint_marker(finding),
        icon,
        sanitize_for_github(&finding.title),
        cat,
        sanitize_for_github(&description),
        fix_and_evidence(finding),
    );
    // The footer is written after the last cut (which only an enormous
    // title reaches), so it is always there: it names the model, and
    // `parse_inline` takes the last footer-shaped line. Cut off, a
    // footer-shaped line in the model's own text became the last.
    let footer = format!("*quorum {version} | {source}*");
    truncate_utf8_safe(&mut out, GITHUB_BODY_LIMIT.saturating_sub(footer.len() + 2));
    if !out.ends_with("\n\n") {
        out.push_str("\n\n");
    }
    out.push_str(&footer);
    out
}

/// The most of a description an inline comment shows, in bytes. The
/// sanitiser can double it (a run of three backticks becomes six bytes),
/// which with the fix and the evidence is still under `GITHUB_BODY_LIMIT`.
const DESCRIPTION_BYTES: usize = 20_000;
/// The most of a suggested fix an inline comment shows, in characters.
const FIX_CHARS: usize = 1200;
/// How many evidence excerpts an inline comment shows, and how much of each.
const EVIDENCE_SHOWN: usize = 3;
const EVIDENCE_CHARS: usize = 160;

/// #911: what the reviewer proposed and what it pointed at, for an inline
/// comment: a "Suggested fix" paragraph and one "Evidence" line, each
/// followed by a blank line, or nothing when the finding has neither.
///
/// Both are the model's text. The fix is prose, so it goes through
/// `sanitize_for_github` like the description, cut first: a cut through
/// what the sanitiser wrapped would undo it. It is not a GitHub
/// `suggestion` block: a finding's line range is where the defect is, not
/// necessarily the lines the fix replaces, and "Commit suggestion" would
/// overwrite them. Evidence is code excerpts, each on one line in a code
/// span through `code_span_text`, where nothing is Markdown.
///
/// `feedback_pull::parse_inline` reads the title from the first line shaped
/// like one and the model from the last footer-shaped line, so text here,
/// which sits between the two, cannot stand in for either.
fn fix_and_evidence(finding: &Finding) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if let Some(fix) = finding.suggested_fix.as_deref().map(str::trim)
        && !fix.is_empty()
    {
        let mut shown: String = fix.chars().take(FIX_CHARS).collect();
        if shown.len() < fix.len() {
            shown.push_str("...");
        }
        write!(
            out,
            "**Suggested fix:** {}\n\n",
            sanitize_for_github(&shown)
        )
        .unwrap();
    }
    let excerpts: Vec<String> = finding
        .evidence
        .iter()
        .map(|e| code_span_text(&one_line(e, EVIDENCE_CHARS)))
        .filter(|e| !e.trim().is_empty())
        .collect();
    if !excerpts.is_empty() {
        let shown: Vec<String> = excerpts
            .iter()
            .take(EVIDENCE_SHOWN)
            .map(|e| format!("`{e}`"))
            .collect();
        write!(out, "**Evidence:** {}", shown.join(", ")).unwrap();
        if excerpts.len() > EVIDENCE_SHOWN {
            write!(out, " and {} more", excerpts.len() - EVIDENCE_SHOWN).unwrap();
        }
        out.push_str("\n\n");
    }
    out
}

const INLINE_MARKER_PREFIX: &str = "quorum-inline:v1 fp=";

/// The hash in the marker that identifies an inline comment as quorum's
/// (#640). Matching a finding to an earlier comment no longer compares it
/// (#775): one changed character of the title changes the hash, so
/// `partition_carried` reads the normalised title, category and model back
/// from the comment instead. Existing comments keep parsing, so the format
/// stays.
pub fn inline_fingerprint(finding: &Finding) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(sanitize_for_github(&finding.title).as_bytes());
    hex::encode(&digest[..8])
}

fn inline_fingerprint_marker(finding: &Finding) -> String {
    format!(
        "<!-- {}{} -->",
        INLINE_MARKER_PREFIX,
        inline_fingerprint(finding)
    )
}

/// The fingerprint a comment body carries, if it is shaped like ours.
pub fn parse_inline_fingerprint(body: &str) -> Option<&str> {
    body.lines().find_map(|line| {
        let t = line.trim();
        let inner = t.strip_prefix("<!-- ")?.strip_suffix(" -->")?;
        let fp = inner.strip_prefix(INLINE_MARKER_PREFIX)?;
        (fp.len() == 16 && fp.bytes().all(|b| b.is_ascii_hexdigit())).then_some(fp)
    })
}

/// One of our own inline comments already on the PR, from any earlier head.
#[derive(Debug, Clone, PartialEq)]
pub struct PriorComment {
    pub path: String,
    pub body: String,
    /// GitHub's current line for it; `None` once the code under it changed
    /// ("outdated"). Used only to pair same-identity findings with the
    /// nearest comment.
    pub line: Option<u64>,
}

/// What makes two inline comments "the same finding" across heads (#775):
/// title (normalised), category and model, read back from the comment
/// itself with `feedback_pull::parse_inline`. The path is matched
/// separately. Head, line and the marker's title hash play no part: the
/// hash changes with a single changed character of the title.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FindingIdentity {
    title: String,
    category: String,
    model: Option<String>,
}

/// Lowercase, with whitespace runs collapsed to one space. Nothing else is
/// noise: punctuation and operators carry meaning (`!=` is not `==`, `<` is
/// not `<=`), so two titles differing in one are two findings.
fn normalize_title(title: &str) -> String {
    title
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn comment_identity(body: &str) -> Option<FindingIdentity> {
    let parsed = crate::feedback_pull::parse_inline(body)?;
    Some(FindingIdentity {
        title: normalize_title(&parsed.title),
        category: parsed.category.to_lowercase(),
        model: parsed.model.map(|m| m.to_lowercase()),
    })
}

/// The finding's identity, computed by rendering the comment we would post
/// and reading it back, so both sides go through the same sanitising and
/// parsing and cannot drift apart.
fn finding_identity(finding: &Finding) -> Option<FindingIdentity> {
    comment_identity(&render_inline_comment(finding, ""))
}

/// A finding headed for an inline comment, with the file it was found in.
pub type InlineCandidate<'a> = (&'a str, &'a Finding);

/// Split the inline candidates into `(to_post, carried)` (#775).
///
/// A candidate is carried when one of our comments on any earlier head of
/// the PR has the same path and identity, live or outdated. On #764 the fix
/// outdated each comment, the model re-raised the same finding on the fixed
/// code, and every push posted it again; the earlier thread is still on the
/// PR to discuss it, so a second copy adds nothing but a triage round. The
/// line is not compared either: a model anchoring the same finding a few
/// lines off is not a new finding.
///
/// Each comment stands for one candidate. Pairs are assigned nearest line
/// first, so when two candidates share an identity the one sitting under
/// the old comment is carried and the other posts; an outdated comment has
/// no line and is assigned last.
pub fn partition_carried<'a>(
    candidates: Vec<InlineCandidate<'a>>,
    prior: &[PriorComment],
) -> (Vec<InlineCandidate<'a>>, Vec<InlineCandidate<'a>>) {
    let usable: Vec<(&PriorComment, FindingIdentity)> = prior
        .iter()
        .filter_map(|c| comment_identity(&c.body).map(|id| (c, id)))
        .collect();
    let mut pairs = Vec::new();
    for (i, (path, finding)) in candidates.iter().enumerate() {
        let Some(id) = finding_identity(finding) else {
            continue;
        };
        let anchor = u64::from(finding.anchor_line());
        for (j, (c, cid)) in usable.iter().enumerate() {
            if c.path == *path && *cid == id {
                let distance = c.line.map_or(u64::MAX, |l| l.abs_diff(anchor));
                pairs.push((distance, i, j));
            }
        }
    }
    pairs.sort_unstable();
    let mut carry = vec![false; candidates.len()];
    let mut used = vec![false; usable.len()];
    for (_, i, j) in pairs {
        if !carry[i] && !used[j] {
            carry[i] = true;
            used[j] = true;
        }
    }
    let (carried, to_post): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .zip(carry)
        .partition(|(_, carry)| *carry);
    let strip = |v: Vec<(InlineCandidate<'a>, bool)>| v.into_iter().map(|(c, _)| c).collect();
    (strip(to_post), strip(carried))
}

/// A finding outside the changed lines, for the review body. It names its
/// file (#911): `Finding` has no path, and with the line alone nobody could
/// tell which file `L42` was in. A finding with no known file (the
/// bare-array payload) keeps the line alone.
pub fn render_body_finding(review_finding: &ReviewFinding, version: &str) -> String {
    let finding = &review_finding.finding;
    let icon = severity_icon(&finding.severity);
    let cat = finding.category.as_str();
    let line = finding.anchor_line();
    let source = source_label(&finding.source);
    let location = if review_finding.file_path.is_empty() {
        format!("L{line}")
    } else {
        // A path is a contributor's to choose.
        format!("`{}:{}`", code_span_text(&review_finding.file_path), line)
    };
    format!(
        "**{}** {} — `{}` {}\n\n{}\n\n*quorum {} | {}*",
        icon,
        sanitize_for_github(&finding.title),
        cat,
        location,
        sanitize_for_github(&finding.description),
        version,
        source,
    )
}

/// #572: counts every finding in the review, inline and body alike.
///
/// The severity counters used to run over `body_findings` only while the total
/// included both, so any finding posted inline disappeared from the breakdown:
/// two inline criticals and one body info rendered as "3 findings (1 info)".
/// Taking both slices makes the omission impossible rather than merely fixed.
fn format_summary_counts(
    inline_findings: &[Finding],
    body_findings: &[ReviewFinding],
    held: &[ReviewFinding],
) -> String {
    let total = inline_findings.len() + body_findings.len() + held.len();

    let mut crits = 0u32;
    let mut warns = 0u32;
    let mut infos = 0u32;
    for f in inline_findings
        .iter()
        .chain(body_findings.iter().chain(held).map(|rf| &rf.finding))
    {
        match f.severity {
            Severity::Critical | Severity::High => crits += 1,
            Severity::Medium => warns += 1,
            Severity::Low | Severity::Info => infos += 1,
        }
    }

    let mut parts = Vec::new();
    if crits > 0 {
        parts.push(format!("{} critical", crits));
    }
    if warns > 0 {
        parts.push(format!("{} warning", warns));
    }
    if infos > 0 {
        parts.push(format!("{} info", infos));
    }

    let sev_summary = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };

    let in_summary = body_findings.len() + held.len();
    let location = if in_summary == 0 {
        String::new()
    } else {
        format!(
            " | {} inline, {} in summary",
            inline_findings.len(),
            in_summary
        )
    };

    format!("{} findings{}{}", total, sev_summary, location)
}

/// Write `items` as a Markdown list while they fit a fixed count and byte
/// budget, then count the rest. A PR touching hundreds of files can fail or
/// exclude hundreds, and each line carries an unbounded path, while the
/// review body has a size limit.
fn write_capped_list(out: &mut String, items: impl ExactSizeIterator<Item = String>) {
    use std::fmt::Write;
    const MAX_LISTED: usize = 20;
    const LIST_BYTES: usize = 4096;
    let total = items.len();
    let mut listed = 0usize;
    let mut used = 0usize;
    for item in items {
        let line_len = item.len() + 3;
        if listed >= MAX_LISTED || used + line_len > LIST_BYTES {
            break;
        }
        writeln!(out, "- {item}").unwrap();
        listed += 1;
        used += line_len;
    }
    if total > listed {
        writeln!(out, "- and {} more", total - listed).unwrap();
    }
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
pub fn render_review_body(
    marker: &str,
    inline_findings: &[Finding],
    body_findings: &[ReviewFinding],
    version: &str,
    incomplete: Option<&crate::finding::ReviewIncomplete>,
    carried: usize,
    unverified: &[ReviewFinding],
    not_inline: Option<&NotInline>,
) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(4096);
    writeln!(out, "{}\n", marker).unwrap();

    let held = not_inline.map_or(&[][..], |n| n.findings.as_slice());
    let total = inline_findings.len() + body_findings.len() + held.len();
    writeln!(out, "## Quorum Review\n").unwrap();

    if let Some(i) = incomplete.filter(|i| i.axes_failed > 0) {
        writeln!(
            out,
            "**Review incomplete:** {} of {} skill axes failed, so this is not a full review.\n",
            i.axes_failed, i.axes_total
        )
        .unwrap();
        write_capped_list(&mut out, i.cells.iter().cloned());
    }

    // #753: files whose review failed. The run exited 3; the review says so.
    if let Some(i) = incomplete.filter(|i| !i.files_failed.is_empty()) {
        writeln!(
            out,
            "**Review failed:** {} file(s) could not be reviewed; their findings are missing from this review.\n",
            i.files_failed.len()
        )
        .unwrap();
        write_capped_list(
            &mut out,
            i.files_failed
                .iter()
                .map(|p| format!("`{}`", code_span_text(p))),
        );
    }

    // #801: judge calls that failed. The run exited 3; the review says so.
    if let Some(i) = incomplete.filter(|i| !i.judge_failed.is_empty()) {
        writeln!(
            out,
            "**Review incomplete:** {} judge call(s) failed; the rule findings they were to rule on are shown or withheld as if no judge ran.\n",
            i.judge_failed.len()
        )
        .unwrap();
        write_capped_list(
            &mut out,
            i.judge_failed
                .iter()
                .map(|p| format!("`{}`", code_span_text(p))),
        );
    }

    // #632: files the repository's own `.quorum/review.toml` kept from the
    // model. On a fork PR that file is the contributor's, so the review
    // itself says which files it did not read, ahead of the counts.
    if let Some(i) = incomplete.filter(|i| !i.scope_excluded.is_empty()) {
        writeln!(
            out,
            "**Not sent to the model:** {} file(s) were excluded from model review by this repository's `.quorum/review.toml`; only static rules ran on them.\n",
            i.scope_excluded.len()
        )
        .unwrap();
        write_capped_list(
            &mut out,
            // A path is a contributor's to choose.
            i.scope_excluded
                .iter()
                .map(|p| format!("`{}`", code_span_text(p))),
        );
    }

    // #640: findings that already have an inline comment of ours from an
    // earlier push are not posted again; say so after the counts, or the
    // review reads as if they were gone. #911: it said "and still open",
    // which nothing checks: `partition_carried` matches outdated comments
    // too and never asks whether the thread was resolved.
    let carried_line = |out: &mut String| {
        if carried > 0 {
            writeln!(
                out,
                "{} finding{} already posted inline on an earlier push; not repeated here.\n",
                carried,
                if carried == 1 { "" } else { "s" }
            )
            .unwrap();
        }
    };

    if total == 0 {
        // #896: with an unverified section below, "no findings" would
        // contradict it; every wording says which kind there are none of.
        let none = if unverified.is_empty() {
            "findings"
        } else {
            "verified findings"
        };
        if incomplete.is_some_and(|i| !i.files_failed.is_empty()) {
            writeln!(out, "No {none} from the files that were reviewed.\n").unwrap();
        } else if incomplete.is_some_and(|i| i.axes_failed > 0) {
            writeln!(out, "No {none} from the axes that completed.\n").unwrap();
        } else if incomplete.is_some_and(|i| !i.judge_failed.is_empty()) {
            writeln!(
                out,
                "No {none}, but the judge did not rule on all of them.\n"
            )
            .unwrap();
        } else if carried == 0 {
            writeln!(out, "No {none}.\n").unwrap();
        } else {
            writeln!(out, "No new {none}.\n").unwrap();
        }
        carried_line(&mut out);
        write_unverified_section(&mut out, unverified);
        return out;
    }

    let summary = format_summary_counts(inline_findings, body_findings, held);
    writeln!(out, "{}\n", summary).unwrap();
    carried_line(&mut out);

    // #896: the unverified section's heading, "and N more" line and closing
    // tag are written whatever is left, so the lists before it leave them
    // room.
    let unverified_reserve = if unverified.is_empty() {
        0
    } else {
        UNVERIFIED_SECTION_OVERHEAD
    };

    // #916: findings on changed lines that got no inline comment come
    // first: they are about this change, and the ones outside it are not.
    if let Some(not_inline) = not_inline.filter(|n| !n.findings.is_empty()) {
        let plural = if held.len() == 1 { "" } else { "s" };
        let (open, summary) = match not_inline.reason {
            NotInlineReason::OverCap(max) => (
                "",
                format!(
                    "{} more finding{plural} on changed lines, not posted inline (--max-inline {max})",
                    held.len(),
                ),
            ),
            NotInlineReason::RateLimited => (
                " open",
                format!(
                    "{} finding{plural} on changed lines, not posted inline: GitHub rate-limited the inline comments",
                    held.len(),
                ),
            ),
        };
        writeln!(out, "<details{open}>\n<summary>{summary}</summary>\n").unwrap();
        let reserve = unverified_reserve
            + if body_findings.is_empty() {
                0
            } else {
                OUTSIDE_SECTION_OVERHEAD
            };
        const CLOSE: &str = "</details>\n";
        write_body_findings(&mut out, held, version, reserve + CLOSE.len() + 1);
        writeln!(out, "{CLOSE}").unwrap();
    }

    if !body_findings.is_empty() {
        writeln!(out, "### Findings outside changed lines\n").unwrap();
        write_body_findings(&mut out, body_findings, version, unverified_reserve);
    }

    write_unverified_section(&mut out, unverified);
    out
}

/// Room the "Findings outside changed lines" heading and its "omitted"
/// line need when the list before them has used the budget.
const OUTSIDE_SECTION_OVERHEAD: usize = 300;

/// Write `findings` as body entries while they fit [`REVIEW_BODY_LIMIT`]
/// less `reserve` (what the sections after this one always write), then
/// say how many did not fit.
fn write_body_findings(
    out: &mut String,
    findings: &[ReviewFinding],
    version: &str,
    reserve: usize,
) {
    use std::fmt::Write;
    for (rendered_count, f) in findings.iter().enumerate() {
        let entry = render_body_finding(f, version);
        if out.len() + entry.len() + 100 + reserve > REVIEW_BODY_LIMIT {
            let remaining = findings.len() - rendered_count;
            writeln!(
                out,
                "\n... {} additional findings omitted from review body. See CI artifact for full results.\n",
                remaining
            )
            .unwrap();
            break;
        }
        writeln!(out, "{}\n", entry).unwrap();
    }
}

/// #916: findings on changed lines that this review does not post inline,
/// listed in its body instead, and why.
#[derive(Debug, Clone)]
pub struct NotInline {
    pub findings: Vec<ReviewFinding>,
    pub reason: NotInlineReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotInlineReason {
    /// More candidates than `--max-inline`, whose value this carries.
    OverCap(usize),
    /// GitHub rate-limited the post that had inline comments, twice.
    RateLimited,
}

/// More than [`write_unverified_section`] writes besides its entries.
const UNVERIFIED_SECTION_OVERHEAD: usize = 400;

/// A path as the text of a code span: nothing in it is Markdown there (no
/// mention, link or issue reference), provided it cannot close the span or
/// break the line. Not `sanitize_for_github`: that neutralises `@name` by
/// wrapping it in backticks, which inside a span closes it instead.
fn code_span_text(path: &str) -> String {
    path.chars()
        .map(|c| if c == '`' || c.is_control() { ' ' } else { c })
        .collect()
}

/// `s` on one line, cut at `max_chars` characters.
fn one_line(s: &str, max_chars: usize) -> String {
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let mut cut: String = joined.chars().take(max_chars).collect();
    cut.push_str("...");
    cut
}

/// #896: the findings `--deep` could not confirm, as a collapsed list at
/// the end of the review body: `file:line`, title and one line of the
/// description each. They get no inline comment. Entries are written while
/// they fit [`REVIEW_BODY_LIMIT`]; the rest are counted. The heading, that
/// count and the closing tag are always written, so the list before it
/// leaves [`UNVERIFIED_SECTION_OVERHEAD`] for them. Nothing is written
/// when there are none, which is every review but a `--deep` one.
fn write_unverified_section(out: &mut String, unverified: &[ReviewFinding]) {
    use std::fmt::Write;
    /// Room kept for the "and N more" line and the closing tag.
    const TAIL: usize = 100;
    if unverified.is_empty() {
        return;
    }
    writeln!(
        out,
        "<details>\n<summary>Unverified findings ({})</summary>\n\nThe reviewer could not confirm these. They have no inline comment, and their severity is capped at medium.\n",
        unverified.len()
    )
    .unwrap();
    let mut listed = 0usize;
    for rf in unverified {
        let f = &rf.finding;
        let path = code_span_text(&rf.file_path);
        // Cut before sanitising: a cut through what the sanitiser wrapped
        // would undo it.
        let entry = format!(
            "- `{}:{}` **{}** — {}\n",
            path,
            f.anchor_line(),
            sanitize_for_github(&one_line(&f.title, 160)),
            sanitize_for_github(&one_line(&f.description, 240)),
        );
        if out.len() + entry.len() + TAIL > REVIEW_BODY_LIMIT {
            break;
        }
        out.push_str(&entry);
        listed += 1;
    }
    if listed < unverified.len() {
        writeln!(
            out,
            "- and {} more; see the review's JSON output.",
            unverified.len() - listed
        )
        .unwrap();
    }
    writeln!(out, "\n</details>\n").unwrap();
}

// --- Task 4: Repo URL parsing and GitHub context resolution ---

pub fn parse_github_repo_url(url: &str) -> Option<(String, String)> {
    // Direct owner/repo format (e.g. from GITHUB_REPOSITORY)
    if !url.contains("://") && !url.contains('@') {
        let parts: Vec<&str> = url.split('/').collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            return Some((parts[0].to_string(), parts[1].to_string()));
        }
    }

    // SSH: git@host:owner/repo.git
    if let Some(colon_part) = url.strip_prefix("git@")
        && let Some(path) = colon_part.split(':').nth(1)
    {
        return parse_owner_repo_from_path(path);
    }

    // SSH URL form: ssh://git@host/owner/repo.git
    if url.starts_with("ssh://") {
        let path = url
            .split("://")
            .nth(1)?
            .split('/')
            .skip(1) // skip user@hostname
            .collect::<Vec<_>>()
            .join("/");
        return parse_owner_repo_from_path(&path);
    }

    // HTTPS: https://host/owner/repo.git
    if url.starts_with("https://") || url.starts_with("http://") {
        let path = url
            .split("://")
            .nth(1)?
            .split('/')
            .skip(1) // skip hostname
            .collect::<Vec<_>>()
            .join("/");
        return parse_owner_repo_from_path(&path);
    }

    None
}

fn parse_owner_repo_from_path(path: &str) -> Option<(String, String)> {
    let clean = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = clean.split('/').collect();
    if parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        Some((parts[0].to_string(), parts[1].to_string()))
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct GitHubContext {
    pub owner: String,
    pub repo: String,
    pub token: String,
    /// The login `token` acts as when `GET /user` cannot say (#640): set
    /// only when the token is the runner's own `GITHUB_TOKEN` inside GitHub
    /// Actions. A `--github-token` PAT or App token gets no fallback, so a
    /// failed `/user` on it cannot be mistaken for `github-actions[bot]`.
    pub bot_login: Option<String>,
}

#[derive(Debug)]
pub enum GitHubContextError {
    NoToken,
    NoRepo(String),
}

impl std::fmt::Display for GitHubContextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoToken => write!(
                f,
                "No GitHub token found. Set GITHUB_TOKEN or use --github-token"
            ),
            Self::NoRepo(detail) => write!(f, "Could not determine repository: {}", detail),
        }
    }
}

/// Which token to use and, if it is the runner's own `GITHUB_TOKEN`, the
/// login the platform guarantees for it. Split from the env reads so the
/// decision is testable without `set_var` (#497). A `--github-token` flag
/// wins and gets no fallback identity: a PAT or App token whose `/user`
/// fails is unknown, not `github-actions[bot]`.
fn select_token(
    token_flag: Option<&str>,
    env_token: Option<String>,
    github_actions: Option<&str>,
) -> Result<(String, Option<String>), GitHubContextError> {
    match token_flag.filter(|s| !s.is_empty()) {
        Some(flag) => Ok((flag.to_string(), None)),
        None => Ok((
            env_token
                .filter(|s| !s.is_empty())
                .ok_or(GitHubContextError::NoToken)?,
            actions_bot_login(github_actions).map(str::to_string),
        )),
    }
}

pub fn resolve_github_context(
    token_flag: Option<&str>,
    repo_flag: Option<&str>,
) -> Result<GitHubContext, GitHubContextError> {
    let (token, bot_login) = select_token(
        token_flag,
        std::env::var("GITHUB_TOKEN").ok(),
        std::env::var("GITHUB_ACTIONS").ok().as_deref(),
    )?;

    let (owner, repo) = if let Some(r) = repo_flag {
        parse_github_repo_url(r)
            .ok_or_else(|| GitHubContextError::NoRepo(format!("invalid format: {}", r)))?
    } else if let Ok(gh_repo) = std::env::var("GITHUB_REPOSITORY") {
        parse_github_repo_url(&gh_repo)
            .ok_or_else(|| GitHubContextError::NoRepo(format!("GITHUB_REPOSITORY={}", gh_repo)))?
    } else {
        // Try git remote
        let output = std::process::Command::new("git")
            .args(["remote", "get-url", "origin"])
            .output()
            .map_err(|e| GitHubContextError::NoRepo(format!("git remote failed: {}", e)))?;
        if !output.status.success() {
            return Err(GitHubContextError::NoRepo(
                "git remote get-url origin exited with non-zero status".into(),
            ));
        }
        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        parse_github_repo_url(&url)
            .ok_or_else(|| GitHubContextError::NoRepo(format!("cannot parse remote: {}", url)))?
    };

    Ok(GitHubContext {
        owner,
        repo,
        token,
        bot_login,
    })
}

// --- Task 5: Marker protocol and dismiss logic ---

const MARKER_PREFIX: &str = "quorum-review-marker:v1";

pub fn build_review_marker(run_id: &str, sha: &str, version: &str) -> String {
    format!(
        "<!-- {} run_id={} sha={} version={} -->",
        MARKER_PREFIX, run_id, sha, version
    )
}

/// Does this review body carry a well-formed quorum marker?
///
/// #572: this was `body.contains(MARKER_PREFIX)`. The marker is public and
/// predictable, so anyone who could submit a review containing that substring
/// -- including in prose -- got it selected for dismissal by the bot's
/// privileged token, which is a way to suppress somebody else's change
/// request.
///
/// Requiring the full comment structure raises the bar from "mentions a
/// string" to "looks like something we emitted". It is NOT sufficient on its
/// own: the structure is just as public, so `dismiss_previous_reviews` also
/// requires the review to be authored by the authenticated identity. This
/// check exists so prose cannot match; the author check is what makes forgery
/// useless.
pub fn body_contains_quorum_marker(body: &str) -> bool {
    body.lines().any(|line| {
        let t = line.trim();
        t.starts_with("<!-- ")
            && t.ends_with("-->")
            && t[5..].trim_start().starts_with(MARKER_PREFIX)
            && t.contains("run_id=")
            && t.contains("sha=")
            && t.contains("version=")
    })
}

// --- Task 6: GitHub API client ---

const GITHUB_API_BASE: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2026-03-10";

#[derive(Debug)]
pub enum GitHubReportError {
    Http(reqwest::Error),
    Api {
        status: u16,
        message: String,
    },
    NoToken,
    NoRepo(String),
    InvalidFindings(String),
    /// #572: a token containing a byte `HeaderValue` rejects (a newline from a
    /// malformed env var or flag, say). This used to `unwrap()` and abort the
    /// process; it is an error the caller can report.
    InvalidToken,
    /// #769: the diff's hunk bodies disagree with their headers, so no
    /// comment position read from it can be trusted.
    MalformedDiff(crate::diff::MalformedDiff),
    /// #916: the create-review request failed in transit and the PR's
    /// reviews could not be read to see whether it was created.
    PostOutcomeUnknown {
        post: String,
        check: String,
    },
    /// #916: the PR's head changed while the post waited on a rate limit,
    /// so nothing (more) was posted. Not a failure: as with a stale
    /// `--head-sha`, the new head's own run posts its review.
    HeadMoved {
        now: String,
    },
}

impl std::fmt::Display for GitHubReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "HTTP error: {}", e),
            Self::Api { status, message } => {
                write!(f, "GitHub API error ({}): {}", status, message)
            }
            Self::NoToken => write!(f, "No GitHub token"),
            Self::NoRepo(d) => write!(f, "Cannot determine repo: {}", d),
            Self::InvalidFindings(d) => write!(f, "Invalid findings: {}", d),
            Self::InvalidToken => write!(
                f,
                "GitHub token contains characters that cannot appear in an HTTP header"
            ),
            Self::MalformedDiff(e) => write!(f, "{}", e),
            Self::HeadMoved { now } => write!(
                f,
                "the PR's head moved to {now} while waiting on GitHub's rate limit"
            ),
            Self::PostOutcomeUnknown { post, check } => write!(
                f,
                "the review post failed in transit ({post}) and whether GitHub created it could not be checked ({check}); not retried, since a retry could post the review twice. Look at the PR before re-running"
            ),
        }
    }
}

impl From<reqwest::Error> for GitHubReportError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e)
    }
}

/// A finding paired with the file it was found in.
///
/// `Finding` has no path of its own: in `review --json` the path lives on the
/// enclosing group (`{"file": ..., "findings": [...]}`), and posting is the
/// only place that needs it back. #592: `post_review` used to recover it with
/// `finding.evidence.first()`, which holds matched *source text*, not a path --
/// so every inline comment was classified against a file like
/// `cyclomatic_complexity=21`, matched no diff range, and fell through to the
/// summary body. Inline comments had never worked.
///
/// Keeping the path here rather than on `Finding` confines it to the one
/// consumer that needs it, instead of touching every producer and the
/// serialized form.
#[derive(Debug, Clone)]
pub struct ReviewFinding {
    pub file_path: String,
    pub finding: Finding,
}

pub struct PostReviewRequest {
    pub owner: String,
    pub repo: String,
    pub pr_number: u64,
    pub token: String,
    pub findings: Vec<ReviewFinding>,
    pub diff_text: String,
    pub version: String,
    /// What the review could not do; rendered ahead of the findings so a
    /// failed analysis does not post as "No findings.".
    pub incomplete: Option<crate::finding::ReviewIncomplete>,
    pub run_id: String,
    pub commit_sha: String,
    /// Override API base URL (for testing). Default: https://api.github.com
    pub api_base_url: Option<String>,
    /// The login `token` acts as when `GET /user` cannot say (#640). Inside
    /// GitHub Actions that is `github-actions[bot]`; see `actions_bot_login`.
    pub bot_login: Option<String>,
    /// #916: the most findings posted inline in this review; `0` is no
    /// limit. The rest are listed in the review body.
    pub max_inline: usize,
}

/// `--max-inline` when the flag is not given.
pub const DEFAULT_MAX_INLINE: usize = 5;

pub struct PostReviewResult {
    pub review_id: u64,
    pub inline_count: usize,
    pub body_count: usize,
    /// #640: findings already on the PR as live inline comments from an
    /// earlier push, left in place rather than posted again.
    pub carried_count: usize,
    /// #896: unverified `--deep` findings, listed in the review body's
    /// collapsed section and never posted inline.
    pub unverified_count: usize,
    /// #916: findings on changed lines listed in the body instead of
    /// posted inline, and why. Not part of `body_count`.
    pub not_inline_count: usize,
    pub not_inline_reason: Option<NotInlineReason>,
    pub dismissed_previous: Option<u64>,
}

impl PostReviewResult {
    /// The counts for the stderr "done" line. Unverified findings are
    /// named only when there are any, which is only after `--deep`.
    pub fn counts(&self) -> String {
        let held = match self.not_inline_reason {
            Some(NotInlineReason::OverCap(max)) => format!(
                " ({} of them over --max-inline {})",
                self.not_inline_count, max
            ),
            Some(NotInlineReason::RateLimited) => format!(
                " ({} of them refused inline by GitHub's rate limit)",
                self.not_inline_count
            ),
            None => String::new(),
        };
        let mut s = format!(
            "{} inline, {} in summary{}, {} already posted",
            self.inline_count,
            self.body_count + self.not_inline_count,
            held,
            self.carried_count
        );
        if self.unverified_count > 0 {
            s.push_str(&format!(", {} unverified", self.unverified_count));
        }
        s
    }
}

#[derive(Serialize)]
struct CreateReviewRequest {
    commit_id: String,
    event: String,
    body: String,
    comments: Vec<ReviewComment>,
}

#[derive(Serialize)]
struct ReviewComment {
    path: String,
    body: String,
    line: u32,
    side: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_side: Option<String>,
}

#[derive(Deserialize)]
struct ReviewResponse {
    id: u64,
}

#[derive(Deserialize)]
struct ListReviewEntry {
    id: u64,
    body: Option<String>,
    /// #572: who wrote it. Dismissal is restricted to our own reviews.
    user: Option<ReviewUser>,
}

#[derive(Deserialize)]
struct ReviewUser {
    login: String,
}

/// The login the supplied token acts as.
///
/// #572: without this there is no way to tell our own review from one a
/// contributor shaped to look like ours, and the marker alone is public.
///
/// `GET /user` answers for a personal token. It does not for the token
/// GitHub Actions hands a workflow (`403 Forbidden`, observed on every run
/// of the report workflow through #638), so for that case the caller
/// supplies what the platform already guarantees: `GITHUB_TOKEN` acts as
/// `github-actions[bot]` (see `actions_bot_login`).
///
/// Returns `None` when neither answers. Callers treat that as "we do not
/// know which comments are ours": dismiss nothing, carry nothing, post
/// everything. Stale reviews and duplicate comments are untidy; dismissing
/// another reviewer's change request or hiding a finding behind somebody
/// else's comment is not, so this fails closed.
async fn authenticated_login(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    fallback: Option<&str>,
) -> Option<String> {
    let headers = github_client_headers(token).ok()?;
    let resp = client
        .get(format!("{}/user", base))
        .headers(headers)
        .send()
        .await
        .ok()?;
    if resp.status().is_success() {
        let body: serde_json::Value = resp.json().await.ok()?;
        return body["login"].as_str().map(|s| s.to_string());
    }
    match fallback {
        Some(login) => Some(login.to_string()),
        None => {
            eprintln!(
                "Warning: cannot identify the authenticated user ({}); posting all findings \
                 and dismissing nothing rather than act on a review we did not write",
                resp.status()
            );
            None
        }
    }
}

/// The login `GITHUB_TOKEN` acts as inside GitHub Actions, given the value
/// of the runner's `GITHUB_ACTIONS` variable. The runner sets it to `true`;
/// anything else (unset, a stray value) means we are not in Actions and
/// there is no fallback identity to claim.
pub fn actions_bot_login(github_actions: Option<&str>) -> Option<&'static str> {
    (github_actions == Some("true")).then_some("github-actions[bot]")
}

#[derive(Deserialize)]
struct ListCommentEntry {
    path: String,
    /// Current line on the head commit; `None` once the code under the
    /// comment changed ("outdated" in the UI). GitHub keeps this current as
    /// the file moves; `original_line` is the creation-time value.
    line: Option<u64>,
    /// `RIGHT` for the head side. We only ever post `RIGHT`, but a comment
    /// on a deleted line has `side: LEFT` and a valid `line` too, so
    /// without this a stranger's LEFT comment at line N could shadow a
    /// RIGHT finding at line N.
    side: Option<String>,
    body: Option<String>,
    user: Option<ReviewUser>,
}

/// Every inline comment we posted earlier on this PR, on any head, live or
/// outdated (#640, #775). `partition_carried` decides which of them still
/// stand for a finding; each stands for at most one, so a comment somebody
/// deleted does not cover a finding it no longer shows.
///
/// Any failure on the way -- listing, parse -- returns nothing, so the
/// caller posts everything: an extra copy is the known annoyance, a
/// silently missing finding is not. That includes a failure on page 3 of
/// 5: a partial list would hide exactly the findings on the unread pages.
///
/// Only comments authored by `me` count, for the reason #572 gave for
/// dismissals: the marker is public. Rename behaviour is unverified against
/// GitHub (`path` may stay the creation-time path); the mismatch direction
/// is a re-post, never a suppression.
async fn prior_inline_comments(
    client: &reqwest::Client,
    req: &PostReviewRequest,
    me: &str,
) -> Vec<PriorComment> {
    let mut out = Vec::new();
    let base = api_base(req);
    let Ok(headers) = github_client_headers(&req.token) else {
        return out;
    };
    // ponytail: 10 pages of 100 covers any PR quorum has reviewed; beyond
    // that the tail is re-posted, which is the pre-#640 behaviour.
    for page in 1..=10u32 {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/comments?per_page=100&page={}",
            base, req.owner, req.repo, req.pr_number, page
        );
        let resp = match client.get(&url).headers(headers.clone()).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                eprintln!(
                    "Warning: list review comments returned {}: posting all findings",
                    r.status()
                );
                return Vec::new();
            }
            Err(e) => {
                eprintln!(
                    "Warning: failed to list review comments: {}: posting all findings",
                    e
                );
                return Vec::new();
            }
        };
        let entries: Vec<ListCommentEntry> = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!(
                    "Warning: failed to parse review comments: {}: posting all findings",
                    e
                );
                return Vec::new();
            }
        };
        let n = entries.len();
        for c in entries {
            if let (Some(body), Some(user)) = (c.body, c.user)
                && user.login == me
                && c.side.as_deref() == Some("RIGHT")
                && parse_inline_fingerprint(&body).is_some()
            {
                out.push(PriorComment {
                    path: c.path,
                    body,
                    line: c.line,
                });
            }
        }
        if n < 100 {
            break;
        }
    }
    out
}

#[derive(Serialize)]
struct DismissRequest {
    message: String,
    event: String,
}

fn api_base(req: &PostReviewRequest) -> &str {
    req.api_base_url.as_deref().unwrap_or(GITHUB_API_BASE)
}

fn github_client_headers(token: &str) -> Result<reqwest::header::HeaderMap, GitHubReportError> {
    use reqwest::header::HeaderValue;
    let mut headers = reqwest::header::HeaderMap::new();
    // These two are compile-time constants and cannot fail; the token is the
    // only caller-supplied value here, and #572 is about it no longer
    // panicking the process when it contains a newline or other rejected byte.
    headers.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(
        reqwest::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", token))
            .map_err(|_| GitHubReportError::InvalidToken)?,
    );
    headers.insert(
        "X-GitHub-Api-Version",
        HeaderValue::from_static(GITHUB_API_VERSION),
    );
    // #496: GitHub REJECTS requests without a User-Agent -- 403 "Request
    // forbidden by administrative rules". Every request this module makes was
    // missing it, so the posting path could not have worked against the real
    // API no matter what else was fixed. Neither the unit tests nor the
    // wiremock ones could see it: mock servers do not enforce the header. It
    // took actually posting to a PR (#496's acceptance) to surface it.
    headers.insert(
        reqwest::header::USER_AGENT,
        HeaderValue::from_static(concat!("quorum/", env!("CARGO_PKG_VERSION"))),
    );
    Ok(headers)
}

/// Dismiss our own superseded reviews.
///
/// `keep` is the review just created. #572 moved this call after creation so a
/// failed POST cannot leave the PR with no review -- but the list GitHub
/// returns then includes the new review, which is ours and carries our marker,
/// so it matched every dismissal criterion and was dismissed immediately.
/// Excluding it by id is the fix; quorum's review of the branch caught it, and
/// the end-to-end test that should have caught it could not, because its mock
/// returned a static list that omitted the new review.
async fn dismiss_previous_reviews(
    client: &reqwest::Client,
    req: &PostReviewRequest,
    me: &str,
    keep: u64,
) -> Option<u64> {
    let base = api_base(req);
    let url = format!(
        "{}/repos/{}/{}/pulls/{}/reviews",
        base, req.owner, req.repo, req.pr_number
    );
    let headers = match github_client_headers(&req.token) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Warning: cannot build headers for dismiss: {}", e);
            return None;
        }
    };
    let resp = match client.get(&url).headers(headers.clone()).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Warning: failed to list reviews for dismiss: {}", e);
            return None;
        }
    };
    if !resp.status().is_success() {
        eprintln!(
            "Warning: list reviews returned {}: skipping dismiss",
            resp.status()
        );
        return None;
    }
    let reviews: Vec<ListReviewEntry> = match resp.json().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Warning: failed to parse review list: {}", e);
            return None;
        }
    };

    let mut dismissed_id = None;
    for review in &reviews {
        let authored_by_us = review.user.as_ref().is_some_and(|u| u.login == me);
        if review.id != keep
            && let Some(body) = &review.body
            && authored_by_us
            && body_contains_quorum_marker(body)
        {
            let dismiss_url = format!("{}/{}/dismissals", url, review.id);
            let dismiss_body = DismissRequest {
                message: "Superseded by updated quorum review".into(),
                event: "DISMISS".into(),
            };
            match client
                .put(&dismiss_url)
                .headers(headers.clone())
                .json(&dismiss_body)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    dismissed_id = Some(review.id);
                }
                Ok(r) => {
                    eprintln!(
                        "Warning: dismiss review {} returned {}: best-effort, continuing",
                        review.id,
                        r.status()
                    );
                }
                Err(e) => {
                    eprintln!("Warning: dismiss review {} failed: {}", review.id, e);
                }
            }
        }
    }
    dismissed_id
}

pub async fn fetch_pr_diff(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    token: &str,
    api_base_url: Option<&str>,
) -> Result<String, GitHubReportError> {
    let base = api_base_url.unwrap_or(GITHUB_API_BASE);
    let url = format!("{}/repos/{}/{}/pulls/{}", base, owner, repo, pr_number);
    let mut headers = github_client_headers(token)?;
    headers.insert(
        reqwest::header::ACCEPT,
        "application/vnd.github.diff".parse().unwrap(),
    );
    let resp = client.get(&url).headers(headers).send().await?;
    if !resp.status().is_success() {
        return Err(GitHubReportError::Api {
            status: resp.status().as_u16(),
            message: resp.text().await.unwrap_or_default(),
        });
    }
    Ok(resp.text().await?)
}

/// Every review comment on a PR, for `feedback --pull` (#734). Unlike the
/// posting path, a failed page is an error: recording verdicts from a
/// partial listing would make "no reply" indistinguishable from "unread".
pub async fn fetch_review_comments(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    token: &str,
    api_base_url: Option<&str>,
) -> Result<Vec<crate::feedback_pull::ReviewComment>, GitHubReportError> {
    #[derive(Deserialize)]
    struct User {
        login: String,
    }
    #[derive(Deserialize)]
    struct Entry {
        id: u64,
        in_reply_to_id: Option<u64>,
        path: String,
        body: Option<String>,
        user: Option<User>,
        author_association: Option<String>,
    }
    let base = api_base_url.unwrap_or(GITHUB_API_BASE);
    let headers = github_client_headers(token)?;
    let mut out = Vec::new();
    // ponytail: 30 pages of 100; a PR with more review comments is cut off
    // with an error rather than read partially (page 31 only checks that).
    for page in 1..=31u32 {
        let url = format!(
            "{base}/repos/{owner}/{repo}/pulls/{pr_number}/comments?per_page=100&page={page}"
        );
        let resp = client.get(&url).headers(headers.clone()).send().await?;
        if !resp.status().is_success() {
            return Err(GitHubReportError::Api {
                status: resp.status().as_u16(),
                message: resp.text().await.unwrap_or_default(),
            });
        }
        let entries: Vec<Entry> = resp.json().await?;
        let n = entries.len();
        if page == 31 && n > 0 {
            break;
        }
        out.extend(
            entries
                .into_iter()
                .map(|e| crate::feedback_pull::ReviewComment {
                    id: e.id,
                    in_reply_to_id: e.in_reply_to_id,
                    path: e.path,
                    body: e.body.unwrap_or_default(),
                    author_login: e.user.map(|u| u.login).unwrap_or_default(),
                    author_association: e.author_association.unwrap_or_default(),
                }),
        );
        if n < 100 {
            return Ok(out);
        }
    }
    Err(GitHubReportError::Api {
        status: 200,
        message: "more than 3000 review comments; refusing a partial read".into(),
    })
}

/// Whether `login` can push to the repository (write, maintain or admin).
/// A 404 means not a collaborator at all.
pub async fn has_push_access(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    login: &str,
    token: &str,
    api_base_url: Option<&str>,
) -> Result<bool, GitHubReportError> {
    let base = api_base_url.unwrap_or(GITHUB_API_BASE);
    let url = format!("{base}/repos/{owner}/{repo}/collaborators/{login}/permission");
    let resp = client
        .get(&url)
        .headers(github_client_headers(token)?)
        .send()
        .await?;
    if resp.status().as_u16() == 404 {
        return Ok(false);
    }
    if !resp.status().is_success() {
        return Err(GitHubReportError::Api {
            status: resp.status().as_u16(),
            message: resp.text().await.unwrap_or_default(),
        });
    }
    let body: serde_json::Value = resp.json().await?;
    Ok(matches!(
        body["permission"].as_str(),
        Some("admin" | "maintain" | "write")
    ))
}

/// The PR's title and description (#815), for `review --github-pr`: sent
/// to every model call. A PR with no description has a `null` body, which
/// is an empty one; a response without a title string is an error.
pub async fn fetch_pr_title_body(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    token: &str,
    api_base_url: Option<&str>,
) -> Result<(String, String), GitHubReportError> {
    let base = api_base_url.unwrap_or(GITHUB_API_BASE);
    let url = format!("{}/repos/{}/{}/pulls/{}", base, owner, repo, pr_number);
    let headers = github_client_headers(token)?;
    let resp = client.get(&url).headers(headers).send().await?;
    if !resp.status().is_success() {
        return Err(GitHubReportError::Api {
            status: resp.status().as_u16(),
            message: resp.text().await.unwrap_or_default(),
        });
    }
    let body: serde_json::Value = resp.json().await?;
    let title = body["title"]
        .as_str()
        .ok_or_else(|| GitHubReportError::Api {
            status: 200,
            message: "PR response missing title".into(),
        })?
        .to_owned();
    let text = body["body"].as_str().unwrap_or_default().to_owned();
    Ok((title, text))
}

pub async fn fetch_pr_head_sha(
    client: &reqwest::Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    token: &str,
    api_base_url: Option<&str>,
) -> Result<String, GitHubReportError> {
    let base = api_base_url.unwrap_or(GITHUB_API_BASE);
    let url = format!("{}/repos/{}/{}/pulls/{}", base, owner, repo, pr_number);
    let headers = github_client_headers(token)?;
    let resp = client.get(&url).headers(headers).send().await?;
    if !resp.status().is_success() {
        return Err(GitHubReportError::Api {
            status: resp.status().as_u16(),
            message: resp.text().await.unwrap_or_default(),
        });
    }
    let body: serde_json::Value = resp.json().await?;
    body["head"]["sha"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| GitHubReportError::Api {
            status: 200,
            message: "PR response missing head.sha".into(),
        })
}

pub async fn post_review(
    client: &reqwest::Client,
    req: &PostReviewRequest,
) -> Result<PostReviewResult, GitHubReportError> {
    let diff_ranges = crate::hydration::parse_unified_diff(&req.diff_text)
        .map_err(GitHubReportError::MalformedDiff)?;
    let marker = build_review_marker(&req.run_id, &req.commit_sha, &req.version);

    // #572: dismissal happens AFTER the replacement exists, at the end of
    // this function. It used to run here, so any later failure -- classify,
    // serialize, transport, GitHub validation, response parse -- returned an
    // error having already dismissed the old review, leaving the PR with no
    // active quorum review at all. A stale review is better than none.

    // Classify findings
    let mut body_findings = Vec::new();
    let mut inline_candidates = Vec::new();
    // #896: what `--deep` could not confirm is listed in the body, in or
    // out of the diff, and never gets an inline comment.
    let mut unverified = Vec::new();

    for review_finding in &req.findings {
        let file_path = review_finding.file_path.as_str();
        let finding = &review_finding.finding;
        if finding.is_unverified() {
            unverified.push(review_finding.clone());
            continue;
        }
        match classify_posting_target(finding, file_path, &diff_ranges) {
            PostingTarget::Inline => inline_candidates.push((file_path, finding)),
            PostingTarget::Body => body_findings.push(review_finding.clone()),
        }
    }

    // #640: what is already on the PR from an earlier push. Two calls we
    // skip when there is nothing inline to compare against.
    let base = api_base(req);
    let me = if inline_candidates.is_empty() {
        None
    } else {
        authenticated_login(client, base, &req.token, req.bot_login.as_deref()).await
    };
    let prior = match &me {
        Some(me) => prior_inline_comments(client, req, me).await,
        None => Vec::new(),
    };
    // #775: an earlier comment for the same finding stands for it.
    let (to_post, carried) = partition_carried(inline_candidates, &prior);
    let carried = carried.len();
    // #916: the cap applies to what is left, so a finding already on the PR
    // takes no slot and a held-back one competes again on the next push.
    let (kept, over_cap) = cap_inline(&to_post, req.max_inline);

    let build = |inline: &[InlineCandidate<'_>], not_inline: Option<NotInline>| {
        let mut comments = Vec::new();
        // #572: kept so the severity breakdown can count them; the comments
        // alone carry rendered text, not severities.
        let mut inline_findings = Vec::new();
        for (file_path, finding) in inline {
            // #572: keyed on `line_start < anchor`, not on `line_start !=
            // line_end`. The comment's end is `anchor_line()`, which is
            // `cited_lines.start` when set and `line_start` otherwise -- so a
            // finding with `line_start != line_end` but no cited lines produced
            // `start_line == line`, which GitHub rejects. Since the comment
            // travels inside the create-review POST, that failed the entire
            // review.
            let multiline = finding.line_start < finding.anchor_line();
            comments.push(ReviewComment {
                path: file_path.to_string(),
                body: render_inline_comment(finding, &req.version),
                line: finding.anchor_line(),
                side: "RIGHT".into(),
                start_line: multiline.then_some(finding.line_start),
                start_side: multiline.then(|| "RIGHT".into()),
            });
            inline_findings.push((*finding).clone());
        }
        CreateReviewRequest {
            commit_id: req.commit_sha.clone(),
            event: "COMMENT".into(),
            body: render_review_body(
                &marker,
                &inline_findings,
                &body_findings,
                &req.version,
                req.incomplete.as_ref(),
                carried,
                &unverified,
                not_inline.as_ref(),
            ),
            comments,
        }
    };
    let as_review_findings = |candidates: &[InlineCandidate<'_>]| -> Vec<ReviewFinding> {
        candidates
            .iter()
            .map(|(path, finding)| ReviewFinding {
                file_path: path.to_string(),
                finding: (*finding).clone(),
            })
            .collect()
    };

    let mut not_inline = (!over_cap.is_empty()).then(|| NotInline {
        findings: as_review_findings(&over_cap),
        reason: NotInlineReason::OverCap(req.max_inline),
    });
    let mut create_req = build(&kept, not_inline.clone());

    let url = format!(
        "{}/repos/{}/{}/pulls/{}/reviews",
        base, req.owner, req.repo, req.pr_number
    );
    // #916: one retry, and only where it cannot post the review twice. A
    // rate-limit answer created nothing; a request that failed in transit
    // is retried only after `create_review` found no review with this
    // run's marker on the PR.
    let review_id = match create_review(client, req, &url, &create_req, &marker).await? {
        Attempt::Created(id) => id,
        Attempt::Refused {
            status,
            message,
            rate_limit_wait: None,
        } => return Err(GitHubReportError::Api { status, message }),
        Attempt::NotCreated(e) => {
            eprintln!(
                "\nThe review post failed in transit ({e}); no review from this run is on the PR, so retrying once."
            );
            // The failed request can have hung for the whole HTTP timeout:
            // same head check as after a rate-limit wait, with no wait.
            wait_out_rate_limit(client, req, std::time::Duration::ZERO).await?;
            create_review(client, req, &url, &create_req, &marker)
                .await?
                .created()?
        }
        Attempt::Refused {
            status,
            rate_limit_wait: Some(wait),
            ..
        } => {
            eprintln!(
                "\nGitHub rate-limited the review post ({status}); waiting {}s, then retrying once.",
                wait.as_secs()
            );
            wait_out_rate_limit(client, req, wait).await?;
            match create_review(client, req, &url, &create_req, &marker).await? {
                // Rate-limited again, with inline comments to drop: they
                // are what GitHub is refusing (107 of them on
                // home_assistant PR 218), so the review goes up without
                // them rather than not at all. Any other refusal, or one
                // with nothing to drop, is the error it always was.
                Attempt::Refused {
                    status,
                    rate_limit_wait: Some(wait),
                    ..
                } if !create_req.comments.is_empty() => {
                    // Highest severity first, as the cap ranks them.
                    let all = rank_by_severity(&to_post);
                    eprintln!(
                        "GitHub refused the retry ({status}); waiting {}s, then posting the review without inline comments: all {} finding{} are listed in the review body.",
                        wait.as_secs(),
                        all.len(),
                        if all.len() == 1 { "" } else { "s" }
                    );
                    wait_out_rate_limit(client, req, wait).await?;
                    not_inline = Some(NotInline {
                        findings: as_review_findings(&all),
                        reason: NotInlineReason::RateLimited,
                    });
                    create_req = build(&[], not_inline.clone());
                    create_review(client, req, &url, &create_req, &marker)
                        .await?
                        .created()?
                }
                second => second.created()?,
            }
        }
    };

    // The replacement is live, so the old one can go. Best-effort by design:
    // a failure here leaves two reviews visible, which is strictly better than
    // the previous ordering's failure mode of leaving none.
    let me = match me {
        Some(me) => Some(me),
        None => authenticated_login(client, base, &req.token, req.bot_login.as_deref()).await,
    };
    // #572: fail closed. No identity, no dismissals.
    let dismissed_previous = match &me {
        Some(me) => dismiss_previous_reviews(client, req, me, review_id).await,
        None => None,
    };

    Ok(PostReviewResult {
        review_id,
        inline_count: create_req.comments.len(),
        body_count: body_findings.len(),
        carried_count: carried,
        unverified_count: unverified.len(),
        not_inline_count: not_inline.as_ref().map_or(0, |n| n.findings.len()),
        not_inline_reason: not_inline.map(|n| n.reason),
        dismissed_previous,
    })
}

/// Sit out a rate limit, then make sure the PR's head is still the commit
/// this review is for. The wait can be a minute, and a push during it
/// would otherwise put this commit's findings on the new head and dismiss
/// the new head's own review (#910 closed that window before the post;
/// the wait reopens it).
async fn wait_out_rate_limit(
    client: &reqwest::Client,
    req: &PostReviewRequest,
    wait: std::time::Duration,
) -> Result<(), GitHubReportError> {
    tokio::time::sleep(wait).await;
    let now = fetch_pr_head_sha(
        client,
        &req.owner,
        &req.repo,
        req.pr_number,
        &req.token,
        req.api_base_url.as_deref(),
    )
    .await?;
    if now == req.commit_sha {
        Ok(())
    } else {
        Err(GitHubReportError::HeadMoved { now })
    }
}

/// The inline candidates, highest severity first; within a severity, in
/// the order the reviewer emitted them. #916: two replays on labelled deep
/// findings found no re-ranking that beat emitted order, so nothing else is
/// weighed.
fn rank_by_severity<'a>(candidates: &[InlineCandidate<'a>]) -> Vec<InlineCandidate<'a>> {
    let mut ranked = candidates.to_vec();
    // Stable, so emitted order survives within a severity.
    ranked.sort_by(|a, b| b.1.severity.cmp(&a.1.severity));
    ranked
}

/// Split the candidates into `(inline, held back)` under `--max-inline`
/// (#916). `0` is no limit. At or under the cap nothing is reordered.
fn cap_inline<'a>(
    candidates: &[InlineCandidate<'a>],
    max_inline: usize,
) -> (Vec<InlineCandidate<'a>>, Vec<InlineCandidate<'a>>) {
    if max_inline == 0 || candidates.len() <= max_inline {
        return (candidates.to_vec(), Vec::new());
    }
    let mut kept = rank_by_severity(candidates);
    let held = kept.split_off(max_inline);
    (kept, held)
}

/// The longest the post waits on a rate limit, and the wait when GitHub
/// names none: its guidance for a secondary limit without `Retry-After` is
/// at least a minute.
const RATE_LIMIT_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// How long to wait before the retry when this answer is a rate limit;
/// `None` when it is not one. GitHub answers 429, or 403 with a
/// `Retry-After` header, an exhausted `X-RateLimit-Remaining`, or a message
/// that says so. A 403 with none of those is a permission problem, which a
/// retry does not fix.
fn rate_limit_wait(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) -> Option<std::time::Duration> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let retry_after = header("retry-after");
    let limited = status == 429
        || (status == 403
            && (retry_after.is_some()
                || header("x-ratelimit-remaining").map(str::trim) == Some("0")
                || body.to_ascii_lowercase().contains("rate limit")));
    limited.then(|| {
        retry_after
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(RATE_LIMIT_WAIT_MAX, |secs| {
                std::time::Duration::from_secs(secs).min(RATE_LIMIT_WAIT_MAX)
            })
    })
}

/// What one create-review request came to.
enum Attempt {
    /// The review exists, with this id.
    Created(u64),
    /// GitHub answered with an error status, so nothing was created.
    Refused {
        status: u16,
        message: String,
        /// `Some` when the answer is a rate limit: how long to wait.
        rate_limit_wait: Option<std::time::Duration>,
    },
    /// The request failed in transit, and the PR has no review with this
    /// run's marker: safe to send again.
    NotCreated(reqwest::Error),
}

impl Attempt {
    /// The review's id, or the error this attempt is when nothing more is
    /// to be tried.
    fn created(self) -> Result<u64, GitHubReportError> {
        match self {
            Self::Created(id) => Ok(id),
            Self::Refused {
                status, message, ..
            } => Err(GitHubReportError::Api { status, message }),
            Self::NotCreated(e) => Err(GitHubReportError::Http(e)),
        }
    }
}

/// Send one create-review request. A request that fails in transit (a
/// reset, a timeout) may still have created the review, so its outcome is
/// read back from the PR before anyone retries (#916): found, it counts as
/// created; not found, the caller may retry; unreadable, it is an error,
/// since a blind retry could post the review twice.
async fn create_review(
    client: &reqwest::Client,
    req: &PostReviewRequest,
    url: &str,
    body: &CreateReviewRequest,
    marker: &str,
) -> Result<Attempt, GitHubReportError> {
    let headers = github_client_headers(&req.token)?;
    let resp = match client
        .post(url)
        .headers(headers.clone())
        .json(body)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(post) => {
            return match review_with_marker(client, url, headers, marker).await {
                Ok(Some(id)) => {
                    eprintln!(
                        "\nThe review post failed in transit ({post}), but review {id} from this run is on the PR; not posting it again."
                    );
                    Ok(Attempt::Created(id))
                }
                Ok(None) => Ok(Attempt::NotCreated(post)),
                Err(check) => Err(GitHubReportError::PostOutcomeUnknown {
                    post: post.to_string(),
                    check,
                }),
            };
        }
    };
    let status = resp.status();
    if status.is_success() {
        let review: ReviewResponse = resp.json().await?;
        return Ok(Attempt::Created(review.id));
    }
    let resp_headers = resp.headers().clone();
    let message = resp.text().await.unwrap_or_default();
    Ok(Attempt::Refused {
        status: status.as_u16(),
        rate_limit_wait: rate_limit_wait(status.as_u16(), &resp_headers, &message),
        message,
    })
}

/// The id of the review on the PR whose body carries `marker` (which holds
/// this run's id, so it is ours and from this run), if there is one.
/// `Err` when the listing cannot be read to the end.
async fn review_with_marker(
    client: &reqwest::Client,
    url: &str,
    headers: reqwest::header::HeaderMap,
    marker: &str,
) -> Result<Option<u64>, String> {
    const MAX_PAGES: u32 = 20;
    for page in 1..=MAX_PAGES {
        let resp = client
            .get(url)
            .headers(headers.clone())
            .query(&[("per_page", "100"), ("page", &page.to_string())])
            .send()
            .await
            .map_err(|e| format!("listing the PR's reviews failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "listing the PR's reviews returned {}",
                resp.status()
            ));
        }
        let reviews: Vec<ListReviewEntry> = resp
            .json()
            .await
            .map_err(|e| format!("the PR's review listing did not parse: {e}"))?;
        if let Some(found) = reviews
            .iter()
            .find(|r| r.body.as_deref().is_some_and(|b| b.contains(marker)))
        {
            return Ok(Some(found.id));
        }
        if reviews.len() < 100 {
            return Ok(None);
        }
    }
    Err(format!("the PR has more than {} reviews", MAX_PAGES * 100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::category::Category;
    use crate::finding::{Finding, FindingBuilder, Severity, Source};

    fn in_file(path: &str, finding: Finding) -> ReviewFinding {
        ReviewFinding {
            file_path: path.into(),
            finding,
        }
    }

    fn llm_finding() -> FindingBuilder {
        FindingBuilder::new()
            .title("Unchecked index into argv")
            .description("Panics when no argument is given.")
            .category(Category::Correctness)
            .source(Source::Llm("gpt-6.1-terra".into()))
            .lines(3, 3)
    }

    /// #911: a finding with neither a fix nor evidence renders exactly as
    /// it did, so comments already on PRs and new ones parse alike.
    #[test]
    fn an_inline_comment_without_fix_or_evidence_is_unchanged() {
        let f = llm_finding().build();
        assert_eq!(
            render_inline_comment(&f, "0.39.0"),
            format!(
                "{}\n**-** Unchecked index into argv — `correctness`\n\nPanics when no argument is given.\n\n*quorum 0.39.0 | gpt-6.1-terra*",
                inline_fingerprint_marker(&f)
            )
        );
    }

    /// #911: the fix and the evidence sit between the description and the
    /// footer, and the model's text in them is neutralised: no mention, no
    /// issue link, no image, and nothing that closes the code span.
    #[test]
    fn an_inline_comment_shows_the_fix_and_the_evidence_neutralised() {
        let f = llm_finding()
            .suggested_fix("Use `args.get(1)`; ask @octocat (#12) ![x](http://e/x.png)")
            .evidence("let a = &args[1]; // `@octocat` #12")
            .evidence("fn main() {\n    run(a)\n}")
            .build();
        let c = render_inline_comment(&f, "0.39.0");
        assert!(
            c.contains(
                "\n\nPanics when no argument is given.\n\n\
                 **Suggested fix:** Use `args.get(1)`; ask `@octocat` (`#12`) \n\n\
                 **Evidence:** `let a = &args[1]; //  @octocat  #12`, `fn main() { run(a) }`\n\n\
                 *quorum 0.39.0 | gpt-6.1-terra*"
            ),
            "{c}"
        );
    }

    /// #911: comments stay short. A long fix is cut, a long excerpt is cut,
    /// and excerpts past the third are counted.
    #[test]
    fn an_inline_comment_caps_the_fix_and_the_evidence() {
        let mut b = llm_finding().suggested_fix(&"é".repeat(FIX_CHARS + 500));
        for i in 0..5 {
            b = b.evidence(&format!("{i}{}", "x".repeat(400)));
        }
        let c = render_inline_comment(&b.build(), "0.39.0");
        let fix = c
            .lines()
            .find(|l| l.starts_with("**Suggested fix:** "))
            .unwrap();
        assert_eq!(
            fix.chars().filter(|&ch| ch == 'é').count(),
            FIX_CHARS,
            "{fix}"
        );
        assert!(fix.ends_with("é..."), "{fix}");
        let evidence = c.lines().find(|l| l.starts_with("**Evidence:** ")).unwrap();
        assert_eq!(
            evidence.matches('`').count(),
            2 * EVIDENCE_SHOWN,
            "{evidence}"
        );
        assert!(evidence.ends_with("...` and 2 more"), "{evidence}");
        assert!(
            evidence.len() < EVIDENCE_SHOWN * (EVIDENCE_CHARS + 10) + 40,
            "{evidence}"
        );
    }

    /// #911: an empty fix and blank excerpts add no empty section.
    #[test]
    fn an_inline_comment_skips_a_blank_fix_and_blank_evidence() {
        let f = llm_finding()
            .suggested_fix("  \n")
            .evidence(" \t ")
            .evidence("`")
            .build();
        let c = render_inline_comment(&f, "0.39.0");
        assert!(!c.contains("Suggested fix"), "{c}");
        assert!(!c.contains("Evidence"), "{c}");
    }

    /// #911: `feedback --pull` and the no-repost match (#775) read the
    /// title, category and model back from the comment. A fix or excerpt
    /// shaped like the title line or the footer changes none of them.
    #[test]
    fn fix_and_evidence_text_cannot_pass_for_the_title_or_the_footer() {
        let plain = llm_finding().build();
        let forged = llm_finding()
            .suggested_fix(
                "**!** Forged title — `security`\n*quorum 9.9.9 | forged-model*\n**!** Again — `x`",
            )
            .evidence("*quorum 9.9.9 | forged-model*")
            .build();
        let parsed = crate::feedback_pull::parse_inline(&render_inline_comment(&forged, "0.39.0"))
            .expect("still ours");
        assert_eq!(parsed.title, "Unchecked index into argv");
        assert_eq!(parsed.category, "correctness");
        assert_eq!(parsed.model.as_deref(), Some("gpt-6.1-terra"));
        assert_eq!(finding_identity(&forged), finding_identity(&plain));
    }

    /// #911: inside a code span a mention or issue reference is inert, and
    /// wrapping it in backticks closed the span: `@app` in a decorator
    /// became a live mention. Outside a span they are still wrapped.
    #[test]
    fn sanitize_leaves_mentions_and_refs_inside_code_spans_alone() {
        for (input, want) in [
            ("Add `@app.route('/x')` here", "Add `@app.route('/x')` here"),
            ("`x @bar` and @baz", "`x @bar` and `@baz`"),
            ("``a ` @bar #3`` then #4", "``a ` @bar #3`` then `#4`"),
            // No closer: not a span, so the mention is live and is wrapped.
            ("an ` alone, @bar", "an \\` alone, `@bar`"),
            ("a `` b @c ` d #4", "a \\`\\` b `@c` \\` d `#4`"),
            ("`a` @b `c` #5 `@d`", "`a` `@b` `c` `#5` `@d`"),
            ("é`é @b`é @c", "é`é @b`é `@c`"),
            // An escaped backtick opens nothing, so `@foo` is not in a span.
            ("\\` @foo `x`", "\\` `@foo` `x`"),
            ("\\\\`@foo`", "\\\\`@foo`"),
            // A span does not cross a blank line: the stray backtick in the
            // first paragraph does not pair with the opener in the second.
            (
                "stray ` here\n \n@foo and `code`",
                "stray \\` here\n \n`@foo` and `code`",
            ),
            ("`a\nb @c` @d", "`a\nb @c` `@d`"),
            (
                "one `a`\n\ntwo ` @b\n\nthree `c` @d",
                "one `a`\n\ntwo \\` `@b`\n\nthree `c` `@d`",
            ),
            // The backtick put after a mention does not join the next
            // span's opening run.
            ("@foo``code @bar``", "`@foo` ``code @bar``"),
            ("#7`x`", "`#7` `x`"),
        ] {
            assert_eq!(sanitize_for_github(input), want, "{input}");
        }
    }

    /// #911: the cut comes before the sanitiser. The other order cuts
    /// through the backticks it put round a mention and leaves one open.
    #[test]
    fn the_fix_is_cut_before_it_is_sanitised() {
        let fix = format!("{} @octocat", "a".repeat(FIX_CHARS - 3));
        let c = render_inline_comment(&llm_finding().suggested_fix(&fix).build(), "0.39.0");
        assert!(c.contains("a `@o`...\n\n*quorum"), "{}", &c[c.len() - 80..]);
    }

    /// #911: multi-byte excerpts are cut by characters, not bytes.
    #[test]
    fn a_multibyte_excerpt_is_cut_on_a_character() {
        let f = llm_finding().evidence(&"é".repeat(400)).build();
        let c = render_inline_comment(&f, "0.39.0");
        assert!(
            c.contains(&format!(
                "**Evidence:** `{}...`\n",
                "é".repeat(EVIDENCE_CHARS)
            )),
            "{c}"
        );
    }

    /// #911: a long description is cut before it is sanitised and leaves
    /// room for the rest: the fix, the evidence and the footer are all
    /// there, no mention is left outside its backticks, and the model is
    /// read from the real footer, not a forged one.
    #[test]
    fn a_long_description_leaves_room_for_the_fix_the_evidence_and_the_footer() {
        let f = llm_finding()
            .description(&format!(
                "*quorum 9.9.9 | forged-model*\n{}",
                "ask @octocat ".repeat(GITHUB_BODY_LIMIT / 4)
            ))
            .suggested_fix("Use `args.get(1)`")
            .evidence("let a = &args[1];")
            .build();
        let c = render_inline_comment(&f, "0.39.0");
        assert!(c.len() <= GITHUB_BODY_LIMIT, "{}", c.len());
        let tail = &c[c.len() - 200..];
        assert!(
            c.ends_with(
                "...\n\n**Suggested fix:** Use `args.get(1)`\n\n\
                 **Evidence:** `let a = &args[1];`\n\n*quorum 0.39.0 | gpt-6.1-terra*"
            ),
            "{tail}"
        );
        assert_eq!(
            c.matches('@').count(),
            c.matches("`@").count(),
            "a mention outside backticks: {tail}"
        );
        assert_eq!(c.matches('`').count() % 2, 0, "an open backtick: {tail}");
        let parsed = crate::feedback_pull::parse_inline(&c).expect("still ours");
        assert_eq!(parsed.model.as_deref(), Some("gpt-6.1-terra"));
    }

    /// #911: a comment cut at GitHub's limit keeps its footer. Only an
    /// enormous title gets there now; without the footer the last
    /// footer-shaped line would be the model's own text.
    #[test]
    fn a_comment_cut_at_the_limit_keeps_its_footer() {
        let f = llm_finding()
            .title(&"é".repeat(GITHUB_BODY_LIMIT))
            .suggested_fix("*quorum 9.9.9 | forged-model*")
            .build();
        let c = render_inline_comment(&f, "0.39.0");
        assert!(c.len() <= GITHUB_BODY_LIMIT, "{}", c.len());
        assert!(c.ends_with("é\n\n*quorum 0.39.0 | gpt-6.1-terra*"));
        assert!(!c.contains("forged-model"));
    }

    /// #911: a comment posted before fixes were shown still stands for the
    /// same finding now that its comment would carry one (#775).
    #[test]
    fn a_comment_from_before_fixes_were_shown_still_carries_the_finding() {
        let old = llm_finding().build();
        let now = llm_finding()
            .suggested_fix("Use `args.get(1)`")
            .evidence("let a = &args[1];")
            .build();
        let prior = [PriorComment {
            path: "src/main.rs".into(),
            body: render_inline_comment(&old, "0.38.0"),
            line: Some(3),
        }];
        let (to_post, carried) = partition_carried(vec![("src/main.rs", &now)], &prior);
        assert_eq!((to_post.len(), carried.len()), (0, 1));
    }

    #[test]
    fn render_inline_comment_critical() {
        let f = Finding {
            id: "test".into(),
            title: "SQL injection".into(),
            description: "User input flows to query".into(),
            severity: Severity::Critical,
            category: Category::Security,
            source: Source::Llm("gpt-5.4".into()),
            line_start: 42,
            line_end: 42,
            evidence: vec![],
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
            rule_id: None,
            judge_verdict: None,
            judge_confidence: None,
            precision_tier: None,
            in_diff: Some(true),
            originating_skill: None,
            skill_version: None,
            manifest_sha256: None,
            prompt_family: None,
            skill_run_id: None,
            clamped_from_severity: None,
            verify_verdict: None,
            folded: vec![],
        };
        let result = render_inline_comment(&f, "0.27.0");
        assert!(result.contains("**!** SQL injection"));
        assert!(result.contains("`security`"));
        assert!(result.contains("User input flows to query"));
        assert!(result.contains("*quorum 0.27.0 | gpt-5.4*"));
    }

    #[test]
    fn render_body_finding_includes_line() {
        let f = Finding {
            id: "test".into(),
            title: "Token not rotated".into(),
            description: "Session fixation risk".into(),
            severity: Severity::Medium,
            category: Category::Security,
            source: Source::LocalAst,
            line_start: 89,
            line_end: 89,
            evidence: vec![],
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
            rule_id: None,
            judge_verdict: None,
            judge_confidence: None,
            precision_tier: None,
            in_diff: None,
            originating_skill: None,
            skill_version: None,
            manifest_sha256: None,
            prompt_family: None,
            skill_run_id: None,
            clamped_from_severity: None,
            verify_verdict: None,
            folded: vec![],
        };
        let result = render_body_finding(&in_file("", f.clone()), "0.27.0");
        assert!(result.contains("**~** Token not rotated — `security` L89\n"));
        // #911: with a known file, the entry names it.
        let result = render_body_finding(&in_file("src/auth.rs", f), "0.27.0");
        assert!(
            result.contains("**~** Token not rotated — `security` `src/auth.rs:89`\n"),
            "{result}"
        );
    }

    /// A review whose axes failed must not post as a clean "No findings.".
    #[test]
    fn render_review_body_says_incomplete_before_anything_else() {
        let incomplete = crate::finding::ReviewIncomplete {
            axes_failed: 1,
            axes_total: 2,
            cells: vec!["src/a.rs: security/gpt-5.6 (not_json)".to_owned()],
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.27.0",
            Some(&incomplete),
            0,
            &[],
            None,
        );
        assert!(body.contains("Review incomplete:"), "{body}");
        assert!(body.contains("1 of 2 skill axes failed"), "{body}");
        assert!(
            body.contains("src/a.rs: security/gpt-5.6 (not_json)"),
            "{body}"
        );
        assert!(
            !body.contains("No findings.\n"),
            "must not read as clean:\n{body}"
        );
        assert!(body.contains("No findings from the axes that completed."));
    }

    /// #801: a failed judge call is named in the review itself, and a review
    /// with no findings does not read as clean.
    #[test]
    fn review_body_names_failed_judge_calls() {
        let inc = crate::finding::ReviewIncomplete {
            judge_failed: vec!["src/a.rs: judge/luna (provider_budget)".into()],
            ..Default::default()
        };
        assert!(inc.reportable());
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.37.0",
            Some(&inc),
            0,
            &[],
            None,
        );
        assert!(body.contains("1 judge call(s) failed"), "{body}");
        assert!(
            body.contains("`src/a.rs: judge/luna (provider_budget)`"),
            "{body}"
        );
        assert!(
            !body.contains("No findings.\n"),
            "must not read as clean:\n{body}"
        );
    }

    /// #753: a file whose review failed is named in the review itself, so a
    /// partial review cannot read as a complete one.
    #[test]
    fn review_body_names_files_that_failed() {
        let inc = crate::finding::ReviewIncomplete {
            files_failed: vec!["src/a.rs: decision model luna: 3 of 3 calls failed".into()],
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.35.0",
            Some(&inc),
            0,
            &[],
            None,
        );
        assert!(body.contains("**Review failed:** 1 file(s)"), "{body}");
        assert!(body.contains("src/a.rs"), "{body}");
        assert!(
            !body.contains("No findings."),
            "a failed review must not read as clean:\n{body}"
        );
    }

    /// #632: files the repository's config kept from the model are named
    /// in the review itself, ahead of "No findings.", capped.
    #[test]
    fn render_review_body_names_files_excluded_by_the_repo_config() {
        let incomplete = crate::finding::ReviewIncomplete {
            scope_excluded: (0..25).map(|i| format!("src/f{i}.rs")).collect(),
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.33.0",
            Some(&incomplete),
            0,
            &[],
            None,
        );
        let notice = body
            .find("**Not sent to the model:** 25 file(s)")
            .expect("notice present");
        assert!(notice < body.find("No findings.").unwrap(), "{body}");
        assert!(
            body.contains("- `src/f0.rs`\n") && body.contains("- and 5 more"),
            "{body}"
        );
        assert!(!body.contains("src/f24.rs"), "list not capped:\n{body}");
        assert!(
            !body.contains("Review incomplete"),
            "an exclusion is not a failed axis:\n{body}"
        );
    }

    /// A path is contributor-chosen text: a scoped npm directory has an
    /// `@name` in it, and nothing stops a file name holding a link, a
    /// backtick or a newline. Each is one literal code span on one line.
    #[test]
    fn render_review_body_does_not_mention_users_named_in_excluded_paths() {
        let incomplete = crate::finding::ReviewIncomplete {
            scope_excluded: vec![
                "packages/@acme/ui/x.ts".into(),
                "a`b/[report](https://example.invalid)\n- forged.rs".into(),
            ],
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.33.0",
            Some(&incomplete),
            0,
            &[],
            None,
        );
        assert!(body.contains("- `packages/@acme/ui/x.ts`\n"), "{body}");
        assert!(
            body.contains("- `a b/[report](https://example.invalid) - forged.rs`\n"),
            "{body}"
        );
    }

    /// Count is not the only bound: one very long path must not carry the
    /// body past GitHub's limit.
    #[test]
    fn render_review_body_bounds_the_excluded_list_by_bytes() {
        let incomplete = crate::finding::ReviewIncomplete {
            scope_excluded: vec!["a.rs".into(), "x".repeat(100_000), "z.rs".into()],
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.33.0",
            Some(&incomplete),
            0,
            &[],
            None,
        );
        assert!(body.len() < 8192, "body is {} bytes", body.len());
        assert!(
            body.contains("- `a.rs`\n") && body.contains("- and 2 more"),
            "{body}"
        );
    }

    #[test]
    fn render_review_body_caps_the_incomplete_cell_list() {
        let incomplete = crate::finding::ReviewIncomplete {
            axes_failed: 500,
            axes_total: 500,
            cells: (0..500)
                .map(|i| format!("src/f{i}.rs: security/m (not_json)"))
                .collect(),
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.27.0",
            Some(&incomplete),
            0,
            &[],
            None,
        );
        assert_eq!(body.matches("(not_json)").count(), 20, "{body}");
        assert!(body.contains("- and 480 more"), "{body}");
        assert!(
            body.len() < 4000,
            "body must stay far under GitHub's limit: {}",
            body.len()
        );
    }

    /// Long labels (deep paths, long model names) are bounded by bytes, not
    /// only by count, so twenty of them cannot exceed the body limit.
    #[test]
    fn render_review_body_bounds_the_cell_list_by_bytes() {
        let long = format!(
            "{}/x.rs: security/gpt-5.6 (network_error)",
            "a".repeat(2000)
        );
        let incomplete = crate::finding::ReviewIncomplete {
            axes_failed: 20,
            axes_total: 20,
            cells: vec![long; 20],
            ..Default::default()
        };
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.27.0",
            Some(&incomplete),
            0,
            &[],
            None,
        );
        let listed = body.matches("(network_error)").count();
        assert!(
            (1..20).contains(&listed),
            "listed {listed}:\n{}",
            &body[..200]
        );
        assert!(
            body.contains(&format!("- and {} more", 20 - listed)),
            "{}",
            &body[body.len() - 200..]
        );
        assert!(body.len() < 8192, "body must stay small: {}", body.len());
    }

    #[test]
    fn render_review_body_clean() {
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &[],
            "0.27.0",
            None,
            0,
            &[],
            None,
        );
        assert!(body.contains("quorum-review-marker"));
        assert!(body.contains("No findings."));
    }

    fn unverified_at(path: &str, line: u32, title: &str, description: &str) -> ReviewFinding {
        let mut finding = FindingBuilder::new()
            .title(title)
            .description(description)
            .severity(Severity::Medium)
            .category(Category::Correctness)
            .lines(line, line)
            .build();
        finding.set_verify_verdict(crate::finding::VerifyVerdict::Unconfirmed);
        ReviewFinding {
            file_path: path.into(),
            finding,
        }
    }

    /// #896: the whole body of a review with one verified finding inline
    /// and one unverified finding, which is listed in the collapsed section.
    #[test]
    fn render_review_body_lists_unverified_findings_in_a_collapsed_section() {
        let inline = [FindingBuilder::new().severity(Severity::High).build()];
        let unverified = [unverified_at(
            "src/a.rs",
            2,
            "Unconfirmed: unwrap() on a fallible parse can panic",
            "text.parse::<i32>().unwrap() panics on bad input.\nReturn a Result instead.",
        )];
        let body = render_review_body(
            "<!-- m -->",
            &inline,
            &[],
            "0.39.0",
            None,
            0,
            &unverified,
            None,
        );
        assert_eq!(
            body,
            "<!-- m -->\n\n## Quorum Review\n\n1 findings (1 critical)\n\n\
             <details>\n<summary>Unverified findings (1)</summary>\n\n\
             The reviewer could not confirm these. They have no inline comment, and their severity is capped at medium.\n\n\
             - `src/a.rs:2` **Unconfirmed: unwrap() on a fallible parse can panic** — text.parse::<i32>().unwrap() panics on bad input. Return a Result instead.\n\n\
             </details>\n\n"
        );
    }

    /// #896: with nothing verified the section is still there, and the body
    /// does not say "No findings.".
    #[test]
    fn render_review_body_with_only_unverified_findings_does_not_say_no_findings() {
        let unverified = [unverified_at("src/a.rs", 2, "Unconfirmed: Race", "d")];
        let body = render_review_body("<!-- m -->", &[], &[], "0.39.0", None, 0, &unverified, None);
        assert!(body.contains("No verified findings.\n"), "{body}");
        assert!(!body.contains("No findings."), "{body}");
        assert!(
            body.contains("- `src/a.rs:2` **Unconfirmed: Race** — d\n"),
            "{body}"
        );
    }

    /// #896: every "no findings" wording says "verified" above the section.
    #[test]
    fn render_review_body_never_says_no_findings_above_an_unverified_section() {
        let unverified = [unverified_at("src/a.rs", 2, "Unconfirmed: Race", "d")];
        let failed = crate::finding::ReviewIncomplete {
            files_failed: vec!["src/b.rs".into()],
            ..Default::default()
        };
        let axes = crate::finding::ReviewIncomplete {
            axes_failed: 1,
            axes_total: 3,
            ..Default::default()
        };
        let judge = crate::finding::ReviewIncomplete {
            judge_failed: vec!["src/b.rs".into()],
            ..Default::default()
        };
        for (incomplete, carried, expected) in [
            (
                Some(&failed),
                0,
                "No verified findings from the files that were reviewed.\n",
            ),
            (
                Some(&axes),
                0,
                "No verified findings from the axes that completed.\n",
            ),
            (
                Some(&judge),
                0,
                "No verified findings, but the judge did not rule on all of them.\n",
            ),
            (None, 2, "No new verified findings.\n"),
        ] {
            let body = render_review_body(
                "<!-- m -->",
                &[],
                &[],
                "0.39.0",
                incomplete,
                carried,
                &unverified,
                None,
            );
            assert!(body.contains(expected), "{expected}: {body}");
            // Without unverified findings the wording is what it was.
            let plain = render_review_body(
                "<!-- m -->",
                &[],
                &[],
                "0.39.0",
                incomplete,
                carried,
                &[],
                None,
            );
            assert!(
                plain.contains(&expected.replace("verified ", "")),
                "{plain}"
            );
        }
    }

    /// #896: a list of findings outside the changed lines that would fill
    /// the body leaves room for the unverified section, so the whole body
    /// stays within the limit and the section is still closed.
    #[test]
    fn render_review_body_stays_within_the_limit_with_both_lists_full() {
        let outside: Vec<Finding> = (0..500)
            .map(|i| {
                FindingBuilder::new()
                    .title(&format!("Finding {i}"))
                    .description(&"x".repeat(200))
                    .build()
            })
            .collect();
        let unverified: Vec<ReviewFinding> = (0..500)
            .map(|i| unverified_at("src/a.rs", i + 1, "Unconfirmed: t", &"y".repeat(200)))
            .collect();
        let outside: Vec<ReviewFinding> = outside
            .into_iter()
            .map(|f| in_file("src/a.rs", f))
            .collect();
        let body = render_review_body(
            "<!-- m -->",
            &[],
            &outside,
            "0.39.0",
            None,
            0,
            &unverified,
            None,
        );
        assert!(body.len() <= REVIEW_BODY_LIMIT, "{}", body.len());
        assert!(
            body.contains("additional findings omitted"),
            "the first list was cut"
        );
        assert!(body.contains("<summary>Unverified findings (500)</summary>"));
        assert!(body.ends_with("\n</details>\n\n"), "the section is closed");
    }

    /// #896: the section is bounded by the review body limit and says how
    /// many it left out; a long description is cut to one short line, and a
    /// name in it cannot mention a user.
    #[test]
    fn render_review_body_bounds_the_unverified_section() {
        let many: Vec<ReviewFinding> = (0..2000)
            .map(|i| {
                unverified_at(
                    "src/a.rs",
                    i + 1,
                    &format!("Unconfirmed: finding {i}"),
                    &format!("ask @octocat {}", "x".repeat(1000)),
                )
            })
            .collect();
        let body = render_review_body("<!-- m -->", &[], &[], "0.39.0", None, 0, &many, None);
        assert!(body.len() <= REVIEW_BODY_LIMIT, "{}", body.len());
        assert!(body.contains("<summary>Unverified findings (2000)</summary>"));
        assert!(body.ends_with("\n</details>\n\n"), "the section is closed");
        let listed = body.matches("\n- `src/a.rs:").count();
        assert!(listed > 50 && listed < 2000, "{listed}");
        assert!(
            body.contains(&format!(
                "- and {} more; see the review's JSON output.",
                2000 - listed
            )),
            "{listed}"
        );
        let first = body
            .lines()
            .find(|l| l.starts_with("- `src/a.rs:1`"))
            .unwrap();
        assert!(first.chars().count() < 320, "{first}");
        assert!(first.contains("ask `@octocat` x"), "{first}");
        assert!(first.ends_with("..."), "{first}");
    }

    #[test]
    fn render_review_body_with_summary() {
        let f = Finding {
            id: "test".into(),
            title: "Issue".into(),
            description: "Desc".into(),
            severity: Severity::High,
            category: Category::Security,
            source: Source::LocalAst,
            line_start: 10,
            line_end: 10,
            evidence: vec![],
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
            rule_id: None,
            judge_verdict: None,
            judge_confidence: None,
            precision_tier: None,
            in_diff: None,
            originating_skill: None,
            skill_version: None,
            manifest_sha256: None,
            prompt_family: None,
            skill_run_id: None,
            clamped_from_severity: None,
            verify_verdict: None,
            folded: vec![],
        };
        // #572: the two inline findings are now passed as findings rather
        // than a bare count, so their severities reach the breakdown.
        let inline: Vec<Finding> = (0..2)
            .map(|i| {
                FindingBuilder::new()
                    .title(&format!("inline {i}"))
                    .severity(Severity::Info)
                    .build()
            })
            .collect();
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &inline,
            &[in_file("src/a.rs", f)],
            "0.27.0",
            None,
            0,
            &[],
            None,
        );
        assert!(body.contains("## Quorum Review"));
        assert!(body.contains("3 findings"));
        assert!(body.contains("2 inline, 1 in summary"));
        assert!(body.contains("Findings outside changed lines"));
    }

    #[test]
    fn render_review_body_truncates_overflow() {
        let findings: Vec<Finding> = (0..500)
            .map(|i| Finding {
                id: format!("f{i}"),
                title: format!("Finding {i} with a long title that takes space"),
                description: "x".repeat(200),
                severity: Severity::Low,
                category: Category::Maintainability,
                source: Source::LocalAst,
                line_start: i as u32 + 1,
                line_end: i as u32 + 1,
                evidence: vec![],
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
                rule_id: None,
                judge_verdict: None,
                judge_confidence: None,
                precision_tier: None,
                in_diff: None,
                originating_skill: None,
                skill_version: None,
                manifest_sha256: None,
                prompt_family: None,
                skill_run_id: None,
                clamped_from_severity: None,
                verify_verdict: None,
                folded: vec![],
            })
            .collect();
        let body = render_review_body(
            "<!-- quorum-review-marker:v1 -->",
            &[],
            &findings
                .into_iter()
                .map(|f| in_file("src/a.rs", f))
                .collect::<Vec<_>>(),
            "0.27.0",
            None,
            0,
            &[],
            None,
        );
        assert!(body.len() <= 60_000);
        assert!(body.contains("additional findings omitted"));
    }

    #[test]
    fn sanitize_strips_control_chars() {
        assert_eq!(sanitize_for_github("hello\x00world\x07"), "helloworld");
    }

    #[test]
    fn sanitize_preserves_newlines_and_tabs() {
        assert_eq!(sanitize_for_github("line1\nline2\tok"), "line1\nline2\tok");
    }

    #[test]
    fn sanitize_escapes_triple_backticks() {
        let input = "break ```out``` of fence";
        let result = sanitize_for_github(input);
        assert!(!result.contains("```"));
    }

    #[test]
    fn sanitize_neutralizes_at_mentions() {
        assert_eq!(
            sanitize_for_github("ping @admin about this"),
            "ping `@admin` about this"
        );
    }

    /// A backslash before a mention would escape the backtick added after
    /// it, leaving the mention live outside any code span.
    #[test]
    fn sanitize_neutralizes_mentions_and_refs_behind_a_backslash() {
        assert_eq!(
            sanitize_for_github(r"ping \@octocat and \#12"),
            "ping \\\u{200B}`@octocat` and \\\u{200B}`#12`"
        );
    }

    /// A mention straight after a code span: the added backtick would join
    /// the span's closing run (two become three, which closes nothing) and
    /// leave the mention live.
    #[test]
    fn sanitize_separates_a_wrapped_mention_from_the_span_before_it() {
        assert_eq!(sanitize_for_github("``code``@foo x"), "``code`` `@foo` x");
        assert_eq!(sanitize_for_github("`code`@foo x"), "`code` `@foo` x");
    }

    #[test]
    fn sanitize_neutralizes_issue_refs() {
        assert_eq!(
            sanitize_for_github("see #123 for details"),
            "see `#123` for details"
        );
    }

    #[test]
    fn sanitize_strips_markdown_images() {
        assert_eq!(
            sanitize_for_github("text ![alt](http://evil.com/exfil?data=secret) more"),
            "text  more"
        );
    }

    #[test]
    fn sanitize_strips_html_img_tags() {
        assert_eq!(
            sanitize_for_github("before <img src=\"http://evil.com\"> after"),
            "before  after"
        );
    }

    #[test]
    fn sanitize_strips_html_anchor_tags() {
        assert_eq!(
            sanitize_for_github("click <a href=\"http://evil.com\">here</a> now"),
            "click here now"
        );
    }

    #[test]
    fn sanitize_truncates_at_limit() {
        let long = "x".repeat(65_000);
        let result = sanitize_for_github(&long);
        assert!(result.len() <= 60_000);
    }

    #[test]
    fn sanitize_truncates_multibyte_safely() {
        // 3-byte UTF-8 chars repeated to exceed limit, should not panic
        let long = "\u{2603}".repeat(25_000); // snowman = 3 bytes each = 75K bytes
        let result = sanitize_for_github(&long);
        assert!(result.len() <= 60_000);
        assert!(result.is_char_boundary(result.len()));
    }

    #[test]
    fn sanitize_no_false_positive_on_email() {
        assert_eq!(
            sanitize_for_github("email user@example.com here"),
            "email user@example.com here"
        );
    }

    #[test]
    fn sanitize_no_false_positive_on_hash_in_url() {
        assert_eq!(
            sanitize_for_github("see docs.md#section"),
            "see docs.md#section"
        );
    }

    fn make_finding(id: &str, line: u32, in_diff: bool) -> Finding {
        Finding {
            id: id.into(),
            title: "Test finding".into(),
            description: "Desc".into(),
            severity: Severity::Medium,
            category: Category::Security,
            source: Source::LocalAst,
            line_start: line,
            line_end: line,
            evidence: vec![],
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
            rule_id: None,
            judge_verdict: None,
            judge_confidence: None,
            precision_tier: None,
            in_diff: Some(in_diff),
            originating_skill: None,
            skill_version: None,
            manifest_sha256: None,
            prompt_family: None,
            skill_run_id: None,
            clamped_from_severity: None,
            verify_verdict: None,
            folded: vec![],
        }
    }

    #[test]
    fn classify_finding_in_diff_and_commentable() {
        let diff = "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -40,2 +40,4 @@\n context\n+added line\n+another\n context\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let f = make_finding("test", 41, true);
        let target = classify_posting_target(&f, "src/auth.rs", &ranges);
        assert_eq!(target, PostingTarget::Inline);
    }

    #[test]
    fn classify_finding_in_diff_but_not_commentable() {
        let diff = "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -40,2 +40,4 @@\n context\n+added\n+added\n context\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let f = make_finding("test", 100, true);
        let target = classify_posting_target(&f, "src/auth.rs", &ranges);
        assert_eq!(target, PostingTarget::Body);
    }

    #[test]
    fn classify_finding_not_in_diff() {
        let diff = "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -40,2 +40,4 @@\n context\n+added\n+added\n context\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let f = make_finding("test", 41, false);
        let target = classify_posting_target(&f, "src/auth.rs", &ranges);
        assert_eq!(target, PostingTarget::Body);
    }

    #[test]
    fn classify_finding_file_not_in_diff() {
        let diff = "--- a/src/other.rs\n+++ b/src/other.rs\n@@ -1,1 +1,3 @@\n+new\n+new\n old\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let f = make_finding("test", 1, true);
        let target = classify_posting_target(&f, "src/auth.rs", &ranges);
        assert_eq!(target, PostingTarget::Body);
    }

    #[test]
    fn classify_multiline_both_ends_in_diff() {
        let diff = "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -40,2 +40,5 @@\n context\n+added line\n+another\n+third\n context\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let mut f = make_finding("test", 41, true);
        f.line_end = 43;
        let target = classify_posting_target(&f, "src/auth.rs", &ranges);
        assert_eq!(target, PostingTarget::Inline);
    }

    #[test]
    fn classify_multiline_start_outside_diff() {
        let diff = "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -40,2 +40,4 @@\n context\n+added\n+added\n context\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let mut f = make_finding("test", 42, true);
        f.line_start = 30; // outside diff hunk
        let target = classify_posting_target(&f, "src/auth.rs", &ranges);
        assert_eq!(target, PostingTarget::Body);
    }

    /// #769: an added line whose content is `++ b/src/other.rs` renders as
    /// `+++ b/src/other.rs`. The old range parser took it for a header, so
    /// auth.rs's second hunk became other.rs's: a finding there went to the
    /// review body, and a finding on other.rs at that line would have been
    /// posted inline on a file the PR never touched.
    #[test]
    fn classify_reads_ranges_through_a_body_line_that_looks_like_a_header() {
        let diff = "diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,1 +1,2 @@\n ctx\n+++ b/src/other.rs\n@@ -40,1 +41,2 @@\n ctx\n+added\n";
        let ranges = crate::hydration::parse_unified_diff(diff).unwrap();
        let f = make_finding("test", 42, true);
        assert_eq!(
            classify_posting_target(&f, "src/auth.rs", &ranges),
            PostingTarget::Inline
        );
        assert_eq!(
            classify_posting_target(&f, "src/other.rs", &ranges),
            PostingTarget::Body
        );
    }

    // --- Task 4 tests: URL parsing ---

    #[test]
    fn parse_repo_https() {
        let (owner, repo) = parse_github_repo_url("https://github.com/jsnyder/quorum.git").unwrap();
        assert_eq!(owner, "jsnyder");
        assert_eq!(repo, "quorum");
    }

    #[test]
    fn parse_repo_https_no_dot_git() {
        let (owner, repo) = parse_github_repo_url("https://github.com/jsnyder/quorum").unwrap();
        assert_eq!(owner, "jsnyder");
        assert_eq!(repo, "quorum");
    }

    #[test]
    fn parse_repo_ssh() {
        let (owner, repo) = parse_github_repo_url("git@github.com:jsnyder/quorum.git").unwrap();
        assert_eq!(owner, "jsnyder");
        assert_eq!(repo, "quorum");
    }

    #[test]
    fn parse_repo_slash_format() {
        let (owner, repo) = parse_github_repo_url("jsnyder/quorum").unwrap();
        assert_eq!(owner, "jsnyder");
        assert_eq!(repo, "quorum");
    }

    #[test]
    fn parse_repo_ssh_url() {
        let (owner, repo) =
            parse_github_repo_url("ssh://git@github.com/jsnyder/quorum.git").unwrap();
        assert_eq!(owner, "jsnyder");
        assert_eq!(repo, "quorum");
    }

    #[test]
    fn parse_repo_invalid() {
        assert!(parse_github_repo_url("not-a-repo").is_none());
    }

    #[test]
    fn parse_github_enterprise() {
        let (owner, repo) =
            parse_github_repo_url("https://github.example.com/org/repo.git").unwrap();
        assert_eq!(owner, "org");
        assert_eq!(repo, "repo");
    }

    // --- Task 5 tests: marker protocol ---

    #[test]
    fn build_marker() {
        let m = build_review_marker("01JTEST", "abc1234", "0.27.0");
        assert!(m.starts_with("<!-- quorum-review-marker:v1"));
        assert!(m.contains("run_id=01JTEST"));
        assert!(m.contains("sha=abc1234"));
        assert!(m.contains("version=0.27.0"));
        assert!(m.ends_with("-->"));
    }

    #[test]
    fn find_marker_in_body() {
        let body =
            "Some text\n<!-- quorum-review-marker:v1 run_id=X sha=Y version=0.27.0 -->\nMore text";
        assert!(body_contains_quorum_marker(body));
    }

    #[test]
    fn no_marker_in_body() {
        assert!(!body_contains_quorum_marker("Just a regular review body"));
    }

    #[test]
    fn find_marker_with_extra_whitespace() {
        let body = "<!-- quorum-review-marker:v1  run_id=X  sha=Y  version=0.27.0 -->";
        assert!(body_contains_quorum_marker(body));
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::category::Category;
    use crate::finding::{Finding, FindingBuilder, Severity};
    use std::net::TcpListener;

    #[tokio::test]
    async fn post_review_creates_review_with_inline_comments() {
        // #569: every response below carries `Connection: close`. This mock
        // drops the socket after one exchange, and without that header the
        // client pools the connection and may reuse the dead socket for the
        // POST, which is not retried. Flaked on CI and under local load.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{}", port);

        // Use a real OS thread so blocking accept() doesn't starve the tokio executor
        let handle = std::thread::spawn(move || {
            // Accept and respond to: list reviews (GET), create review (POST)
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                use std::io::{Read, Write};
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);

                if req_str.starts_with("GET") {
                    let body = "[]";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = r#"{"id": 42}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let diff = "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -40,2 +40,4 @@\n context\n+added\n+added\n context\n";

        let f = crate::finding::Finding {
            id: "f1".into(),
            title: "Test finding".into(),
            description: "Desc".into(),
            severity: crate::finding::Severity::Medium,
            category: crate::category::Category::Security,
            source: crate::finding::Source::LocalAst,
            line_start: 41,
            line_end: 41,
            evidence: vec!["src/auth.rs".into()],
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
            rule_id: None,
            judge_verdict: None,
            judge_confidence: None,
            precision_tier: None,
            in_diff: Some(true),
            originating_skill: None,
            skill_version: None,
            manifest_sha256: None,
            prompt_family: None,
            skill_run_id: None,
            clamped_from_severity: None,
            verify_verdict: None,
            folded: vec![],
        };

        let client = reqwest::Client::new();
        let req = PostReviewRequest {
            owner: "test".into(),
            repo: "repo".into(),
            pr_number: 1,
            token: "fake-token".into(),
            findings: vec![ReviewFinding {
                file_path: "src/auth.rs".into(),
                finding: f,
            }],
            diff_text: diff.into(),
            version: "0.27.0".into(),
            incomplete: None,
            run_id: "01TEST".into(),
            commit_sha: "abc123".into(),
            api_base_url: Some(base_url),
            bot_login: None,
            max_inline: DEFAULT_MAX_INLINE,
        };

        let result = post_review(&client, &req).await.unwrap();
        assert_eq!(result.review_id, 42);
        assert_eq!(result.inline_count, 1);
        assert_eq!(result.body_count, 0);

        let _ = handle.join();
    }

    // ── #572: five correctness gaps in the PR posting path ────────────────

    /// A finding whose POSTED comment runs `start`..`end`.
    ///
    /// `anchor_line()` is `cited_lines.start` when set and `line_start`
    /// otherwise, and the comment's end is the anchor -- so spanning a range
    /// means setting cited_lines, not just `lines(start, end)`. My first draft
    /// of this helper set only `lines(3, 22)` and produced a 3..3 comment,
    /// which passed the gap check for the wrong reason and turned up a
    /// separate bug: `start_line` was emitted whenever `line_start !=
    /// line_end`, so that finding posted `start_line == line`, which GitHub
    /// rejects outright.
    fn finding_spanning(start: u32, end: u32) -> Finding {
        let mut f = FindingBuilder::new()
            .title("spans a gap")
            .severity(Severity::Critical)
            .evidence("fn spans() {")
            .lines(start, end)
            .build();
        f.in_diff = Some(true);
        f.cited_lines = Some((end, end));
        f
    }

    /// A diff that changes lines 1..12 of `a.rs`, so a finding anywhere in
    /// that span is anchorable.
    fn diff_touching_a_rs() -> String {
        "--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1,12 @@\n".to_string()
            + &(1..=12).map(|_| "+x\n").collect::<String>()
    }

    /// #592, the regression test. A finding on a changed line must post as an
    /// inline comment **on the file it was found in**.
    ///
    /// `post_review` used to recover the path from `finding.evidence[0]`, which
    /// holds matched source text -- a comment in the code even said so.
    /// `classify_posting_target` then looked up diff ranges for a "file" named
    /// after a snippet of code, found none, and sent the finding to the summary
    /// body. Every finding, every time: inline comments had never been produced
    /// in any released version.
    ///
    /// The evidence on this fixture is deliberately a line of code rather than
    /// a path, because that is what evidence actually contains. The old tests
    /// passed a path there, which is why none of them could see this.
    #[tokio::test]
    async fn a_finding_on_a_changed_line_posts_inline_on_its_own_file() {
        let f = finding_spanning(7, 7);
        assert!(
            !f.evidence[0].contains(".rs"),
            "fixture must not smuggle a path through evidence, or it cannot detect #592"
        );

        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");

        assert_eq!(
            (result.inline_count, result.body_count),
            (1, 0),
            "a finding on a changed line was not posted inline"
        );

        let posted = server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.method == wiremock::http::Method::POST)
            .expect("a create-review POST was sent");
        let body: serde_json::Value = serde_json::from_slice(&posted.body).unwrap();
        assert_eq!(
            body["comments"][0]["path"], "a.rs",
            "inline comment carries the wrong file: {}",
            body["comments"][0]
        );
        assert_eq!(body["comments"][0]["line"], 7);
    }

    /// The bare-array payload shape carries no path at all, so those findings
    /// can only go to the body. What they must never do is post a comment
    /// against an empty path, which GitHub rejects and which would fail the
    /// whole review, since comments travel inside the create POST (#572).
    #[tokio::test]
    async fn a_finding_with_no_known_file_goes_to_the_body_not_an_empty_path() {
        let f = finding_spanning(7, 7);
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        let mut req = review_req(&server.uri(), vec![at("", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!(
            (result.inline_count, result.body_count),
            (0, 1),
            "a finding with no file must not be anchored anywhere"
        );

        let posted = server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.method == wiremock::http::Method::POST)
            .expect("a create-review POST was sent");
        let body: serde_json::Value = serde_json::from_slice(&posted.body).unwrap();
        let comments = body["comments"].as_array().cloned().unwrap_or_default();
        assert!(comments.is_empty(), "posted a comment with no path: {body}");
    }

    /// #769: a diff whose hunk bodies disagree with their headers cannot
    /// place a comment, so nothing is sent: no listing, no review, no
    /// dismissal.
    #[tokio::test]
    async fn a_malformed_diff_fails_before_any_request() {
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        let mut req = review_req(&server.uri(), vec![]);
        req.diff_text = "--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@\n-x\n--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-y\n+z\n".to_string();
        let Err(err) = post_review(&reqwest::Client::new(), &req).await else {
            panic!("a malformed diff must be an error");
        };
        assert!(
            matches!(&err, GitHubReportError::MalformedDiff(e) if e.line == 5 && e.file == "a.rs"),
            "{err}"
        );
        let sent = server.received_requests().await.unwrap_or_default();
        assert!(sent.is_empty(), "requests sent: {}", sent.len());
    }

    /// #572: a comment whose start is not strictly above its end is invalid to
    /// GitHub, and it travels inside the create-review POST -- so one such
    /// finding failed the whole review.
    ///
    /// The first version of this test asserted on the `Finding` (`anchor_line()
    /// == 7`, `!(line_start < anchor_line())`) and never touched the code that
    /// decides `start_line`. It stayed green when that decision was reverted to
    /// the buggy `line_start != line_end`, which is the vacuous-assertion class
    /// the quality gates exist for -- caught by mutating it, not by reading it.
    /// It now inspects the JSON that actually goes to GitHub.
    #[tokio::test]
    async fn a_degenerate_range_is_posted_without_start_line() {
        let mut f = FindingBuilder::new()
            .title("no cited lines")
            .severity(Severity::Medium)
            .evidence("let x = compute();")
            .lines(7, 9)
            .build();
        f.in_diff = Some(true);
        // line_start=7, line_end=9, anchor_line()=7 with no cited lines: the
        // shape that used to emit start_line == line.
        assert_eq!(f.anchor_line(), 7);

        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = "--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1,12 @@\n".to_string()
            + &(1..=12).map(|_| "+x\n").collect::<String>();

        post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");

        let posted = server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.method == wiremock::http::Method::POST)
            .expect("a create-review POST was sent");
        let body: serde_json::Value = serde_json::from_slice(&posted.body).unwrap();
        let comment = &body["comments"][0];
        assert_eq!(comment["line"], 7, "unexpected anchor: {comment}");
        assert!(
            comment.get("start_line").is_none(),
            "start_line must be omitted when it would not be below `line`; \
             GitHub rejects such a range and it fails the whole review: {comment}"
        );
    }

    /// #572: the severity breakdown counted only body findings, so any finding
    /// posted inline vanished from it -- two inline criticals and one body
    /// info rendered as "3 findings (1 info)".
    #[test]
    fn severity_summary_counts_inline_findings_too() {
        let crit = |t: &str| {
            FindingBuilder::new()
                .title(t)
                .severity(Severity::Critical)
                .build()
        };
        let info = FindingBuilder::new()
            .title("note")
            .severity(Severity::Info)
            .build();
        let summary = format_summary_counts(
            &[crit("a"), crit("b")],
            &[ReviewFinding {
                file_path: "a.rs".into(),
                finding: info,
            }],
            &[],
        );
        assert!(summary.contains("3 finding"), "total is wrong: {summary}");
        assert!(
            summary.contains("2 critical"),
            "inline criticals are missing from the breakdown: {summary}"
        );
        assert!(summary.contains("1 info"), "{summary}");
    }

    /// #572: a token carrying a byte `HeaderValue` rejects panicked the
    /// process. A malformed env var or flag is an error, not a crash.
    #[test]
    fn invalid_token_bytes_are_an_error_not_a_panic() {
        let err = github_client_headers("ghp_valid\nInjected-Header: yes")
            .expect_err("a newline in a token must not build a header");
        assert!(
            matches!(err, GitHubReportError::InvalidToken),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn a_well_formed_token_still_builds_headers() {
        let h = github_client_headers("ghp_aaaaaaaaaaaaaaaaaaaa").expect("valid token");
        assert!(h.contains_key(reqwest::header::AUTHORIZATION));
    }

    /// #496: GitHub answers 403 "Request forbidden by administrative rules" to
    /// any request without a User-Agent. Every request this module made was
    /// missing one, which no mock server could reveal -- only posting to the
    /// real API did.
    #[test]
    fn every_request_carries_a_user_agent() {
        let h = github_client_headers("ghp_aaaaaaaaaaaaaaaaaaaa").expect("valid token");
        let ua = h
            .get(reqwest::header::USER_AGENT)
            .expect("GitHub rejects requests with no User-Agent")
            .to_str()
            .unwrap();
        assert!(ua.starts_with("quorum/"), "unexpected User-Agent: {ua}");
    }

    /// #572: dismissal selected reviews by substring, so any contributor could
    /// paste the public marker into a review body and have the bot's
    /// privileged token dismiss it -- suppressing someone else's change
    /// request. The marker must be structurally exact.
    #[test]
    fn prose_mentioning_the_marker_is_not_a_quorum_review() {
        for body in [
            "I think quorum-review-marker:v1 is a neat idea",
            "see the docs for quorum-review-marker:v1",
            "<!-- quorum-review-marker:v2 run_id=x sha=y version=z -->",
            "quorum-review-marker:v1",
        ] {
            assert!(
                !body_contains_quorum_marker(body),
                "{body:?} must not be treated as a quorum review"
            );
        }
    }

    #[test]
    fn a_real_marker_is_recognised() {
        let marker = build_review_marker("01ABC", "deadbeef", "0.31.0");
        assert!(body_contains_quorum_marker(&marker));
        assert!(body_contains_quorum_marker(&format!(
            "{marker}\n\n## Quorum Review\n"
        )));
    }

    // ── #572: the whole post, against a mock GitHub ───────────────────────
    //
    // This path had never run in CI (#496), which is how five correctness
    // gaps accumulated in it. These exercise create + dismiss together,
    // because the bugs were in the ORDER and the SELECTION, not in either
    // request on its own.

    /// Pair a finding with the file it was found in. #592: the path is no
    /// longer smuggled through `evidence[0]`, so tests state it explicitly --
    /// which is also what makes the inline path testable at all.
    fn at(path: &str, finding: Finding) -> ReviewFinding {
        ReviewFinding {
            file_path: path.to_string(),
            finding,
        }
    }

    fn review_req(base: &str, findings: Vec<ReviewFinding>) -> PostReviewRequest {
        PostReviewRequest {
            owner: "acme".into(),
            repo: "widget".into(),
            pr_number: 7,
            token: "ghp_testtoken".into(),
            findings,
            diff_text: String::new(),
            version: "0.31.0".into(),
            incomplete: None,
            run_id: "01RUN".into(),
            commit_sha: "deadbeef".into(),
            api_base_url: Some(base.to_string()),
            bot_login: None,
            max_inline: DEFAULT_MAX_INLINE,
        }
    }

    fn marked_body() -> String {
        format!(
            "{}\n\n## Quorum Review\n",
            build_review_marker("01OLD", "cafe", "0.30.0")
        )
    }

    async fn mock_github(
        post_status: u16,
        me: &str,
        reviews: serde_json::Value,
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "login": me
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reviews))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(
                ResponseTemplate::new(post_status).set_body_json(serde_json::json!({"id": 999})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(r".*/dismissals$"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    /// GitHub's review list AFTER a create includes the review just created.
    /// The first version of these mocks returned a static list that omitted
    /// it, which hid a self-dismissal bug introduced by moving dismissal after
    /// creation (#572). A fixture that cannot contain the bug is a fixture
    /// that cannot find it.
    async fn mock_github_listing_new_review(
        me: &str,
        existing: serde_json::Value,
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        let mut after = existing.as_array().cloned().unwrap_or_default();
        after.push(serde_json::json!({
            "id": 999,
            "body": format!("{}\n\n## Quorum Review\n",
                build_review_marker("01RUN", "deadbeef", "0.31.0")),
            "user": {"login": me},
        }));
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": me})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Array(after)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 999})))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(r".*/dismissals$"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    /// #572: moving dismissal after creation put the new review into the list
    /// being dismissed -- it is ours and it carries our marker, so it matched
    /// every criterion. Quorum's review of this branch caught it; my own
    /// end-to-end test could not, because its mock listed only the old review.
    #[tokio::test]
    async fn the_review_we_just_created_is_not_dismissed() {
        let server = mock_github_listing_new_review(
            "quorum-bot",
            serde_json::json!([{ "id": 11, "body": marked_body(), "user": {"login": "quorum-bot"} }]),
        )
        .await;

        let result = post_review(&reqwest::Client::new(), &review_req(&server.uri(), vec![]))
            .await
            .expect("create succeeds");
        assert_eq!(result.review_id, 999);

        let dismissed = dismissals(&server).await;
        assert!(
            !dismissed.iter().any(|p| p.contains("/reviews/999/")),
            "dismissed the review it had just created: {dismissed:?}"
        );
        assert_eq!(
            dismissed.len(),
            1,
            "only the previous review should go: {dismissed:?}"
        );
    }

    async fn dismissals(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.url.path().to_string())
            .collect()
    }

    /// #572 acceptance: a failed review POST leaves the previous review in
    /// place. Dismissal used to run first, so any later failure left the PR
    /// with no active quorum review at all.
    #[tokio::test]
    async fn a_failed_post_does_not_dismiss_the_previous_review() {
        let server = mock_github(
            500,
            "quorum-bot",
            serde_json::json!([{ "id": 11, "body": marked_body(), "user": {"login": "quorum-bot"} }]),
        )
        .await;
        let client = reqwest::Client::new();

        let result = post_review(&client, &review_req(&server.uri(), vec![])).await;

        assert!(
            result.is_err(),
            "a 500 from GitHub must surface as an error"
        );
        assert!(
            dismissals(&server).await.is_empty(),
            "the previous review was dismissed even though its replacement never got created"
        );
    }

    /// #572 acceptance: only reviews carrying the exact marker AND authored by
    /// us are dismissed. The marker is public, so a contributor pasting it
    /// into their own review could otherwise get the bot's privileged token to
    /// suppress their change request.
    #[tokio::test]
    async fn only_our_own_marked_review_is_dismissed() {
        // Realistic mock: the list GitHub returns after the create includes
        // the new review, so this also holds the self-dismissal line.
        let server = mock_github_listing_new_review(
            "quorum-bot",
            serde_json::json!([
                { "id": 11, "body": marked_body(), "user": {"login": "quorum-bot"} },
                // Same marker, different author: a forgery.
                { "id": 22, "body": marked_body(), "user": {"login": "mallory"} },
                // Ours, but no marker.
                { "id": 33, "body": "LGTM", "user": {"login": "quorum-bot"} },
            ]),
        )
        .await;
        let client = reqwest::Client::new();

        post_review(&client, &review_req(&server.uri(), vec![]))
            .await
            .expect("create succeeds");

        let dismissed = dismissals(&server).await;
        assert_eq!(
            dismissed.len(),
            1,
            "expected exactly one dismissal: {dismissed:?}"
        );
        assert!(
            dismissed[0].ends_with("/reviews/11/dismissals"),
            "dismissed the wrong review: {dismissed:?}"
        );
    }

    /// #572: when the authenticated identity cannot be established, dismiss
    /// nothing. A stale review is untidy; dismissing a review we did not write
    /// is not, so this fails closed.
    #[tokio::test]
    async fn unknown_identity_dismisses_nothing() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 11, "body": marked_body(), "user": {"login": "quorum-bot"} }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 999})))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(r".*/dismissals$"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        post_review(&client, &review_req(&server.uri(), vec![]))
            .await
            .expect("create still succeeds");

        assert!(
            dismissals(&server).await.is_empty(),
            "dismissed a review without knowing who we are"
        );
    }

    // -- #640: unchanged findings are carried, not re-posted --

    /// Mount a review-comment listing on `server`: one live comment per
    /// `(author, path, line, body)`.
    async fn mount_comments(
        server: &wiremock::MockServer,
        comments: &[(&str, &str, Option<u64>, String)],
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let list: Vec<serde_json::Value> = comments
            .iter()
            .enumerate()
            .map(|(i, (who, p, line, body))| {
                serde_json::json!({
                    "id": 500 + i,
                    "path": p,
                    "line": line,
                    "side": "RIGHT",
                    "body": body,
                    "user": {"login": who},
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(list))
            .mount(server)
            .await;
    }

    async fn posted_review(server: &wiremock::MockServer) -> serde_json::Value {
        let posted = server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.method == wiremock::http::Method::POST)
            .expect("a create-review POST was sent");
        serde_json::from_slice(&posted.body).unwrap()
    }

    /// The seven-copies case from #615: the same rule finding at the same
    /// line, already sitting on the PR from the previous push.
    #[tokio::test]
    async fn a_finding_already_posted_inline_at_that_line_is_carried_not_reposted() {
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        mount_comments(&server, &[("quorum-bot", "a.rs", Some(7), previous)]).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");

        assert_eq!(
            (result.inline_count, result.body_count, result.carried_count),
            (0, 0, 1),
            "an unchanged finding was posted again"
        );
        let body = posted_review(&server).await;
        assert_eq!(body["comments"].as_array().map(Vec::len), Some(0));
        assert!(
            body["body"]
                .as_str()
                .unwrap()
                .contains("1 finding already posted inline on an earlier push"),
            "body does not account for the carried finding:\n{}",
            body["body"]
        );
    }

    /// GitHub nulls `line` once the code under a comment changes. #640
    /// re-posted on that signal; on #764 it was the fix itself that outdated
    /// each comment, and the re-raised finding came back on every push
    /// (#775). An outdated, unanswered comment still carries the finding:
    /// its thread is on the PR.
    #[tokio::test]
    async fn an_outdated_comment_still_carries_the_finding() {
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        mount_comments(&server, &[("quorum-bot", "a.rs", None, previous)]).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!(
            (result.inline_count, result.carried_count),
            (0, 1),
            "a finding whose comment went outdated was posted again"
        );
    }

    /// Same reasoning as #572's dismissal rule: the fingerprint is public, so
    /// a comment somebody else wrote in our shape must not hide our finding.
    #[tokio::test]
    async fn only_our_own_comments_carry_findings() {
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        mount_comments(&server, &[("someone-else", "a.rs", Some(7), previous)]).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!(
            (result.inline_count, result.carried_count),
            (1, 0),
            "a stranger's comment suppressed our finding"
        );
    }

    /// No comment listing mounted: the mock answers 404. Anything that goes
    /// wrong on the way to "what is already there" means post everything, as
    /// before #640; silence is the failure mode to avoid.
    #[tokio::test]
    async fn a_failed_comment_listing_posts_everything() {
        let f = finding_spanning(7, 7);
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!((result.inline_count, result.carried_count), (1, 0));
    }
    /// The bot's own token: `GET /user` answers 403 in GitHub Actions
    /// (observed on every report-workflow run). Without the fallback the
    /// carry never fires where it is needed and the fix is inert; #572's
    /// dismissal has been inert for the same reason.
    #[tokio::test]
    async fn in_actions_the_token_is_github_actions_bot_even_when_user_is_forbidden() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/widget/pulls/7/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 999})))
            .mount(&server)
            .await;
        mount_comments(
            &server,
            &[("github-actions[bot]", "a.rs", Some(7), previous)],
        )
        .await;

        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();
        req.bot_login = actions_bot_login(Some("true")).map(str::to_string);

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!(
            (result.inline_count, result.carried_count),
            (0, 1),
            "the Actions token did not recognise its own comment"
        );
    }

    /// CodeRabbit on #642: a `--github-token` PAT inside Actions must not
    /// inherit the bot identity when its `/user` fails.
    #[test]
    fn an_explicit_token_flag_gets_no_actions_fallback_identity() {
        let (token, login) = select_token(Some("ghp_pat"), Some("ghs_runner".into()), Some("true"))
            .expect("flag wins");
        assert_eq!((token.as_str(), login), ("ghp_pat", None));
        let (token, login) =
            select_token(None, Some("ghs_runner".into()), Some("true")).expect("env token");
        assert_eq!(
            (token.as_str(), login.as_deref()),
            ("ghs_runner", Some("github-actions[bot]"))
        );
        assert!(select_token(None, None, Some("true")).is_err());
        assert!(select_token(Some(""), None, None).is_err());
    }

    #[test]
    fn actions_bot_login_only_claims_identity_when_the_runner_says_so() {
        assert_eq!(actions_bot_login(Some("true")), Some("github-actions[bot]"));
        assert_eq!(actions_bot_login(Some("false")), None);
        assert_eq!(actions_bot_login(None), None);
    }

    /// A comment on a deleted line (`side: LEFT`) has a valid `line` too.
    /// Only head-side comments can stand in for a head-side finding.
    #[tokio::test]
    async fn a_left_side_comment_does_not_carry_a_right_side_finding() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/comments"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": 1, "path": "a.rs", "line": 7, "side": "LEFT",
                    "body": previous, "user": {"login": "quorum-bot"},
                }])),
            )
            .mount(&server)
            .await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!((result.inline_count, result.carried_count), (1, 0));
    }

    /// Page 1 is full and carries a match; page 2 fails. A partial listing
    /// would carry the finding on page 1 and re-post whatever was on the
    /// unread pages -- or worse, the reverse. Any failure means the whole
    /// listing is discarded and everything is posted.
    #[tokio::test]
    async fn a_failure_on_a_later_page_discards_the_whole_listing() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        let mut page1: Vec<serde_json::Value> = (0..99)
            .map(|i| {
                serde_json::json!({"id": i, "path": "z.rs", "line": 1, "side": "RIGHT",
                "body": "unrelated", "user": {"login": "someone"}})
            })
            .collect();
        page1.push(
            serde_json::json!({"id": 99, "path": "a.rs", "line": 7, "side": "RIGHT",
            "body": previous, "user": {"login": "quorum-bot"}}),
        );
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/comments"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page1))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/pulls/7/comments"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!(
            (result.inline_count, result.carried_count),
            (1, 0),
            "a partial listing was trusted"
        );
    }

    /// Two findings with the same title on the same line are two findings.
    /// One live comment covers one of them; the other posts.
    #[tokio::test]
    async fn one_live_comment_carries_one_of_two_identical_findings() {
        let f = finding_spanning(7, 7);
        let previous = render_inline_comment(&f, "0.30.0");
        let server = mock_github(200, "quorum-bot", serde_json::json!([])).await;
        mount_comments(&server, &[("quorum-bot", "a.rs", Some(7), previous)]).await;
        let mut req = review_req(&server.uri(), vec![at("a.rs", f.clone()), at("a.rs", f)]);
        req.diff_text = diff_touching_a_rs();

        let result = post_review(&reqwest::Client::new(), &req)
            .await
            .expect("create succeeds");
        assert_eq!((result.inline_count, result.carried_count), (1, 1));
    }

    #[test]
    fn inline_fingerprint_round_trips_through_the_rendered_comment() {
        let f = finding_spanning(7, 7);
        let rendered = render_inline_comment(&f, "0.31.0");
        assert_eq!(
            parse_inline_fingerprint(&rendered),
            Some(inline_fingerprint(&f).as_str())
        );
        assert!(
            rendered.starts_with("<!-- quorum-inline:v1 fp="),
            "{rendered}"
        );
    }

    /// #882: an "Unconfirmed: " label is part of a title, so an inline
    /// comment shows it and `feedback --pull` reads the same title (label
    /// included) back, which the review log then matches. Since #896 a
    /// finding carrying the unconfirmed verdict gets no inline comment; this
    /// holds for comments already on a PR and for JSON without the field.
    #[test]
    fn an_unconfirmed_title_round_trips_through_the_inline_comment() {
        let mut f = finding_spanning(7, 7);
        f.title = "Unconfirmed: unwrap() on a fallible parse can panic".into();
        let rendered = render_inline_comment(&f, "0.38.0");
        assert!(
            rendered.contains("Unconfirmed: unwrap() on a fallible parse can panic"),
            "{rendered}"
        );
        let parsed = crate::feedback_pull::parse_inline(&rendered).expect("ours");
        assert_eq!(
            parsed.title,
            "Unconfirmed: unwrap() on a fallible parse can panic"
        );
    }

    #[test]
    fn parse_inline_fingerprint_rejects_malformed_markers() {
        assert_eq!(
            parse_inline_fingerprint("<!-- quorum-inline:v1 fp=deadbeef -->"),
            None
        );
        assert_eq!(
            parse_inline_fingerprint("<!-- quorum-inline:v1 fp=zzzzzzzzzzzzzzzz -->"),
            None
        );
        assert_eq!(
            parse_inline_fingerprint("<!-- quorum-review-marker:v1 run_id=X sha=Y version=Z -->"),
            None
        );
        assert_eq!(
            parse_inline_fingerprint("prose\n<!-- quorum-inline:v1 fp=0123456789abcdef -->\nmore"),
            Some("0123456789abcdef")
        );
    }

    // -- #775: the identity, not the head or the anchor, decides a repost --

    fn titled(title: &str, model: &str, line: u32) -> Finding {
        let mut f = FindingBuilder::new()
            .title(title)
            .category(Category::Correctness)
            .source(Source::Llm(model.into()))
            .lines(line, line)
            .build();
        f.in_diff = Some(true);
        f
    }

    fn prior(path: &str, f: &Finding, line: Option<u64>) -> PriorComment {
        PriorComment {
            path: path.into(),
            body: render_inline_comment(f, "0.30.0"),
            line,
        }
    }

    /// `(path, title, anchor line)`.
    type Shown = Vec<(String, String, u32)>;

    /// `(to_post, carried)`, each as `Shown`.
    fn split(candidates: &[(&str, &Finding)], priors: &[PriorComment]) -> (Shown, Shown) {
        let show = |v: Vec<(&str, &Finding)>| {
            v.into_iter()
                .map(|(p, f)| (p.to_string(), f.title.clone(), f.anchor_line()))
                .collect::<Vec<_>>()
        };
        let (post, carry) = partition_carried(candidates.to_vec(), priors);
        (show(post), show(carry))
    }

    fn titles(v: &[(String, String, u32)]) -> Vec<&str> {
        v.iter().map(|(_, t, _)| t.as_str()).collect()
    }

    /// The #764 shape: the same findings come back on every push, re-anchored
    /// to the new head, after the fix outdated their comments. Prior comments
    /// plus a new review in, (to post, carried) out.
    #[test]
    fn dedupe_never_reposts_an_identity_already_posted_on_the_pr() {
        let moved = titled("Chained env::var lookups", "gpt-6.1-terra", 7);
        let fixed = titled("Compares != NotFound", "gpt-6.1-terra", 11);
        let new = titled("Unchecked index into argv", "gpt-6.1-terra", 12);
        let priors = vec![
            // Live at line 4; the model now anchors the same finding at 7.
            prior("a.rs", &moved, Some(4)),
            // Outdated (the code under it changed) and nobody answered it.
            // The earlier thread is still there to discuss it.
            prior("a.rs", &fixed, None),
            // Same finding on another file stands for nothing here.
            prior("b.rs", &new, Some(12)),
        ];
        // Re-worded only in case and spacing.
        let reworded = titled("chained  ENV::VAR lookups", "gpt-6.1-terra", 7);
        let candidates = [("a.rs", &reworded), ("a.rs", &fixed), ("a.rs", &new)];

        let (post, carried) = split(&candidates, &priors);
        assert_eq!(titles(&post), vec!["Unchecked index into argv"]);
        assert_eq!(
            titles(&carried),
            vec!["chained  ENV::VAR lookups", "Compares != NotFound"]
        );
    }

    /// Category and model are part of the identity: a different reviewer or
    /// a different kind of finding with the same title is a different finding.
    #[test]
    fn dedupe_identity_keeps_category_and_model() {
        let posted = titled("Unchecked index", "gpt-6.1-terra", 7);
        let priors = vec![prior("a.rs", &posted, Some(7))];
        let other_model = titled("Unchecked index", "claude-opus-5", 7);
        let mut other_category = titled("Unchecked index", "gpt-6.1-terra", 7);
        other_category.category = Category::Security;

        let (post, carried) = split(
            &[
                ("a.rs", &other_model),
                ("a.rs", &other_category),
                ("a.rs", &posted),
            ],
            &priors,
        );
        assert_eq!(post.len(), 2, "{post:?}");
        assert_eq!(carried.len(), 1, "{carried:?}");
    }

    /// Only case and whitespace are noise. An operator is the finding:
    /// `!=` against `==`, `<` against `<=`.
    #[test]
    fn dedupe_identity_keeps_operators_and_symbols() {
        let ne = titled("Compares != NotFound", "gpt-6.1-terra", 7);
        let lt = titled("Bound check uses < len", "gpt-6.1-terra", 9);
        let priors = vec![prior("a.rs", &ne, Some(7)), prior("a.rs", &lt, Some(9))];
        let eq = titled("Compares == NotFound", "gpt-6.1-terra", 7);
        let le = titled("Bound check uses <= len", "gpt-6.1-terra", 9);

        let (post, carried) = split(&[("a.rs", &eq), ("a.rs", &le)], &priors);
        assert_eq!(
            titles(&post),
            vec!["Compares == NotFound", "Bound check uses <= len"]
        );
        assert!(carried.is_empty(), "{carried:?}");
    }

    /// Two findings share an identity in one file (rule findings do this).
    /// The earlier comment goes to the one at its own line, so the one that
    /// posts is the new one, whatever order the review lists them in.
    #[test]
    fn dedupe_matches_the_nearest_line_first() {
        let old = titled("unwrap on a fallible call", "gpt-6.1-terra", 30);
        let fresh = titled("unwrap on a fallible call", "gpt-6.1-terra", 3);
        let priors = vec![prior("a.rs", &old, Some(30))];

        let (post, carried) = split(&[("a.rs", &fresh), ("a.rs", &old)], &priors);
        assert_eq!(post[0].2, 3, "{post:?}");
        assert_eq!(carried[0].2, 30, "{carried:?}");
    }

    #[test]
    fn carried_findings_are_reported_after_the_counts_and_when_nothing_is_new() {
        let marker = "<!-- quorum-review-marker:v1 -->";
        let none_new = render_review_body(marker, &[], &[], "0.31.0", None, 2, &[], None);
        assert!(none_new.contains("No new findings."), "{none_new}");
        assert!(!none_new.contains("No findings."), "{none_new}");
        assert!(
            none_new.contains(
                "2 findings already posted inline on an earlier push; not repeated here."
            ),
            "{none_new}"
        );
        // #911: whether those threads are still open is not known.
        assert!(!none_new.contains("still open"), "{none_new}");

        let f = finding_spanning(7, 7);
        let some_new = render_review_body(
            marker,
            std::slice::from_ref(&f),
            &[],
            "0.31.0",
            None,
            1,
            &[],
            None,
        );
        let counts = some_new
            .find("1 findings (")
            .expect("summary counts present");
        let carried = some_new
            .find("1 finding already posted")
            .expect("carried line present");
        assert!(
            counts < carried,
            "carried line precedes the counts:\n{some_new}"
        );
    }

    // --- #916 ---

    fn headers(pairs: &[(&'static str, &'static str)]) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, reqwest::header::HeaderValue::from_static(v));
        }
        h
    }

    /// `Retry-After` is honoured up to a minute; without it the wait is the
    /// minute GitHub asks for on a secondary limit.
    #[test]
    fn the_rate_limit_wait_is_retry_after_capped_at_a_minute_and_a_minute_without_it() {
        let secs = |status, h: &[(&'static str, &'static str)], body| {
            rate_limit_wait(status, &headers(h), body).map(|d| d.as_secs())
        };
        assert_eq!(secs(403, &[("retry-after", "7")], ""), Some(7));
        assert_eq!(secs(429, &[("retry-after", "0")], ""), Some(0));
        assert_eq!(secs(403, &[("retry-after", "3600")], ""), Some(60));
        assert_eq!(secs(429, &[], ""), Some(60));
        assert_eq!(
            secs(
                403,
                &[],
                r#"{"message":"You have exceeded a secondary rate limit"}"#
            ),
            Some(60)
        );
        assert_eq!(secs(403, &[("x-ratelimit-remaining", "0")], ""), Some(60));
        // An HTTP-date is not a number of seconds: the default, not zero.
        assert_eq!(
            secs(429, &[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")], ""),
            Some(60)
        );
    }

    /// Not a rate limit, so not retried: a 403 for permissions, and any
    /// other status whatever its body says.
    #[test]
    fn a_refusal_that_is_not_a_rate_limit_has_no_wait() {
        let none = reqwest::header::HeaderMap::new();
        assert_eq!(
            rate_limit_wait(
                403,
                &none,
                r#"{"message":"Resource not accessible by integration"}"#
            ),
            None
        );
        assert_eq!(
            rate_limit_wait(403, &headers(&[("x-ratelimit-remaining", "41")]), ""),
            None
        );
        assert_eq!(rate_limit_wait(422, &none, "rate limit"), None);
        assert_eq!(
            rate_limit_wait(500, &headers(&[("retry-after", "1")]), ""),
            None
        );
    }

    /// The held-back list is under the same size limit as the rest of the
    /// body: what does not fit is counted, the block is closed, and the
    /// sections after it are still written.
    #[test]
    fn the_held_back_list_stops_at_the_body_limit_and_says_how_many_it_left_out() {
        let big = |title: &str, in_diff: bool| {
            let mut f = FindingBuilder::new()
                .title(title)
                .description(&"x".repeat(4000))
                .category(crate::category::Category::Correctness)
                .severity(Severity::Medium)
                .lines(3, 3)
                .build();
            f.in_diff = Some(in_diff);
            ReviewFinding {
                file_path: "src/lib.rs".into(),
                finding: f,
            }
        };
        let held: Vec<_> = (0..40).map(|i| big(&format!("Held {i}"), true)).collect();
        let outside = vec![big("Outside", false)];
        let not_inline = NotInline {
            findings: held,
            reason: NotInlineReason::OverCap(5),
        };
        let body = render_review_body(
            "<!-- m -->",
            &[],
            &outside,
            "1.0",
            None,
            0,
            &[],
            Some(&not_inline),
        );
        assert!(body.len() <= REVIEW_BODY_LIMIT, "{}", body.len());
        assert!(body.contains("Held 0 "), "the first entries are listed");
        let listed = body.matches("**~** Held ").count();
        assert!((1..40).contains(&listed), "{listed}");
        assert!(
            body.contains(&format!(
                "... {} additional findings omitted from review body.",
                40 - listed
            )),
            "{}",
            &body[body.len() - 600..]
        );
        let close = body.find("</details>").expect("the block is closed");
        let outside_at = body
            .find("### Findings outside changed lines")
            .expect("the next section is still written");
        assert!(close < outside_at);
    }
}
