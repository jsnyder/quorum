use serde::Serialize;
/// Tool registry for deep review agent.
/// Provides read_file, grep, list_files — all confined to a repo root for safety.
use std::path::{Path, PathBuf};

const MAX_OUTPUT_CHARS: usize = 8000;
const MAX_GREP_RESULTS: usize = 20;
/// An upper bound on the length of a `read_file` notice (the longest is about
/// 125 bytes with 20-digit line numbers). Continuation advice is given only
/// when a follow-up read would have this much room plus a line of content.
const READ_NOTICE_RESERVE: usize = 160;
/// Most bytes one `read_file` call scans, skipped lines included. Without it a
/// late `start_line` in a huge file read the whole file first.
const READ_SCAN_LIMIT: u64 = 64 * 1024 * 1024;

struct AccumulatorState<'a> {
    results: &'a mut Vec<String>,
    max_results: usize,
    total_bytes: &'a mut usize,
    byte_budget: usize,
    /// Files this call left out because the repository keeps them from the
    /// model (#891). Only `grep` counts any.
    kept_from_model: usize,
    /// `grep` found a match after `max_results` was reached (#903), so the
    /// result is not every match.
    more_matches: bool,
    /// Files `grep`'s `path_glob` let through, kept from the model or not.
    files_in_glob: usize,
}

/// The files a repository keeps from the model (#891), as the deep tools see
/// them: `read_file` refuses one and `grep` does not search it, so its
/// content cannot reach the provider through a tool call made while another
/// file is reviewed. `list_files` still names it.
///
/// The decision itself is the caller's (`RepoScopes` in `main.rs`); this
/// holds it as a predicate, with what it withheld, so one value shared by
/// every registry of a run gives the run's totals.
pub struct ModelExclusions {
    excluded: Box<dyn Fn(&Path) -> bool + Send + Sync>,
    refused_reads: std::sync::atomic::AtomicUsize,
    grep_skipped: std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
    definition_skipped: std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
    /// Files cross-file context (#927) did not search.
    context_skipped: std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
}

impl ModelExclusions {
    /// `excluded` is asked about canonical paths: the file a tool path
    /// resolves to, so an alias (`..`, a symlink) is the file it names.
    pub fn new(excluded: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
        Self {
            excluded: Box::new(excluded),
            refused_reads: Default::default(),
            grep_skipped: Default::default(),
            definition_skipped: Default::default(),
            context_skipped: Default::default(),
        }
    }

    /// `read_file` calls refused so far.
    pub fn refused_reads(&self) -> usize {
        self.refused_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn refuse_read(&self) {
        self.refused_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn skip_in_grep(&self, canonical: PathBuf) {
        self.grep_skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(canonical);
    }

    /// Whether a symbol-index search leaves `abs` unread, recording it in
    /// `into` when it does. Asked about the canonical path, as `read_file`
    /// asks; one that does not resolve is not searched either. Shared by
    /// `find_definition` and cross-file context (#927), so both keep the
    /// same files out.
    fn withholds_from_index(
        &self,
        abs: &Path,
        into: &std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
    ) -> bool {
        let (canonical, withheld) = match abs.canonicalize() {
            Ok(canonical) => {
                let kept = (self.excluded)(&canonical);
                (canonical, kept)
            }
            Err(_) => (abs.to_path_buf(), true),
        };
        if withheld {
            into.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(canonical);
        }
        withheld
    }

    /// Whether cross-file context (#927) must leave `abs` unread: a file
    /// the repository keeps from the model is not pulled in as context for
    /// another file.
    pub fn keeps_from_context(&self, abs: &Path) -> bool {
        self.withholds_from_index(abs, &self.context_skipped)
    }

    /// Distinct files cross-file context has left unsearched so far.
    pub fn context_skipped(&self) -> usize {
        self.context_skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Distinct files `find_definition` has left unsearched so far.
    pub fn definition_skipped(&self) -> usize {
        self.definition_skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Distinct files `grep` has left unsearched so far.
    pub fn grep_skipped(&self) -> usize {
        self.grep_skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

/// `grep` found no line.
const NO_MATCHES: &str = "No matches found.";
/// `grep`'s `path_glob` selected no file.
const NO_FILES_IN_GLOB: &str = "No files match path_glob";
/// How that notice ends.
const IN_GLOB_HELP: &str = "('src/**' is everything under src).";
/// How `find_definition` ends the notice before its literal fallback.
const NOT_DEFINITIONS: &str = "not definitions:";

/// Whether a tool's output says it ran and there was nothing to show: no
/// match (for `find_definition`, no literal match either), an empty file, a
/// range outside the file. Lines the scan limit kept it from reaching are not
/// nothing. `output` is `tool`'s, since a match starts with its file's path,
/// which can be any text; a line read starts with its number.
pub fn found_nothing(tool: &str, output: &str) -> bool {
    let first = output.lines().next().unwrap_or_default();
    match tool {
        "grep" => {
            first == NO_MATCHES
                || (first.starts_with(NO_FILES_IN_GLOB) && first.ends_with(IN_GLOB_HELP))
        }
        "read_file" => {
            first == "[file is empty]"
                || first.starts_with("[end_line ")
                || (first.starts_with("[start_line ") && first.contains(" is past end of file "))
        }
        "find_definition" => {
            first.starts_with("No definition of ")
                && output.contains(&format!("{NOT_DEFINITIONS}\n{NO_MATCHES}"))
        }
        _ => false,
    }
}

/// Whether the byte budget cut a tool's output short, so the same call with
/// more bytes would show more. File content cannot say it: its lines start
/// with a number or a path.
pub fn was_cut(output: &str) -> bool {
    output
        .lines()
        .any(|l| l.starts_with("[truncated") || l == CUT_MARKER.trim_start())
}

/// Ends an output [`truncate`] cut.
const CUT_MARKER: &str = "\n... (truncated)";

/// What the model is told when it asks for a file the repository keeps from
/// it. A tool error, not a failed review.
const KEPT_FROM_MODEL: &str = "kept from the model by the repository's review config";

impl AccumulatorState<'_> {
    fn is_full(&self) -> bool {
        self.at_match_cap() || self.out_of_bytes()
    }

    fn at_match_cap(&self) -> bool {
        self.results.len() >= self.max_results
    }

    fn out_of_bytes(&self) -> bool {
        *self.total_bytes >= self.byte_budget
    }

    /// Whether `grep` has nothing left to learn. At the match cap it reads
    /// on until one more match shows the result was cut (#903).
    fn grep_is_done(&self) -> bool {
        self.out_of_bytes() || self.more_matches
    }

    fn push(&mut self, entry: String) {
        *self.total_bytes += entry.len() + 1;
        self.results.push(entry);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

pub struct ToolRegistry {
    root: PathBuf,
    read_scan_limit: u64,
    exclusions: Option<std::sync::Arc<ModelExclusions>>,
    /// Offer `find_definition` (#917, `QUORUM_DEEP_FIND_DEFINITION=1`).
    find_definition: bool,
    /// The file under review: `find_definition` ranks by distance from it.
    reviewing: Option<PathBuf>,
}

/// `find_definition` shows this many definitions' bodies; the rest it lists.
const DEF_BODIES: usize = 2;
/// Lines of one body it shows; a longer one ends with where to read on.
const DEF_BODY_LINES: usize = 90;
/// Definitions it returns at most; past it the output says how many it cut.
const DEF_MAX_RESULTS: usize = 20;
/// Files larger than this are not parsed, and the output says how many.
const DEF_MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Files with no outline that contain the name, named at most.
const DEF_UNOUTLINED_SHOWN: usize = 5;

/// `grep`'s `path_glob` (#903). With no `/` it is matched against the file
/// name, in any directory, which is what `*.ts` always did. With one it is
/// matched against the path from the tool root, and from each name of the
/// root (#895: the prompt shows paths from the repository root).
struct PathGlob {
    pattern: glob::Pattern,
    on_file_name: bool,
    root_names: Vec<String>,
}

/// The options `.quorum/review.toml` globs use: `*` stays in one directory.
const PATH_GLOB_OPTIONS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

impl PathGlob {
    /// `relative` is the file's path from the tool root.
    fn matches(&self, relative: &Path) -> bool {
        if self.on_file_name {
            return relative.file_name().is_some_and(|name| {
                self.pattern
                    .matches_with(&name.to_string_lossy(), PATH_GLOB_OPTIONS)
            });
        }
        let relative = slashed(relative);
        self.pattern.matches_with(&relative, PATH_GLOB_OPTIONS)
            || self.root_names.iter().any(|root| {
                self.pattern
                    .matches_with(&format!("{root}/{relative}"), PATH_GLOB_OPTIONS)
            })
    }
}

/// `path` with `/` between its components, as globs are written.
fn slashed(path: &Path) -> String {
    let path = path.to_string_lossy();
    // Only where `\` is the separator: elsewhere it is part of a name.
    if std::path::MAIN_SEPARATOR == '\\' {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    }
}

/// See [`ToolRegistry::root_names`].
struct RootNames {
    all: Vec<PathBuf>,
    in_repository: Option<PathBuf>,
}

impl ToolRegistry {
    /// The project root relative tool paths resolve against.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            read_scan_limit: READ_SCAN_LIMIT,
            exclusions: None,
            find_definition: false,
            reviewing: None,
        }
    }

    /// Offer `find_definition` when `on` (#917). Off, the tools and every
    /// request are what they were without it.
    pub fn with_find_definition(mut self, on: bool) -> Self {
        self.find_definition = on;
        self
    }

    /// The file under review, which `find_definition` ranks from.
    pub fn with_reviewed_file(mut self, file: &Path) -> Self {
        self.reviewing = Some(file.to_path_buf());
        self
    }

    /// Keep the files `exclusions` names out of `read_file` and `grep`.
    pub fn with_exclusions(mut self, exclusions: std::sync::Arc<ModelExclusions>) -> Self {
        self.exclusions = Some(exclusions);
        self
    }

    /// The exclusions, when `canonical` is a file they keep from the model.
    fn keeping(&self, canonical: &Path) -> Option<&ModelExclusions> {
        self.exclusions
            .as_deref()
            .filter(|x| (x.excluded)(canonical))
    }

    #[cfg(test)]
    fn with_read_scan_limit(mut self, limit: u64) -> Self {
        self.read_scan_limit = limit;
        self
    }

    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        let mut defs = vec![
            ToolDefinition {
                name: "read_file".into(),
                description:
                    "Read file contents with line numbers. Use start_line/end_line to read a specific range; the byte budget is shared by every tool call in this review, so request only the ranges you need; output that exceeds it ends with a note saying where it stopped.".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Relative file path" },
                        "start_line": { "type": "integer", "description": "Start line (1-indexed, optional)" },
                        "end_line": { "type": "integer", "description": "End line (inclusive, optional)" }
                    },
                    "required": ["path"]
                }),
            },
            ToolDefinition {
                name: "grep".into(),
                description:
                    "Find the lines that contain a piece of literal text, across the files under the tool root. The text is matched exactly as written, case-sensitive and within one line; it is not a regular expression. Returns matching lines with file paths and line numbers. Skipped: any file or directory whose name starts with '.', symlinks, and the directories node_modules, target, __pycache__ and venv."
                        .into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Literal text to find (case-sensitive, within one line; not a regular expression). A single identifier works best." },
                        "path_glob": { "type": "string", "description": "Glob for the files to search (optional). With no '/' it is matched against the file name in any directory ('*.py'). With a '/' it is matched against the path from the tool root (the directory list_files lists when given no path): '*' stays in one directory, '**' spans directories ('src/**/*.ts', 'tests/*.rs')." },
                        "max_results": { "type": "integer", "description": "Max matches to return (default 20)" }
                    },
                    "required": ["pattern"]
                }),
            },
            ToolDefinition {
                name: "list_files".into(),
                description: "List files in the project directory.".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Subdirectory to list (optional, default root)" },
                        "pattern": { "type": "string", "description": "Glob pattern filter (e.g. '*.py', optional)" }
                    }
                }),
            },
        ];
        if self.find_definition {
            defs.push(ToolDefinition {
                name: "find_definition".into(),
                description: "Find where a function, method, type, field or constant is defined, by its name, and return its source with line numbers: the two definitions nearest the file under review in full (up to 90 lines each), any others by path and line. Useful when the code under review calls or uses something defined in another file. It reads Rust, TypeScript, TSX, JavaScript, Python and Go by syntax and matches the name only, without resolving imports, so a common name can have several definitions; imports and re-exports are not definitions. Where it finds none it returns the literal matches for the name instead, and says so.".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "The identifier, case-sensitive, e.g. 'parseRule'. A qualified name ('Store.total', 'Store::total') is read as its last part." },
                        "path": { "type": "string", "description": "A directory or file to search, relative to the tool root (optional; default: everywhere under the tool root)" }
                    },
                    "required": ["name"]
                }),
            });
        }
        defs
    }

    pub fn execute(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        max_output_bytes: usize,
    ) -> anyhow::Result<String> {
        if tool_name == "find_definition" && !self.find_definition {
            anyhow::bail!("Unknown tool: {tool_name}");
        }
        self.look_up(tool_name, args, max_output_bytes)
    }

    /// [`Self::execute`] for a caller that is not a model offered
    /// [`Self::tool_definitions`]: `find_definition` answers whether or not
    /// it is offered. The staged review (#936) runs its lookups here.
    pub fn look_up(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        max_output_bytes: usize,
    ) -> anyhow::Result<String> {
        let result = match tool_name {
            "read_file" => self.exec_read_file(args, max_output_bytes)?,
            "grep" => self.exec_grep(args, max_output_bytes)?,
            "list_files" => self.exec_list_files(args, max_output_bytes)?,
            "find_definition" => self.exec_find_definition(args, max_output_bytes)?,
            _ => anyhow::bail!("Unknown tool: {}", tool_name),
        };
        // Safety net: truncate in case a tool overshoots its internal budget.
        Ok(truncate(&result, max_output_bytes))
    }

    /// The file or directory a tool path names, always inside the root.
    ///
    /// A path is read against the tool root first. #895: when that fails
    /// and the path starts with a name of the root itself (see
    /// [`Self::root_names`]), the rest of it is read against the root
    /// instead. The prompt names the reviewed file as it was invoked, e.g.
    /// from the repository root, and the model builds its tool paths from
    /// that. Every spelling ends in [`Self::resolve_under_root`], so none
    /// reaches a file the plain root-relative path could not.
    fn resolve_path(&self, relative: &str) -> anyhow::Result<PathBuf> {
        let first = match self.resolve_under_root(Path::new(relative)) {
            Ok(path) => return Ok(path),
            Err(e) => e,
        };
        let names = self.root_names();
        for name in &names.all {
            if let Ok(rest) = Path::new(relative).strip_prefix(name)
                && let Ok(path) = self.resolve_under_root(rest)
            {
                return Ok(path);
            }
        }
        let root = match &names.in_repository {
            Some(p) => format!(" (`{}` in the repository)", p.display()),
            None => String::new(),
        };
        anyhow::bail!(
            "{first}. Paths are relative to the tool root{root}; list_files with no path lists it."
        )
    }

    /// `relative` joined to the root, canonicalised, and refused unless
    /// the result is inside the canonical root.
    fn resolve_under_root(&self, relative: &Path) -> anyhow::Result<PathBuf> {
        let shown = relative.display();
        if relative.has_root() || relative.to_string_lossy().starts_with('\\') {
            anyhow::bail!("Absolute paths not allowed: '{shown}'");
        }
        let resolved = self
            .root
            .join(relative)
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("Cannot resolve path '{shown}': {e}"))?;
        // Ensure resolved path is within root
        let canon_root = self
            .root
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("Cannot resolve root: {}", e))?;
        if !resolved.starts_with(&canon_root) {
            anyhow::bail!("Path traversal blocked: '{shown}' escapes project root");
        }
        Ok(resolved)
    }

    /// The paths that name the tool root itself: as given, canonical, and
    /// relative to the git repository it is in (the nearest ancestor with a
    /// `.git`), when it is in one and is not that repository's root.
    fn root_names(&self) -> RootNames {
        let mut all = vec![self.root.clone()];
        let mut in_repository = None;
        if let Ok(canonical) = self.root.canonicalize() {
            // The root's own `.git` counts: a repository root has no name
            // in an outer repository (a checkout under a dotfiles repo).
            in_repository = canonical
                .ancestors()
                .find(|dir| dir.join(".git").exists())
                .and_then(|repo| canonical.strip_prefix(repo).ok())
                .filter(|name| !name.as_os_str().is_empty())
                .map(Path::to_path_buf);
            all.push(canonical);
        }
        all.extend(in_repository.clone());
        all.retain(|name| !name.as_os_str().is_empty());
        RootNames { all, in_repository }
    }

    /// `None` for no filter: no `path_glob`, an empty one, or `*`.
    fn path_glob(&self, raw: Option<&str>) -> anyhow::Result<Option<PathGlob>> {
        let Some(raw) = raw.filter(|g| !g.is_empty() && *g != "*") else {
            return Ok(None);
        };
        let normalized = raw.replace('\\', "/");
        let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
        if normalized.is_empty() {
            // `./` is the root: every file.
            return Ok(None);
        }
        // A directory (`src/`) is everything under it.
        let normalized = match normalized.strip_suffix('/') {
            Some(dir) => format!("{dir}/**"),
            None => normalized.to_string(),
        };
        let normalized = normalized.as_str();
        let pattern = glob::Pattern::new(normalized).map_err(|e| {
            anyhow::anyhow!(
                "Invalid path_glob '{raw}': {e}. Use e.g. '*.ts' (any directory) or 'src/**/*.ts' (from the tool root)."
            )
        })?;
        let on_file_name = !normalized.contains('/');
        let root_names = if on_file_name {
            Vec::new()
        } else {
            self.root_names()
                .all
                .iter()
                .map(|name| slashed(name).trim_end_matches('/').to_string())
                .collect()
        };
        Ok(Some(PathGlob {
            pattern,
            on_file_name,
            root_names,
        }))
    }

    fn exec_read_file(
        &self,
        args: &serde_json::Value,
        max_output_bytes: usize,
    ) -> anyhow::Result<String> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("path required"))?;
        let resolved = self.resolve_path(path_str)?;
        if let Some(exclusions) = self.keeping(&resolved) {
            exclusions.refuse_read();
            anyhow::bail!(
                "'{path_str}' is {KEPT_FROM_MODEL} (.quorum/review.toml); its content is not available to this review"
            );
        }

        let to_usize = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        let start = args["start_line"].as_u64().map_or(1, to_usize).max(1);
        let end = args["end_line"].as_u64().map(to_usize);
        if let Some(end) = end
            && end < start
        {
            return Ok(format!(
                "[end_line {end} is before start_line {start}; nothing read]"
            ));
        }

        // Stream by lines: the budget applies to the selected output, not to a
        // prefix of the file, so a late range is as readable as an early one
        // (#871). Lines before `start` are skipped without being buffered, and
        // the whole call scans at most `read_scan_limit` bytes.
        let limit = self.read_scan_limit;
        let mut reader =
            std::io::BufReader::new(std::io::Read::take(std::fs::File::open(&resolved)?, limit));
        let mut line_no = 0usize; // lines consumed so far
        while line_no + 1 < start && skip_line(&mut reader)? {
            line_no += 1;
        }

        // Lines fill the whole budget. When the selection does not fit, shown
        // lines are rolled back until the notice fits too, so room is given
        // up for a notice only when a notice is needed.
        let mut out = String::new();
        let mut ends: Vec<usize> = Vec::new(); // out.len() after each shown line
        let mut buf = Vec::new();
        let mut stop: Option<(usize, bool)> = None; // (first line not shown, scan limit?)
        let mut overflow_entry = String::new();
        while line_no + 1 >= start && end.is_none_or(|e| line_no < e) {
            buf.clear();
            // Read at most one byte past the room left, so a huge line is
            // never allocated whole.
            let room = max_output_bytes.saturating_sub(out.len()) as u64;
            let n = std::io::BufRead::read_until(
                &mut std::io::Read::take(&mut reader, room.saturating_add(1)),
                b'\n',
                &mut buf,
            )?;
            if n == 0 {
                if scan_was_cut(&mut reader)? {
                    stop = Some((line_no + 1, true));
                }
                break;
            }
            if !buf.ends_with(b"\n") && scan_was_cut(&mut reader)? {
                // A line cut by the scan limit, not by its end: not shown.
                stop = Some((line_no + 1, true));
                break;
            }
            line_no += 1;
            if buf.ends_with(b"\n") {
                buf.pop();
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
            }
            let sep = if out.is_empty() { "" } else { "\n" };
            let entry = format!("{sep}{line_no:>4} | {}", String::from_utf8_lossy(&buf));
            if out.len() + entry.len() > max_output_bytes {
                stop = Some((line_no, false));
                overflow_entry = entry;
                break;
            }
            out.push_str(&entry);
            ends.push(out.len());
        }

        if line_no < start && stop.is_none_or(|(_, scan)| scan) {
            // Never return a silent empty: say why there is nothing.
            return Ok(if stop.is_some() || scan_was_cut(&mut reader)? {
                format!(
                    "[start_line {start} not reached: stopped after scanning the first {limit} bytes; the file is too large to read this far]"
                )
            } else if line_no == 0 {
                "[file is empty]".to_string()
            } else {
                format!("[start_line {start} is past end of file ({line_no} lines)]")
            });
        }
        let Some((first_stop, scan)) = stop else {
            return Ok(out);
        };

        // The notice after `shown` bytes of output when line `n` is the first
        // one not shown.
        let notice_for = |n: usize, shown: usize| -> String {
            if scan {
                return format!("[stopped at line {n}: file scan limit of {limit} bytes reached]");
            }
            // The budget is the agent's cumulative remainder. Advise a
            // continuation only when what this result leaves can still show a
            // line: room for a notice, the line-number prefix and one
            // character, which can be four bytes of UTF-8.
            let advice = format!(
                "[truncated at line {n}: it does not fit in this read; continue with start_line {n}, or start_line {} to skip it]",
                n + 1
            );
            let left = max_output_bytes.saturating_sub(shown + 1 + advice.len());
            // Budget the prefix of line n + 1, which the skip option names and
            // which can be one digit wider than line n's.
            let prefix = format!("{:>4} | ", n + 1).len();
            if left >= READ_NOTICE_RESERVE + prefix + 4 {
                advice
            } else {
                format!(
                    "[truncated at line {n}: read budget used up; lines from {n} on were not read]"
                )
            }
        };
        let mut n = first_stop;
        while !ends.is_empty() && out.len() + 1 + notice_for(n, out.len()).len() > max_output_bytes
        {
            ends.pop();
            out.truncate(ends.last().copied().unwrap_or(0));
            n -= 1;
        }
        if !out.is_empty() {
            let notice = notice_for(n, out.len());
            out.push('\n');
            out.push_str(&notice);
            return Ok(out);
        }
        if scan {
            return Ok(notice_for(n, 0));
        }
        // Nothing shown. When the start line itself is too long, show what
        // fits of it; otherwise the budget is simply spent.
        let long = format!("[truncated: line {n} is longer than the remaining output budget]");
        let room = max_output_bytes.saturating_sub(long.len() + 1);
        if first_stop == start && room >= format!("{n:>4} | ").len() + 4 {
            let mut partial =
                overflow_entry[..overflow_entry.floor_char_boundary(room)].to_string();
            partial.push('\n');
            partial.push_str(&long);
            return Ok(partial);
        }
        Ok(format!(
            "[truncated: output budget exhausted before line {n}]"
        ))
    }

    fn exec_grep(
        &self,
        args: &serde_json::Value,
        max_output_bytes: usize,
    ) -> anyhow::Result<String> {
        self.grep_noting_kept(args, max_output_bytes, true)
    }

    /// `grep`; `note_kept` false leaves out its kept-from-model note, for a
    /// caller that gives its own count (`find_definition`'s fallback).
    fn grep_noting_kept(
        &self,
        args: &serde_json::Value,
        max_output_bytes: usize,
        note_kept: bool,
    ) -> anyhow::Result<String> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("pattern required"))?;
        // At least one: with a cap of 0 a search that found a match would
        // answer "No matches found."
        let max = (args["max_results"]
            .as_u64()
            .unwrap_or(MAX_GREP_RESULTS as u64) as usize)
            .max(1);
        let path_glob = self.path_glob(args["path_glob"].as_str())?;

        let mut results = Vec::new();
        let mut total_bytes = 0usize;
        let mut acc = AccumulatorState {
            results: &mut results,
            max_results: max,
            total_bytes: &mut total_bytes,
            byte_budget: max_output_bytes,
            kept_from_model: 0,
            more_matches: false,
            files_in_glob: 0,
        };
        self.grep_recursive(&self.root, pattern, path_glob.as_ref(), &mut acc)?;
        let kept = acc.kept_from_model;
        let cut_at_cap = acc.more_matches;
        if path_glob.is_some() && acc.files_in_glob == 0 {
            // Not "No matches found.": no file was searched at all.
            let raw = args["path_glob"].as_str().unwrap_or_default();
            return Ok(truncate(
                &format!(
                    "{NO_FILES_IN_GLOB} '{raw}'. With no '/' it is matched against the file name in any directory; with one, against the path from the tool root {IN_GLOB_HELP}"
                ),
                max_output_bytes,
            ));
        }

        let found = if results.is_empty() {
            NO_MATCHES.to_string()
        } else {
            results.join("\n")
        };
        // The model should know the search was partial, so a note's room
        // is taken from the matches. Only a budget too small for a note
        // drops it (it is never cut).
        let notes = grep_notes(if note_kept { kept } else { 0 }, cut_at_cap.then_some(max));
        Ok(with_notes(&found, &notes, max_output_bytes))
    }

    fn grep_recursive(
        &self,
        dir: &Path,
        pattern: &str,
        glob: Option<&PathGlob>,
        acc: &mut AccumulatorState<'_>,
    ) -> anyhow::Result<()> {
        if acc.grep_is_done() {
            return Ok(());
        }
        let entries = std::fs::read_dir(dir)?;
        for entry in entries.flatten() {
            if acc.grep_is_done() {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || name == "node_modules"
                || name == "target"
                || name == "__pycache__"
                || name == "venv"
            {
                continue;
            }
            if path
                .symlink_metadata()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                continue;
            }
            if path.is_dir() {
                let walked = self.grep_recursive(&path, pattern, glob, acc);
                // Past the cap the walk only looks for one more match: a
                // directory it cannot read there does not cost the matches
                // already found.
                if !acc.at_match_cap() {
                    walked?;
                }
            } else if path.is_file() {
                let rel = path.strip_prefix(&self.root).unwrap_or(&path);
                if glob.is_some_and(|g| !g.matches(rel)) {
                    continue;
                }
                acc.files_in_glob += 1;
                if self.exclusions.is_some() {
                    // Asked about the canonical path, as `read_file` asks.
                    // One that does not resolve is not searched either.
                    let Ok(canonical) = path.canonicalize() else {
                        continue;
                    };
                    if let Some(exclusions) = self.keeping(&canonical) {
                        acc.kept_from_model += 1;
                        exclusions.skip_in_grep(canonical);
                        continue;
                    }
                }
                if let Ok(content) = std::fs::read_to_string(&path) {
                    for (i, line) in content.lines().enumerate() {
                        if acc.grep_is_done() {
                            break;
                        }
                        if !line.contains(pattern) {
                            continue;
                        }
                        if acc.at_match_cap() {
                            acc.more_matches = true;
                            break;
                        }
                        acc.push(format!("{}:{}: {}", rel.display(), i + 1, line.trim()));
                    }
                }
            }
        }
        Ok(())
    }

    fn exec_find_definition(
        &self,
        args: &serde_json::Value,
        max_output_bytes: usize,
    ) -> anyhow::Result<String> {
        let raw = args["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("name required"))?;
        let name = bare_name(raw);
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            anyhow::bail!("'{raw}' is not an identifier: pass one name, e.g. 'parseRule'");
        }
        let canon_root = self
            .root
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("Cannot resolve root: {e}"))?;
        let path_arg = args["path"].as_str().filter(|p| !p.is_empty());
        let search = match path_arg {
            Some(p) => self.resolve_path(p)?,
            None => canon_root.clone(),
        };
        // Results are shown from the tool root, as the other tools show them.
        let base = if search.is_file() {
            search.parent().unwrap_or(&search)
        } else {
            &search
        };
        let base = base.strip_prefix(&canon_root).unwrap_or(Path::new(""));
        let skip = |abs: &Path| {
            self.exclusions
                .as_deref()
                .is_some_and(|x| x.withholds_from_index(abs, &x.definition_skipped))
        };
        let found = crate::symbol_index::find_definitions(
            &search,
            name,
            &crate::symbol_index::Lookup {
                reviewing: self.reviewing.as_deref(),
                max_results: DEF_MAX_RESULTS,
                max_file_bytes: DEF_MAX_FILE_BYTES,
                skip: &skip,
            },
        );
        let shown = |p: &Path| slashed(&base.join(p));

        let mut notes = Vec::new();
        if found.total > found.definitions.len() {
            notes.push(format!(
                "\n[cut at {} of {} definitions; pass path to narrow the search]",
                found.definitions.len(),
                found.total
            ));
        }
        // Given here also for the literal fallback, whose grep may stop
        // before it reaches these files (its own note is left out).
        if !found.skipped.is_empty() {
            notes.push(format!(
                "\n[{} file(s) {KEPT_FROM_MODEL} were not searched]",
                found.skipped.len()
            ));
        }
        if !found.unreadable.is_empty() {
            let named: Vec<String> = found
                .unreadable
                .iter()
                .take(DEF_UNOUTLINED_SHOWN)
                .map(|p| shown(p))
                .collect();
            let more = found.unreadable.len() - named.len();
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            notes.push(format!(
                "\n[{} file(s) or directories could not be read: {}{more}]",
                found.unreadable.len(),
                named.join(", ")
            ));
        }
        if !found.too_large.is_empty() {
            notes.push(format!(
                "\n[{} file(s) over {DEF_MAX_FILE_BYTES} bytes were not searched]",
                found.too_large.len()
            ));
        }

        if found.definitions.is_empty() {
            let under = path_arg
                .map(|p| format!(" under '{p}'"))
                .unwrap_or_default();
            let head = format!(
                "No definition of '{name}' found by syntax in Rust, TypeScript, TSX, JavaScript, Python or Go files{under}. These are the literal matches for '{name}' instead (grep), {NOT_DEFINITIONS}\n"
            );
            let mut grep_args = serde_json::json!({ "pattern": name });
            // The fallback searches what `path` named (PR #929): nothing
            // narrower for the root, the one file for a file. The glob is
            // matched from a name of the root, so a top-level file is not
            // matched by name in every directory.
            let rel = search.strip_prefix(&canon_root).unwrap_or(Path::new(""));
            if !rel.as_os_str().is_empty() {
                let mut glob = format!(
                    "{}/{}",
                    glob::Pattern::escape(&slashed(&canon_root)),
                    glob::Pattern::escape(&slashed(rel))
                );
                if search.is_dir() {
                    glob.push_str("/**");
                }
                grep_args["path_glob"] = serde_json::json!(glob);
            }
            let room = max_output_bytes.saturating_sub(head.len());
            // A failed walk does not lose the notice and notes (PR #929).
            let grep = self
                .grep_noting_kept(&grep_args, room, false)
                .unwrap_or_else(|e| format!("[the literal search stopped: {e}]"));
            return Ok(with_notes(&(head + &grep), &notes, max_output_bytes));
        }

        if !found.without_outline.is_empty() {
            let named: Vec<String> = found
                .without_outline
                .iter()
                .take(DEF_UNOUTLINED_SHOWN)
                .map(|p| shown(p))
                .collect();
            let more = found.without_outline.len().saturating_sub(named.len());
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            notes.push(format!(
                "\n['{name}' also appears in file(s) this tool cannot read by syntax: {}{more}; grep shows the lines]",
                named.join(", ")
            ));
        }

        let mut text = format!(
            "{} definition(s) of '{name}', by name (imports are not resolved), nearest to the file under review first:\n",
            found.total
        );
        for (i, d) in found.definitions.iter().enumerate() {
            let path = shown(&d.path);
            let kind = match &d.parent {
                Some(parent) => format!("{} of {parent}", d.kind),
                None => d.kind.clone(),
            };
            let (first, last) = (d.start_line, d.end_line);
            if i >= DEF_BODIES {
                let signature = d.signature.lines().next().unwrap_or_default().trim();
                text.push_str(&format!(
                    "\nalso: {path}:{first}-{last} [{kind}] {signature}"
                ));
                continue;
            }
            text.push_str(&format!("\n== {path}:{first}-{last} [{kind}]\n"));
            for (k, line) in d.body.lines().take(DEF_BODY_LINES).enumerate() {
                text.push_str(&format!("{:>4} | {line}\n", first + k));
            }
            let lines = last + 1 - first;
            if lines > DEF_BODY_LINES {
                text.push_str(&format!(
                    "[{} more lines: read_file {path} from line {}]\n",
                    lines - DEF_BODY_LINES,
                    first + DEF_BODY_LINES
                ));
            }
        }
        Ok(with_notes(text.trim_end(), &notes, max_output_bytes))
    }

    fn exec_list_files(
        &self,
        args: &serde_json::Value,
        max_output_bytes: usize,
    ) -> anyhow::Result<String> {
        let subdir = args["path"].as_str().unwrap_or("");
        let pattern = args["pattern"].as_str();
        let dir = if subdir.is_empty() {
            self.root.clone()
        } else {
            // Back under the root as given, so the paths printed are the
            // root-relative ones `read_file` takes (#895).
            let resolved = self.resolve_path(subdir)?;
            let canon_root = self.root.canonicalize()?;
            self.root.join(resolved.strip_prefix(&canon_root)?)
        };

        let mut files = Vec::new();
        let mut total_bytes = 0usize;
        let mut acc = AccumulatorState {
            results: &mut files,
            max_results: 200,
            total_bytes: &mut total_bytes,
            byte_budget: max_output_bytes,
            kept_from_model: 0,
            more_matches: false,
            files_in_glob: 0,
        };
        self.list_recursive(&dir, pattern, &mut acc)?;

        if files.is_empty() {
            Ok("No files found.".into())
        } else {
            Ok(truncate(&files.join("\n"), max_output_bytes))
        }
    }

    fn list_recursive(
        &self,
        dir: &Path,
        glob: Option<&str>,
        acc: &mut AccumulatorState<'_>,
    ) -> anyhow::Result<()> {
        if acc.is_full() {
            return Ok(());
        }
        let entries = std::fs::read_dir(dir)?;
        for entry in entries.flatten() {
            if acc.is_full() {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || name == "node_modules"
                || name == "target"
                || name == "__pycache__"
                || name == "venv"
            {
                continue;
            }
            if path
                .symlink_metadata()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                continue;
            }
            if path.is_dir() {
                self.list_recursive(&path, glob, acc)?;
            } else {
                let rel = path.strip_prefix(&self.root).unwrap_or(&path);
                if let Some(g) = glob
                    && g != "*"
                {
                    let ext = g.trim_start_matches("*.");
                    if let Some(file_ext) = path.extension() {
                        if file_ext.to_string_lossy() != ext {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                acc.push(rel.display().to_string());
            }
        }
        Ok(())
    }
}

/// Whether the scan limit, not the end of the file, stopped the reader: the
/// limited bytes are all consumed and the file has more.
fn scan_was_cut(
    reader: &mut std::io::BufReader<std::io::Take<std::fs::File>>,
) -> std::io::Result<bool> {
    if !reader.buffer().is_empty() || reader.get_ref().limit() > 0 {
        return Ok(false);
    }
    let mut probe = [0u8; 1];
    Ok(std::io::Read::read(reader.get_mut().get_mut(), &mut probe)? > 0)
}

/// Consume one line (through its `\n`, or to EOF) without buffering it.
/// Returns `false` when the reader was already at EOF.
fn skip_line(reader: &mut impl std::io::BufRead) -> std::io::Result<bool> {
    let mut consumed_any = false;
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(consumed_any);
        }
        consumed_any = true;
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(true);
        }
        let len = buf.len();
        reader.consume(len);
    }
}

/// What a `grep` result ends with when it is not every match: `kept` files
/// were kept from the model, and the search stopped at `cut_at` matches
/// with more to find. The kept-files note is first, so it is the last to
/// be dropped for room: the run's stderr note counts those files too.
fn grep_notes(kept: usize, cut_at: Option<usize>) -> Vec<String> {
    let mut notes = Vec::new();
    if kept > 0 {
        notes.push(format!(
            "\n[{kept} file(s) {KEPT_FROM_MODEL} were not searched]"
        ));
    }
    if let Some(max) = cut_at {
        notes.push(format!(
            "\n[stopped at the max_results cap of {max}: there are more matches. Narrow the pattern or path_glob, or raise max_results]"
        ));
    }
    notes
}

/// `body` followed by each of `notes` that fits in `max` whole, earlier
/// notes first; `body` is truncated to the room they leave.
fn with_notes(body: &str, notes: &[String], max: usize) -> String {
    let mut tail = String::new();
    for note in notes {
        if tail.len() + note.len() > max {
            break;
        }
        tail.push_str(note);
    }
    truncate(body, max - tail.len()) + &tail
}

/// The identifier in `raw`: trimmed, without a trailing `()`, and the last
/// part of a qualified name (`Store.total`, `Store::total`).
fn bare_name(raw: &str) -> &str {
    let name = raw.trim().trim_end_matches("()");
    name.rsplit(['.', ':']).next().unwrap_or(name).trim()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        // Reserve space for the marker within the budget so the total
        // output (body + marker) never exceeds `max`.
        if max < CUT_MARKER.len() {
            // Budget too small to fit the marker; just hard-truncate.
            let safe_end = s.floor_char_boundary(max);
            s[..safe_end].to_string()
        } else {
            let body_budget = max - CUT_MARKER.len();
            let safe_end = s.floor_char_boundary(body_budget);
            format!("{}{}", &s[..safe_end], CUT_MARKER)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// #936: which outputs say there was nothing, tool by tool, against ones
    /// that did find something, content that quotes those words included.
    #[test]
    fn found_nothing_is_said_of_empty_outputs_only() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.rs"), "// No matches found.\nfn a() {}\n").unwrap();
        std::fs::write(dir.path().join("empty.rs"), "").unwrap();
        // A match starts with its file's name, whatever that is.
        for name in ["No matches found.rs", "No files match path_glob.rs"] {
            std::fs::write(dir.path().join(name), format!("let {} = 1;\n", &name[3..5])).unwrap();
        }
        for name in [
            "[file is empty].rs",
            "[end_line 1.rs",
            "[start_line 1 is past end of file .rs",
        ] {
            std::fs::write(dir.path().join(name), "in_brackets\n").unwrap();
        }
        let tools = ToolRegistry::new(dir.path());
        for (tool, args, nothing) in [
            ("grep", serde_json::json!({"pattern": "zz"}), true),
            ("grep", serde_json::json!({"pattern": "let ma"}), false),
            ("grep", serde_json::json!({"pattern": "let fi"}), false),
            ("grep", serde_json::json!({"pattern": "in_brackets"}), false),
            (
                "grep",
                serde_json::json!({"pattern": "fn", "path_glob": "*.py"}),
                true,
            ),
            ("grep", serde_json::json!({"pattern": "No matches"}), false),
            ("read_file", serde_json::json!({"path": "empty.rs"}), true),
            (
                "read_file",
                serde_json::json!({"path": "a.rs", "start_line": 9}),
                true,
            ),
            (
                "read_file",
                serde_json::json!({"path": "a.rs", "start_line": 2, "end_line": 1}),
                true,
            ),
            ("read_file", serde_json::json!({"path": "a.rs"}), false),
            ("find_definition", serde_json::json!({"name": "zz"}), true),
            // No definition, but a line that has the word.
            (
                "find_definition",
                serde_json::json!({"name": "matches"}),
                false,
            ),
            ("find_definition", serde_json::json!({"name": "a"}), false),
        ] {
            let output = tools.look_up(tool, &args, 5000).unwrap();
            assert_eq!(
                found_nothing(tool, &output),
                nothing,
                "{tool} {args}: {output}"
            );
        }
        // Not reached is not nothing there.
        std::fs::write(dir.path().join("big.rs"), "let x = 1;\n".repeat(5000)).unwrap();
        let tools = tools.with_read_scan_limit(1000);
        let args = serde_json::json!({"path": "big.rs", "start_line": 4800});
        let output = tools.look_up("read_file", &args, 5000).unwrap();
        assert!(
            output.contains("not reached") && !found_nothing("read_file", &output),
            "{output}"
        );
    }

    fn setup_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("main.py"),
            "def hello():\n    print('hi')\n\ndef world():\n    pass\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/auth.py"),
            "SECRET = 'abc'\ndef login(): pass\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/db.py"),
            "import sqlite3\ndef query(): pass\n",
        )
        .unwrap();
        dir
    }

    /// The grep description says what the search is and what it leaves out
    /// (quorum on #924: a model told "the files under the tool root" reads
    /// no match in `.github` as proof there is none).
    #[test]
    fn the_grep_description_says_what_is_searched_and_what_is_skipped() {
        let dir = TempDir::new().unwrap();
        let defs = ToolRegistry::new(dir.path()).tool_definitions();
        let grep = defs.iter().find(|t| t.name == "grep").unwrap();
        for said in [
            "literal text",
            "case-sensitive",
            "within one line",
            "starts with '.'",
            "symlinks",
            "node_modules",
            "target",
            "__pycache__",
            "venv",
        ] {
            assert!(
                grep.description.contains(said),
                "{said:?}: {}",
                grep.description
            );
        }
    }
    #[test]
    fn registry_lists_tools() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let defs = reg.tool_definitions();
        assert!(defs.len() >= 3);
        assert!(defs.iter().any(|t| t.name == "read_file"));
        assert!(defs.iter().any(|t| t.name == "grep"));
        assert!(defs.iter().any(|t| t.name == "list_files"));
    }

    #[test]
    fn read_file_returns_content() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "main.py"}),
                usize::MAX,
            )
            .unwrap();
        assert!(result.contains("def hello"));
    }

    #[test]
    fn read_file_with_line_range() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "main.py", "start_line": 1, "end_line": 2}),
                usize::MAX,
            )
            .unwrap();
        assert!(result.contains("def hello"));
        assert!(!result.contains("def world"));
    }

    #[test]
    fn read_file_blocks_path_traversal() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg.execute(
            "read_file",
            &serde_json::json!({"path": "../../etc/passwd"}),
            usize::MAX,
        );
        assert!(result.is_err());
    }

    #[test]
    fn read_file_blocks_absolute_path() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg.execute(
            "read_file",
            &serde_json::json!({"path": "/etc/passwd"}),
            usize::MAX,
        );
        assert!(result.is_err());
    }

    #[test]
    fn read_file_truncates_large_output() {
        let dir = TempDir::new().unwrap();
        let big = "x\n".repeat(10000);
        std::fs::write(dir.path().join("big.txt"), &big).unwrap();
        let reg = ToolRegistry::new(dir.path());
        // Use a concrete budget — with usize::MAX there is no truncation.
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "big.txt"}),
                MAX_OUTPUT_CHARS,
            )
            .unwrap();
        assert!(
            result.len() <= MAX_OUTPUT_CHARS,
            "Should truncate large files"
        );
    }

    #[test]
    fn grep_finds_matches() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "grep",
                &serde_json::json!({"pattern": "SECRET"}),
                usize::MAX,
            )
            .unwrap();
        assert!(result.contains("SECRET"));
        assert!(result.contains("auth.py"));
    }

    #[test]
    fn grep_respects_max_results() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "grep",
                &serde_json::json!({"pattern": "def", "max_results": 2}),
                usize::MAX,
            )
            .unwrap();
        let matches: Vec<&str> = result.lines().filter(|l| l.contains("def")).collect();
        assert!(matches.len() <= 2);
    }

    #[test]
    fn list_files_returns_tree() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("list_files", &serde_json::json!({}), usize::MAX)
            .unwrap();
        assert!(result.contains("main.py"));
        assert!(result.contains("auth.py"));
    }

    #[test]
    fn list_files_with_pattern() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "list_files",
                &serde_json::json!({"pattern": "*.py"}),
                usize::MAX,
            )
            .unwrap();
        assert!(result.contains("main.py"));
    }

    #[test]
    fn list_files_with_star_glob_returns_all() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        // Model sends "*" meaning "all files" — should not filter everything out
        let result = reg
            .execute(
                "list_files",
                &serde_json::json!({"path": "src", "pattern": "*"}),
                usize::MAX,
            )
            .unwrap();
        assert!(
            result.contains("auth.py"),
            "Star glob should match all files, got: {}",
            result
        );
    }

    #[test]
    fn list_files_subdir_returns_files() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "list_files",
                &serde_json::json!({"path": "src"}),
                usize::MAX,
            )
            .unwrap();
        assert!(result.contains("auth.py"));
        assert!(result.contains("db.py"));
    }

    #[test]
    fn execute_unknown_tool_errors() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        assert!(
            reg.execute("nonexistent", &serde_json::json!({}), usize::MAX)
                .is_err()
        );
    }

    #[test]
    fn execute_read_file_respects_max_output_bytes() {
        let dir = setup_repo();
        std::fs::write(dir.path().join("big.txt"), "x".repeat(10_000)).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("read_file", &serde_json::json!({"path": "big.txt"}), 200)
            .unwrap();
        assert!(
            result.len() <= 200,
            "read_file output {} exceeded max_output_bytes 200",
            result.len()
        );
    }

    #[test]
    fn execute_grep_respects_max_output_bytes() {
        let dir = setup_repo();
        let content: String = (0..500).map(|i| format!("match line {}\n", i)).collect();
        std::fs::write(dir.path().join("many.txt"), &content).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("grep", &serde_json::json!({"pattern": "match"}), 300)
            .unwrap();
        assert!(
            result.len() <= 300,
            "grep output {} exceeded max_output_bytes 300",
            result.len()
        );
    }

    #[test]
    fn execute_with_large_budget_returns_full_output() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "main.py"}),
                usize::MAX,
            )
            .unwrap();
        assert!(
            result.contains("print"),
            "full output should include file content"
        );
    }

    #[test]
    fn read_file_does_not_allocate_beyond_budget() {
        let dir = setup_repo();
        std::fs::write(dir.path().join("huge.txt"), "y".repeat(1_000_000)).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("read_file", &serde_json::json!({"path": "huge.txt"}), 500)
            .unwrap();
        assert!(result.len() <= 500);
        assert!(result.starts_with("   1 | yyy"), "got: {result}");
        assert!(
            result.ends_with("\n[truncated: line 1 is longer than the remaining output budget]"),
            "got: {result}"
        );
    }

    #[test]
    fn grep_stops_accumulating_at_byte_budget() {
        let dir = setup_repo();
        let content: String = (0..10_000).map(|i| format!("pattern {}\n", i)).collect();
        std::fs::write(dir.path().join("huge.txt"), &content).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("grep", &serde_json::json!({"pattern": "pattern"}), 500)
            .unwrap();
        assert!(result.len() <= 500);
    }

    #[test]
    fn list_files_stops_accumulating_at_byte_budget() {
        let dir = setup_repo();
        for i in 0..200 {
            std::fs::write(dir.path().join(format!("file_{:04}.txt", i)), "x").unwrap();
        }
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("list_files", &serde_json::json!({}), 300)
            .unwrap();
        assert!(result.len() <= 300);
    }

    /// A 5,000-line file of ~60 bytes per line (~300 KB), far past any
    /// prefix the old implementation read.
    fn setup_long_file() -> TempDir {
        let dir = TempDir::new().unwrap();
        let content: String = (1..=5000)
            .map(|i| format!("let value_{i:05} = compute_something_long_enough({i});\n"))
            .collect();
        std::fs::write(dir.path().join("long.rs"), content).unwrap();
        dir
    }

    #[test]
    fn read_file_late_range_returns_those_lines_numbered() {
        // #871: the range used to be selected from the first max_output_bytes
        // of the file, so a late range came back as an empty string.
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": 4800, "end_line": 4850}),
                50_000,
            )
            .unwrap();
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 51, "expected 51 lines, got: {result}");
        assert_eq!(
            lines[0],
            "4800 | let value_04800 = compute_something_long_enough(4800);"
        );
        assert_eq!(
            lines[50],
            "4850 | let value_04850 = compute_something_long_enough(4850);"
        );
        assert!(!result.contains("truncated"), "got: {result}");
    }

    #[test]
    fn read_file_range_past_eof_says_so() {
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": 6000, "end_line": 6010}),
                50_000,
            )
            .unwrap();
        assert_eq!(result, "[start_line 6000 is past end of file (5000 lines)]");
    }

    #[test]
    fn read_file_oversized_range_reports_truncation_line() {
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path());
        let budget = 2_000;
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": 3000, "end_line": 4000}),
                budget,
            )
            .unwrap();
        assert!(result.len() <= budget, "{} > {budget}", result.len());
        assert!(
            result.starts_with("3000 | let value_03000"),
            "got: {result}"
        );
        let last = result.lines().last().unwrap();
        let shown = result.lines().filter(|l| l.contains(" | ")).count();
        let next = 3000 + shown;
        assert_eq!(
            last,
            format!(
                "[truncated at line {next}: read budget used up; lines from {next} on were not read]"
            )
        );
        // The line the notice names really is the first one not shown.
        assert!(!result.contains(&format!("{next} | ")));
        // The budget is the agent's cumulative remainder: what is left after
        // a truncated read cannot show another line, so the notice must not
        // invite a continuation read (CodeRabbit on #872).
        let follow_up = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": next}),
                budget - result.len(),
            )
            .unwrap();
        assert!(!follow_up.contains(" | "), "got: {follow_up}");
        assert!(!result.contains("start_line"), "got: {result}");
    }

    #[test]
    fn read_file_keeps_continuation_advice_when_budget_remains() {
        // CodeRabbit and the quorum CI review on #872: a short line followed
        // by one longer than the budget leaves most of the budget unspent, so
        // a follow-up read can still return content and the notice says so.
        let dir = TempDir::new().unwrap();
        let content = format!("short\n{}\nafter\n", "x".repeat(5_000));
        std::fs::write(dir.path().join("mixed.txt"), content).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let budget = 2_000;
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "mixed.txt"}),
                budget,
            )
            .unwrap();
        assert_eq!(
            result,
            "   1 | short\n[truncated at line 2: it does not fit in this read; continue with start_line 2, or start_line 3 to skip it]"
        );
        let follow_up = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "mixed.txt", "start_line": 2}),
                budget - result.len(),
            )
            .unwrap();
        assert!(follow_up.starts_with("   2 | xxx"), "got: {follow_up}");
    }

    #[test]
    fn read_file_continuation_advice_needs_room_for_a_line_of_content() {
        // CodeRabbit on #872: the advice must leave room for the follow-up
        // read's notice reserve, the line-number prefix, and one character of
        // content, which can be four bytes of UTF-8.
        let budget = 2_000;
        let advice = "[truncated at line 2: it does not fit in this read; continue with start_line 2, or start_line 3 to skip it]";
        let prefix = "   2 | ".len();
        for (spare, advised) in [(3usize, false), (4, true)] {
            // left after this result = READ_NOTICE_RESERVE + prefix + spare
            let left = READ_NOTICE_RESERVE + prefix + spare;
            let first_len = budget - left - advice.len() - "   1 | ".len() - 1;
            let dir = TempDir::new().unwrap();
            let content = format!(
                "{}\n\u{1F600}{}\n",
                "a".repeat(first_len),
                "x".repeat(5_000)
            );
            std::fs::write(dir.path().join("edge.txt"), content).unwrap();
            let reg = ToolRegistry::new(dir.path());
            let result = reg
                .execute(
                    "read_file",
                    &serde_json::json!({"path": "edge.txt"}),
                    budget,
                )
                .unwrap();
            let tail = &result[result.floor_char_boundary(result.len().saturating_sub(160))..];
            assert_eq!(
                result.contains("continue with"),
                advised,
                "spare {spare}: ...{tail}"
            );
            if advised {
                // The follow-up shows content (at least the first character).
                let follow_up = reg
                    .execute(
                        "read_file",
                        &serde_json::json!({"path": "edge.txt", "start_line": 2}),
                        budget - result.len(),
                    )
                    .unwrap();
                assert!(
                    follow_up.starts_with("   2 | \u{1F600}"),
                    "advice given but the follow-up shows no content: {follow_up}"
                );
            }
        }
    }

    #[test]
    fn read_file_reserves_notice_room_only_when_something_follows() {
        // Quorum CI review on #872: a selection that fits the budget was cut
        // because the notice reserve was held back even with nothing after it.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("small.txt"),
            format!("{}\n", "x".repeat(50)),
        )
        .unwrap();
        let reg = ToolRegistry::new(dir.path());
        let whole = format!("   1 | {}", "x".repeat(50));
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "small.txt"}),
                whole.len(),
            )
            .unwrap();
        assert_eq!(result, whole);

        // The same holds for a range that ends before the file does.
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path());
        let line = "  10 | let value_00010 = compute_something_long_enough(10);";
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": 10, "end_line": 10}),
                line.len(),
            )
            .unwrap();
        assert_eq!(result, line);
    }

    #[test]
    fn read_file_invalid_utf8_does_not_hide_later_lines() {
        // #871: the old reader cut the prefix at the first invalid byte, so
        // every line after it came back as if the file ended there.
        let dir = setup_repo();
        std::fs::write(
            dir.path().join("bad.txt"),
            b"ok one\nbad \xff\xfe here\nok three\n",
        )
        .unwrap();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("read_file", &serde_json::json!({"path": "bad.txt"}), 50_000)
            .unwrap();
        assert_eq!(
            result,
            "   1 | ok one\n   2 | bad \u{FFFD}\u{FFFD} here\n   3 | ok three"
        );
    }

    #[test]
    fn read_file_with_no_room_for_a_line_and_a_notice_says_budget_is_exhausted() {
        // Line 2 alone fits, but line 3 does not, and line 2 plus a notice
        // does not either. Saying a line is "longer than the budget" would be
        // false: the lines are short, the budget is spent.
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": 2}),
                60,
            )
            .unwrap();
        assert_eq!(result, "[truncated: output budget exhausted before line 2]");
    }

    #[test]
    fn read_file_selection_that_fits_is_not_cut_for_a_notice_reserve() {
        // Quorum CI review on #872: with a 100-byte budget the four short lines
        // from line 2 fit whole, but the reserve held back for a notice that
        // was never needed turned them into an exhaustion notice.
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "main.py", "start_line": 2}),
                100,
            )
            .unwrap();
        assert_eq!(
            result,
            "   2 |     print('hi')\n   3 | \n   4 | def world():\n   5 |     pass"
        );

        // CodeRabbit's case: a first line past the old reserve threshold
        // followed by a short one; both fit the 2,000-byte budget.
        std::fs::write(
            dir.path().join("two.txt"),
            format!("{}\nb\n", "a".repeat(1_840)),
        )
        .unwrap();
        let result = reg
            .execute("read_file", &serde_json::json!({"path": "two.txt"}), 2_000)
            .unwrap();
        assert_eq!(result, format!("   1 | {}\n   2 | b", "a".repeat(1_840)));
    }

    #[test]
    fn read_file_stops_skipping_at_the_scan_limit_and_says_so() {
        // Quorum CI review on #872: skipping to a late start_line read the
        // whole preceding file with no byte bound. The scan is now capped.
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path()).with_read_scan_limit(1_000);
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "long.rs", "start_line": 4800}),
                50_000,
            )
            .unwrap();
        assert_eq!(
            result,
            "[start_line 4800 not reached: stopped after scanning the first 1000 bytes; the file is too large to read this far]"
        );
    }

    #[test]
    fn read_file_output_cut_by_the_scan_limit_says_so() {
        let dir = setup_long_file();
        let reg = ToolRegistry::new(dir.path()).with_read_scan_limit(1_000);
        let result = reg
            .execute("read_file", &serde_json::json!({"path": "long.rs"}), 50_000)
            .unwrap();
        assert!(
            result.starts_with("   1 | let value_00001"),
            "got: {result}"
        );
        assert!(
            result.ends_with("\n[stopped at line 20: file scan limit of 1000 bytes reached]"),
            "got: {result}"
        );
    }

    #[test]
    fn read_file_exactly_at_the_scan_limit_is_not_reported_as_cut() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("ten.txt"), "123456789\n").unwrap();
        let reg = ToolRegistry::new(dir.path()).with_read_scan_limit(10);
        let whole = reg
            .execute("read_file", &serde_json::json!({"path": "ten.txt"}), 50_000)
            .unwrap();
        assert_eq!(whole, "   1 | 123456789");
        let past = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "ten.txt", "start_line": 3}),
                50_000,
            )
            .unwrap();
        assert_eq!(past, "[start_line 3 is past end of file (1 lines)]");
    }

    #[test]
    fn read_file_end_before_start_says_so() {
        let dir = setup_repo();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "main.py", "start_line": 4, "end_line": 2}),
                usize::MAX,
            )
            .unwrap();
        assert_eq!(result, "[end_line 2 is before start_line 4; nothing read]");
    }

    #[test]
    fn read_file_handles_utf8_boundary_truncation() {
        let dir = setup_repo();
        let content = "hello\u{1F600}world\u{1F600}end";
        std::fs::write(dir.path().join("emoji.txt"), content).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let result = reg
            .execute("read_file", &serde_json::json!({"path": "emoji.txt"}), 15)
            .unwrap();
        assert!(
            result.len() <= 15,
            "result {} exceeds budget 15",
            result.len()
        );
    }

    // ---- #895: the path the prompt shows is a path the tools accept ----

    /// A git repository whose tool root is the package `signals/github`,
    /// as `find_project_root` picks it. `outside.ts` is in the repository
    /// but not under the tool root.
    fn setup_monorepo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let pkg = dir.path().join("signals/github");
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(pkg.join("package.json"), "{}\n").unwrap();
        std::fs::write(pkg.join("src/index.ts"), "export const marker = 1;\n").unwrap();
        std::fs::write(dir.path().join("outside.ts"), "export const secret = 2;\n").unwrap();
        dir
    }

    fn read(reg: &ToolRegistry, path: &str) -> anyhow::Result<String> {
        reg.execute(
            "read_file",
            &serde_json::json!({ "path": path }),
            usize::MAX,
        )
    }

    #[test]
    fn read_file_accepts_a_path_from_the_repository_root() {
        let dir = setup_monorepo();
        let reg = ToolRegistry::new(&dir.path().join("signals/github"));
        let out = read(&reg, "signals/github/src/index.ts").unwrap();
        assert!(out.contains("marker = 1"), "{out}");
        // The root-relative form still works.
        assert!(read(&reg, "src/index.ts").unwrap().contains("marker = 1"));
    }

    #[test]
    fn list_files_accepts_the_tool_root_named_from_the_repository_root() {
        let dir = setup_monorepo();
        let reg = ToolRegistry::new(&dir.path().join("signals/github"));
        for path in ["signals/github", "signals/github/src"] {
            let out = reg
                .execute(
                    "list_files",
                    &serde_json::json!({ "path": path }),
                    usize::MAX,
                )
                .unwrap();
            assert!(out.lines().any(|l| l == "src/index.ts"), "{path}: {out}");
        }
    }

    /// The reviewed file's path as invoked from another directory is
    /// absolute, and the prompt shows it as typed. The root is given
    /// through a symlink, so its name as given and its canonical name
    /// differ on every platform, not only where the temp dir is a symlink.
    #[cfg(unix)]
    #[test]
    fn read_file_accepts_an_absolute_path_under_the_tool_root() {
        let dir = setup_monorepo();
        let root = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("signals/github"), &root).unwrap();
        let reg = ToolRegistry::new(&root);
        let typed = root.join("src/index.ts");
        let canonical = typed.canonicalize().unwrap();
        assert_ne!(typed, canonical);
        for path in [typed, canonical] {
            let out = read(&reg, path.to_str().unwrap()).unwrap();
            assert!(out.contains("marker = 1"), "{}: {out}", path.display());
        }
    }

    /// Without a `.git`, a relative root as typed is still a prefix of the
    /// path the prompt shows. `Path::new("signals/github")` is relative to
    /// the process directory, so this one uses the tool root's own name.
    #[test]
    fn read_file_accepts_a_path_that_starts_with_the_root_as_given() {
        let dir = setup_monorepo();
        std::fs::remove_dir(dir.path().join(".git")).unwrap();
        let root = dir.path().join("signals/github");
        let reg = ToolRegistry::new(&root);
        let shown = format!("{}/src/index.ts", root.display());
        assert!(read(&reg, &shown).unwrap().contains("marker = 1"));
        // No repository, so no repository-relative form.
        assert!(read(&reg, "signals/github/src/index.ts").is_err());
    }

    #[test]
    fn a_repository_path_outside_the_tool_root_is_still_refused() {
        let dir = setup_monorepo();
        let root = dir.path().join("signals/github");
        let reg = ToolRegistry::new(&root);
        let outside_abs = dir.path().join("outside.ts");
        for path in [
            "outside.ts",
            "../../outside.ts",
            "signals/github/../../outside.ts",
            "signals/github/../../../../../etc/passwd",
            outside_abs.to_str().unwrap(),
            &format!("{}/../../outside.ts", root.display()),
            "/etc/passwd",
        ] {
            let got = read(&reg, path);
            assert!(got.is_err(), "{path} was read: {got:?}");
        }
    }

    /// A symlink under the tool root that points out of it stays refused
    /// under every spelling of its path.
    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_tool_root_is_refused_by_every_spelling() {
        let dir = setup_monorepo();
        let root = dir.path().join("signals/github");
        std::os::unix::fs::symlink(dir.path().join("outside.ts"), root.join("src/link.ts"))
            .unwrap();
        let reg = ToolRegistry::new(&root);
        for path in [
            "src/link.ts".to_string(),
            "signals/github/src/link.ts".to_string(),
            format!("{}/src/link.ts", root.display()),
        ] {
            let got = read(&reg, &path);
            assert!(got.is_err(), "{path} was read: {got:?}");
        }
    }

    /// A file that exists at the path as written wins over the same path
    /// read from the repository root.
    #[test]
    fn a_path_that_exists_under_the_tool_root_is_read_as_written() {
        let dir = setup_monorepo();
        let root = dir.path().join("signals/github");
        let nested = root.join("signals/github/src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("index.ts"), "export const nested = 3;\n").unwrap();
        let reg = ToolRegistry::new(&root);
        let out = read(&reg, "signals/github/src/index.ts").unwrap();
        assert!(out.contains("nested = 3"), "{out}");
    }

    /// A tool root that is itself a repository root, checked out inside
    /// another repository (a dotfiles repo in the home directory), has no
    /// repository-relative name: the outer one would put the machine's
    /// directories in the error the model reads.
    #[test]
    fn a_repository_root_takes_no_name_from_an_outer_repository() {
        let dir = setup_monorepo();
        let root = dir.path().join("signals/github");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let reg = ToolRegistry::new(&root);
        let err = read(&reg, "signals/github/src/index.ts")
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with("relative to the tool root; list_files with no path lists it."),
            "{err}"
        );
    }

    #[test]
    fn a_path_error_says_what_paths_are_relative_to() {
        let dir = setup_monorepo();
        let reg = ToolRegistry::new(&dir.path().join("signals/github"));
        let err = read(&reg, "signals/other/src/index.ts")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("relative to the tool root")
                && err.contains("`signals/github` in the repository")
                && err.contains("list_files"),
            "{err}"
        );
        // The machine's own directories are not part of the message.
        assert!(!err.contains(dir.path().to_str().unwrap()), "{err}");
        let err = read(&reg, "/etc/passwd").unwrap_err().to_string();
        assert!(err.contains("relative to the tool root"), "{err}");
    }

    /// `list_files` of a subdirectory prints paths `read_file` takes, not
    /// the canonical absolute ones (a relative root, a symlinked temp dir).
    #[cfg(unix)]
    #[test]
    fn list_files_of_a_subdirectory_prints_root_relative_paths() {
        let dir = setup_monorepo();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("signals/github"), &link).unwrap();
        let reg = ToolRegistry::new(&link);
        let out = reg
            .execute(
                "list_files",
                &serde_json::json!({ "path": "src" }),
                usize::MAX,
            )
            .unwrap();
        assert_eq!(out, "src/index.ts");
    }

    // -- #891: files the repository keeps from the model --

    /// `setup_repo` with a registry that keeps everything under `src/` from
    /// the model. The predicate gets the canonical path, as the tools
    /// resolve it.
    fn registry_keeping_src(dir: &TempDir) -> (ToolRegistry, std::sync::Arc<ModelExclusions>) {
        let kept = dir.path().canonicalize().unwrap().join("src");
        let exclusions =
            std::sync::Arc::new(ModelExclusions::new(move |p: &Path| p.starts_with(&kept)));
        (
            ToolRegistry::new(dir.path()).with_exclusions(exclusions.clone()),
            exclusions,
        )
    }

    #[test]
    fn read_file_refuses_a_file_kept_from_the_model() {
        let dir = setup_repo();
        let (reg, exclusions) = registry_keeping_src(&dir);
        let err = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "src/auth.py"}),
                usize::MAX,
            )
            .expect_err("an excluded file must not be read")
            .to_string();
        assert!(
            err.contains("kept from the model by the repository's review config"),
            "{err}"
        );
        assert!(!err.contains("SECRET"), "{err}");
        assert_eq!(exclusions.refused_reads(), 1);

        // A file the predicate does not name reads as before, uncounted.
        let ok = reg
            .execute(
                "read_file",
                &serde_json::json!({"path": "main.py"}),
                usize::MAX,
            )
            .unwrap();
        assert!(ok.contains("def hello"));
        assert_eq!(exclusions.refused_reads(), 1);
    }

    /// The predicate is asked about the file the path resolves to, so
    /// neither `..` nor a symlink outside the excluded directory is a way in.
    #[cfg(unix)]
    #[test]
    fn read_file_refuses_an_alias_of_a_file_kept_from_the_model() {
        let dir = setup_repo();
        std::os::unix::fs::symlink(dir.path().join("src/auth.py"), dir.path().join("alias.py"))
            .unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("docs/link")).unwrap();
        let (reg, exclusions) = registry_keeping_src(&dir);
        for path in ["alias.py", "docs/../src/auth.py", "docs/link/auth.py"] {
            let got = reg.execute("read_file", &serde_json::json!({"path": path}), usize::MAX);
            let err = got
                .expect_err(&format!("{path} reaches an excluded file"))
                .to_string();
            assert!(err.contains("kept from the model"), "{path}: {err}");
        }
        assert_eq!(exclusions.refused_reads(), 3);
    }

    /// #895 gave a file more spellings than its root-relative path: from
    /// the repository root, and absolute. Each resolves to the same file,
    /// so each is refused.
    #[test]
    fn read_file_refuses_every_spelling_of_a_file_kept_from_the_model() {
        let dir = setup_monorepo();
        let root = dir.path().join("signals/github");
        let kept = root.canonicalize().unwrap().join("src/index.ts");
        let exclusions = std::sync::Arc::new(ModelExclusions::new(move |p: &Path| p == kept));
        let reg = ToolRegistry::new(&root).with_exclusions(exclusions.clone());
        let absolute = root.join("src/index.ts");
        for path in [
            "src/index.ts",
            "signals/github/src/index.ts",
            absolute.to_str().unwrap(),
        ] {
            let err = read(&reg, path)
                .expect_err(&format!("{path} reaches an excluded file"))
                .to_string();
            assert!(err.contains("kept from the model"), "{path}: {err}");
        }
        assert_eq!(exclusions.refused_reads(), 3);
    }

    #[test]
    fn grep_skips_files_kept_from_the_model_and_says_so() {
        let dir = setup_repo();
        std::fs::write(dir.path().join("top.py"), "def login_page(): pass\n").unwrap();
        let (reg, exclusions) = registry_keeping_src(&dir);
        let result = reg
            .execute("grep", &serde_json::json!({"pattern": "login"}), usize::MAX)
            .unwrap();
        assert!(result.contains("top.py:1:"), "{result}");
        assert!(!result.contains("auth.py"), "{result}");
        assert!(
            result.ends_with(
                "\n[2 file(s) kept from the model by the repository's review config were not searched]"
            ),
            "{result}"
        );
        assert_eq!(exclusions.grep_skipped(), 2);

        // The same two files again: counted once per run, not per call.
        let none = reg
            .execute(
                "grep",
                &serde_json::json!({"pattern": "SECRET"}),
                usize::MAX,
            )
            .unwrap();
        assert_eq!(
            none,
            "No matches found.\n[2 file(s) kept from the model by the repository's review config were not searched]"
        );
        assert_eq!(exclusions.grep_skipped(), 2);
        assert_eq!(exclusions.refused_reads(), 0);

        // A file the glob already leaves out was not withheld by the config.
        std::fs::write(dir.path().join("src/notes.md"), "login\n").unwrap();
        let globbed = reg
            .execute(
                "grep",
                &serde_json::json!({"pattern": "login", "path_glob": "*.py"}),
                usize::MAX,
            )
            .unwrap();
        assert!(globbed.contains("[2 file(s) kept"), "{globbed}");
    }

    /// The note's room comes out of the matches, so a full result still
    /// says the search was partial. Only a budget smaller than the note
    /// drops it, whole: it is never cut by the budget's truncation.
    #[test]
    fn grep_note_is_whole_or_absent_at_every_budget() {
        let dir = setup_repo();
        let (reg, _) = registry_keeping_src(&dir);
        let note =
            "\n[2 file(s) kept from the model by the repository's review config were not searched]";
        for budget in 0..=250 {
            let out = reg
                .execute("grep", &serde_json::json!({"pattern": "def"}), budget)
                .unwrap();
            assert!(out.len() <= budget, "{} > {budget}: {out}", out.len());
            if budget >= note.len() {
                assert!(out.ends_with(note), "no note at {budget}: {out}");
            } else {
                assert!(!out.contains("[2 file"), "cut note at {budget}: {out}");
            }
        }
    }

    #[test]
    fn list_files_still_names_files_kept_from_the_model() {
        let dir = setup_repo();
        let (reg, exclusions) = registry_keeping_src(&dir);
        let listed = reg
            .execute("list_files", &serde_json::json!({}), usize::MAX)
            .unwrap();
        assert!(listed.contains("auth.py"), "{listed}");
        assert_eq!(exclusions.refused_reads() + exclusions.grep_skipped(), 0);
    }

    /// With a predicate that keeps nothing, every tool answers byte for byte
    /// what a registry without one answers.
    #[test]
    fn exclusions_that_keep_nothing_change_no_tool_output() {
        let dir = setup_repo();
        let plain = ToolRegistry::new(dir.path());
        let exclusions = std::sync::Arc::new(ModelExclusions::new(|_: &Path| false));
        let gated = ToolRegistry::new(dir.path()).with_exclusions(exclusions.clone());
        for (tool, args) in [
            ("read_file", serde_json::json!({"path": "src/auth.py"})),
            ("grep", serde_json::json!({"pattern": "def"})),
            ("grep", serde_json::json!({"pattern": "no such text"})),
            ("list_files", serde_json::json!({})),
        ] {
            // Small budgets too: truncation is part of the output.
            for budget in [usize::MAX, 0, 5, 16, 17, 40, 90] {
                assert_eq!(
                    gated.execute(tool, &args, budget).unwrap(),
                    plain.execute(tool, &args, budget).unwrap(),
                    "{tool} {args} at {budget}"
                );
            }
        }
        // Two registries would agree on a note both wrongly added: pin one.
        let none = serde_json::json!({"pattern": "no such text"});
        assert_eq!(
            gated.execute("grep", &none, usize::MAX).unwrap(),
            "No matches found."
        );
        assert_eq!(exclusions.refused_reads() + exclusions.grep_skipped(), 0);
    }

    /// Files that all hold `marker`, at several depths and extensions.
    fn setup_glob_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        for file in [
            "top.ts",
            "src/a.ts",
            "src/a.rs",
            "src/deep/b.ts",
            "other/c.ts",
            "tests/t.rs",
            "tests/sub/u.rs",
        ] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "let marker = 1;\n").unwrap();
        }
        dir
    }

    /// The files a `grep` for `marker` under `path_glob` found, sorted.
    fn globbed(reg: &ToolRegistry, path_glob: &str) -> Vec<String> {
        let out = reg
            .execute(
                "grep",
                &serde_json::json!({"pattern": "marker", "path_glob": path_glob}),
                usize::MAX,
            )
            .unwrap();
        let mut files: Vec<String> = out
            .lines()
            .filter_map(|l| l.split_once(":1: "))
            .map(|(file, _)| file.replace('\\', "/"))
            .collect();
        files.sort();
        files
    }

    #[test]
    fn grep_path_glob_with_a_directory_matches_the_root_relative_path() {
        let dir = setup_glob_repo();
        let reg = ToolRegistry::new(dir.path());
        assert_eq!(globbed(&reg, "src/**/*.ts"), ["src/a.ts", "src/deep/b.ts"]);
        // `*` stays inside one directory.
        assert_eq!(globbed(&reg, "tests/*.rs"), ["tests/t.rs"]);
        assert_eq!(globbed(&reg, "src/deep/*"), ["src/deep/b.ts"]);
        assert_eq!(globbed(&reg, "src/*"), ["src/a.rs", "src/a.ts"]);
        assert_eq!(
            globbed(&reg, "src/**"),
            ["src/a.rs", "src/a.ts", "src/deep/b.ts"]
        );
        assert_eq!(globbed(&reg, "./src/*.ts"), ["src/a.ts"]);
        // A directory is everything under it.
        assert_eq!(
            globbed(&reg, "src/"),
            ["src/a.rs", "src/a.ts", "src/deep/b.ts"]
        );
        assert_eq!(
            globbed(&reg, "**/*.ts"),
            ["other/c.ts", "src/a.ts", "src/deep/b.ts", "top.ts"]
        );
        // A whole path names one file.
        assert_eq!(globbed(&reg, "tests/sub/u.rs"), ["tests/sub/u.rs"]);
    }

    /// What `*.ts` did before it was a glob: every directory.
    #[test]
    fn grep_path_glob_without_a_directory_matches_the_file_name_anywhere() {
        let dir = setup_glob_repo();
        let reg = ToolRegistry::new(dir.path());
        assert_eq!(
            globbed(&reg, "*.ts"),
            ["other/c.ts", "src/a.ts", "src/deep/b.ts", "top.ts"]
        );
        assert_eq!(globbed(&reg, "a.*"), ["src/a.rs", "src/a.ts"]);
        assert_eq!(globbed(&reg, "*").len(), 7);
        assert_eq!(globbed(&reg, "").len(), 7);
        assert_eq!(globbed(&reg, "./").len(), 7);
    }

    /// A glob that selects no file searched nothing, which is not the
    /// same answer as text that is not there.
    #[test]
    fn grep_says_when_path_glob_matches_no_file() {
        let dir = setup_glob_repo();
        let reg = ToolRegistry::new(dir.path());
        let grep = |pattern: &str, path_glob: &str| {
            reg.execute(
                "grep",
                &serde_json::json!({"pattern": pattern, "path_glob": path_glob}),
                usize::MAX,
            )
            .unwrap()
        };
        for path_glob in ["*.py", "src", "lib/**/*.ts"] {
            let out = grep("marker", path_glob);
            assert!(
                out.starts_with(&format!("No files match path_glob '{path_glob}'. ")),
                "{path_glob}: {out}"
            );
        }
        // Files matched, the text did not.
        assert_eq!(grep("no such text", "*.ts"), "No matches found.");
        assert_eq!(grep("no such text", "*"), "No matches found.");
    }

    /// #895: the prompt names files from the repository root, so a glob
    /// built from that name is read with the root's name removed.
    #[test]
    fn grep_path_glob_accepts_the_tool_root_named_from_the_repository_root() {
        let dir = setup_monorepo();
        let reg = ToolRegistry::new(&dir.path().join("signals/github"));
        let grep = |path_glob: &str| {
            reg.execute(
                "grep",
                &serde_json::json!({"pattern": "export", "path_glob": path_glob}),
                usize::MAX,
            )
            .unwrap()
        };
        let plain = grep("src/*.ts");
        assert!(plain.contains("marker"), "{plain}");
        assert_eq!(grep("signals/github/src/*.ts"), plain);
        // Still only the tool root: `outside.ts` is above it.
        assert_eq!(grep("*.ts"), plain);
        assert!(
            grep("signals/*.ts").starts_with("No files match path_glob"),
            "outside.ts is above the tool root"
        );
    }

    #[test]
    fn grep_with_an_invalid_path_glob_is_a_tool_error_that_says_so() {
        let dir = setup_glob_repo();
        let reg = ToolRegistry::new(dir.path());
        let err = reg
            .execute(
                "grep",
                &serde_json::json!({"pattern": "marker", "path_glob": "src/[*.ts"}),
                usize::MAX,
            )
            .expect_err("`src/[*.ts` is not a glob")
            .to_string();
        assert!(err.starts_with("Invalid path_glob 'src/[*.ts': "), "{err}");
    }

    #[test]
    fn grep_cut_at_the_match_cap_says_so() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("three.txt"), "hit 1\nmiss\nhit 2\nhit 3\n").unwrap();
        let reg = ToolRegistry::new(dir.path());
        let grep = |max: u64| {
            reg.execute(
                "grep",
                &serde_json::json!({"pattern": "hit", "max_results": max}),
                usize::MAX,
            )
            .unwrap()
        };
        assert_eq!(
            grep(2),
            "three.txt:1: hit 1\nthree.txt:3: hit 2\n[stopped at the max_results cap of 2: there are more matches. Narrow the pattern or path_glob, or raise max_results]"
        );
        // Exactly as many matches as the cap: nothing was cut.
        assert_eq!(
            grep(3),
            "three.txt:1: hit 1\nthree.txt:3: hit 2\nthree.txt:4: hit 3"
        );
        assert_eq!(grep(4), grep(3));
        // A cap of 0 is read as 1: it could only answer "No matches found."
        assert_eq!(
            grep(0),
            "three.txt:1: hit 1\n[stopped at the max_results cap of 1: there are more matches. Narrow the pattern or path_glob, or raise max_results]"
        );
    }

    /// A `\` in a file name is not a directory separator where `/` is.
    #[cfg(unix)]
    #[test]
    fn grep_path_glob_does_not_read_a_backslash_in_a_name_as_a_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src\\a.ts"), "let marker = 1;\n").unwrap();
        let reg = ToolRegistry::new(dir.path());
        assert_eq!(globbed(&reg, "src/*.ts"), [] as [&str; 0]);
        assert_eq!(globbed(&reg, "*.ts").len(), 1);
    }

    /// Reading on past the cap must not turn a found result into an error.
    #[cfg(unix)]
    #[test]
    fn grep_keeps_its_matches_when_a_directory_past_the_cap_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        for name in ["p", "q"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        // The walk's order is the directory's: the match goes in whichever
        // it reads first, and the other is made unreadable.
        let order: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        std::fs::write(order[0].join("hit.txt"), "hit\n").unwrap();
        let locked = &order[1];
        std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let reg = ToolRegistry::new(dir.path());
        let got = reg.execute(
            "grep",
            &serde_json::json!({"pattern": "hit", "max_results": 1}),
            usize::MAX,
        );
        std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = got.expect("the match was found before the unreadable directory");
        assert!(out.ends_with("hit.txt:1: hit"), "{out}");
    }

    /// The match after the cap may be in a later file.
    #[test]
    fn grep_cut_at_the_match_cap_by_a_later_file_says_so() {
        let dir = TempDir::new().unwrap();
        for i in 0..MAX_GREP_RESULTS + 1 {
            std::fs::write(dir.path().join(format!("f{i:02}.txt")), "hit\n").unwrap();
        }
        let reg = ToolRegistry::new(dir.path());
        let out = reg
            .execute("grep", &serde_json::json!({"pattern": "hit"}), usize::MAX)
            .unwrap();
        let cap = MAX_GREP_RESULTS;
        assert_eq!(out.lines().filter(|l| l.ends_with(":1: hit")).count(), cap);
        assert!(
            out.ends_with(&format!("\n[stopped at the max_results cap of {cap}: there are more matches. Narrow the pattern or path_glob, or raise max_results]")),
            "{out}"
        );
    }

    /// Notes take their room from the body, an earlier note has first
    /// call on it, and none is ever cut.
    #[test]
    fn with_notes_keeps_each_note_whole_or_drops_it_earlier_ones_first() {
        let body = "x".repeat(400);
        let notes = [
            "\n[first note]".to_string(),
            "\n[the second note]".to_string(),
        ];
        let (first, both) = (notes[0].len(), notes[0].len() + notes[1].len());
        for budget in 0..=500 {
            let out = with_notes(&body, &notes, budget);
            assert!(out.len() <= budget, "{} > {budget}: {out}", out.len());
            assert_eq!(out.contains("[first"), budget >= first, "{budget}: {out}");
            assert_eq!(out.contains("[the"), budget >= both, "{budget}: {out}");
            if budget >= both {
                assert!(out.ends_with("\n[first note]\n[the second note]"), "{out}");
            }
        }
        assert_eq!(
            with_notes("short", &notes, 500),
            "short\n[first note]\n[the second note]"
        );
        assert_eq!(with_notes("short", &[], 500), "short");
        // A later note that would fit is not kept past an earlier one that
        // does not.
        let long_first = ["\n[a long first note]".to_string(), "\n[b]".to_string()];
        assert_eq!(with_notes("short", &long_first, 10), "short");
    }

    /// The note for files kept from the model had the budget to itself
    /// before the cap note existed, so it comes first.
    #[test]
    fn grep_notes_put_the_files_kept_from_the_model_first() {
        let kept =
            "\n[2 file(s) kept from the model by the repository's review config were not searched]";
        let cap = "\n[stopped at the max_results cap of 20: there are more matches. Narrow the pattern or path_glob, or raise max_results]";
        assert_eq!(grep_notes(2, Some(20)), [kept, cap]);
        assert_eq!(grep_notes(2, None), [kept]);
        assert_eq!(grep_notes(0, Some(20)), [cap]);
        assert!(grep_notes(0, None).is_empty());
    }

    #[test]
    fn grep_cut_at_the_cap_still_skips_files_kept_from_the_model() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("kept.txt"), "hit\n").unwrap();
        std::fs::write(dir.path().join("open.txt"), "hit 1\nhit 2\n").unwrap();
        let kept = dir.path().canonicalize().unwrap().join("kept.txt");
        let exclusions = std::sync::Arc::new(ModelExclusions::new(move |p: &Path| p == kept));
        let reg = ToolRegistry::new(dir.path()).with_exclusions(exclusions);
        let grep = |max: u64, budget: usize| {
            reg.execute(
                "grep",
                &serde_json::json!({"pattern": "hit", "max_results": max}),
                budget,
            )
            .unwrap()
        };
        // Nothing cut: the walk visits every file, so the kept one is counted.
        let kept_note =
            "\n[1 file(s) kept from the model by the repository's review config were not searched]";
        assert_eq!(
            grep(2, usize::MAX),
            format!("open.txt:1: hit 1\nopen.txt:2: hit 2{kept_note}")
        );
        // Cut: whether the kept file was reached first is the directory's
        // order, so only the cap note's place is pinned.
        let cut = grep(1, usize::MAX);
        assert!(cut.starts_with("open.txt:1: hit 1\n["), "{cut}");
        assert!(cut.ends_with("\n[stopped at the max_results cap of 1: there are more matches. Narrow the pattern or path_glob, or raise max_results]"), "{cut}");
        assert!(!cut.contains("hit 2"), "{cut}");
        assert!(!cut.contains("kept.txt"), "{cut}");
    }

    // -- #917: find_definition, behind QUORUM_DEEP_FIND_DEFINITION --

    fn def_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, text: &str| {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let body = |n: usize| {
            let mut s = "pub fn settle(x: u32) -> u32 {\n".to_string();
            for i in 0..n {
                s.push_str(&format!("    let _l{i} = x;\n"));
            }
            s + "    x\n}\n"
        };
        write("src/review/page.rs", "fn page() { settle(1); }\n");
        write("src/review/settle.rs", &body(1));
        write("src/other/settle.rs", &body(200));
        write("lib/settle.rs", &body(1));
        write("scripts/settle.sh", "settle() {\n  echo hi\n}\n");
        dir
    }

    fn def_registry(dir: &TempDir) -> ToolRegistry {
        ToolRegistry::new(dir.path())
            .with_find_definition(true)
            .with_reviewed_file(&dir.path().join("src/review/page.rs"))
    }

    fn find(reg: &ToolRegistry, args: serde_json::Value, max: usize) -> String {
        reg.execute("find_definition", &args, max).unwrap()
    }

    #[test]
    fn find_definition_is_offered_only_when_enabled() {
        let dir = TempDir::new().unwrap();
        let names = |reg: &ToolRegistry| -> Vec<String> {
            reg.tool_definitions().into_iter().map(|t| t.name).collect()
        };
        let off = ToolRegistry::new(dir.path());
        assert_eq!(names(&off), ["read_file", "grep", "list_files"]);
        assert!(
            off.execute("find_definition", &serde_json::json!({"name": "x"}), 1000)
                .is_err()
        );
        let on = ToolRegistry::new(dir.path()).with_find_definition(true);
        assert_eq!(
            names(&on),
            ["read_file", "grep", "list_files", "find_definition"]
        );
    }

    #[test]
    fn find_definition_shows_two_bodies_nearest_first_and_lists_the_rest() {
        let dir = def_repo();
        let out = find(
            &def_registry(&dir),
            serde_json::json!({"name": "settle"}),
            50_000,
        );
        let first = out
            .find("== src/review/settle.rs:1-4 [function]")
            .expect(&out);
        let second = out
            .find("== src/other/settle.rs:1-203 [function]")
            .expect(&out);
        assert!(first < second, "{out}");
        assert!(
            out.contains("   1 | pub fn settle(x: u32) -> u32 {"),
            "{out}"
        );
        // A long body stops at the line cap and says where to read on.
        assert!(out.contains("  90 |     let _l88 = x;"), "{out}");
        assert!(!out.contains("  91 |"), "{out}");
        assert!(
            out.contains("[113 more lines: read_file src/other/settle.rs from line 91]"),
            "{out}"
        );
        // The third is listed by path and line, without its body.
        assert!(
            out.contains("\nalso: lib/settle.rs:1-4 [function] pub fn settle(x: u32) -> u32"),
            "{out}"
        );
        // A file with no outline that contains the name is named.
        assert!(out.contains("scripts/settle.sh"), "{out}");
    }

    #[test]
    fn find_definition_names_a_member_by_its_parent_and_accepts_a_qualified_name() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("store.py"),
            "class Store:\n    def total(self):\n        return 1\n",
        )
        .unwrap();
        let reg = ToolRegistry::new(dir.path()).with_find_definition(true);
        let out = find(&reg, serde_json::json!({"name": "Store.total()"}), 50_000);
        assert!(out.contains("== store.py:2-3 [method of Store]"), "{out}");
        assert!(out.contains("   3 |         return 1"), "{out}");
    }

    #[test]
    fn find_definition_falls_back_to_a_literal_search_and_says_so() {
        let dir = def_repo();
        let out = find(
            &def_registry(&dir),
            serde_json::json!({"name": "echo"}),
            50_000,
        );
        assert!(
            out.starts_with("No definition of 'echo' found by syntax"),
            "{out}"
        );
        assert!(out.contains("literal matches"), "{out}");
        assert!(out.contains("scripts/settle.sh:2: echo hi"), "{out}");
    }

    /// PR #929 (CodeRabbit): the literal fallback searches what `path`
    /// names: `.` is everything, a top-level file is that file only.
    #[test]
    fn the_literal_fallback_keeps_the_path_it_was_given() {
        let dir = def_repo();
        std::fs::write(dir.path().join("run.sh"), "echo top\n").unwrap();
        let reg = def_registry(&dir);
        let everywhere = find(
            &reg,
            serde_json::json!({"name": "echo", "path": "."}),
            50_000,
        );
        assert!(
            everywhere.contains("scripts/settle.sh:2: echo hi"),
            "{everywhere}"
        );
        assert!(everywhere.contains("run.sh:1: echo top"), "{everywhere}");
        let one = find(
            &reg,
            serde_json::json!({"name": "echo", "path": "run.sh"}),
            50_000,
        );
        assert!(one.contains("run.sh:1: echo top"), "{one}");
        assert!(!one.contains("scripts/"), "{one}");
        let sub = find(
            &reg,
            serde_json::json!({"name": "echo", "path": "scripts"}),
            50_000,
        );
        assert!(sub.contains("scripts/settle.sh:2: echo hi"), "{sub}");
        assert!(!sub.contains("run.sh:1"), "{sub}");
    }

    /// PR #929 (quorum): an unreadable directory that stops the literal
    /// fallback does not lose the notice and the notes already made.
    #[cfg(unix)]
    #[test]
    fn a_failed_literal_fallback_keeps_the_notice_and_notes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = def_repo();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&locked).is_ok();
        let out = def_registry(&dir).execute(
            "find_definition",
            &serde_json::json!({"name": "absent_name"}),
            50_000,
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            return;
        }
        let out = out.expect("a tool answer, not an error");
        assert!(
            out.starts_with("No definition of 'absent_name' found by syntax"),
            "{out}"
        );
        assert!(out.contains("[the literal search stopped:"), "{out}");
        assert!(out.contains("could not be read: locked"), "{out}");
    }

    #[test]
    fn find_definition_says_when_a_file_could_not_be_read() {
        let dir = def_repo();
        std::fs::write(
            dir.path().join("src/latin1.rs"),
            b"fn settle() {} // caf\xe9\n",
        )
        .unwrap();
        let out = find(
            &def_registry(&dir),
            serde_json::json!({"name": "settle"}),
            50_000,
        );
        assert!(
            out.contains("[1 file(s) or directories could not be read: src/latin1.rs]"),
            "{out}"
        );
    }

    #[test]
    fn find_definition_says_when_results_were_cut() {
        let dir = TempDir::new().unwrap();
        for i in 0..25 {
            std::fs::write(
                dir.path().join(format!("m{i:02}.py")),
                "def run():\n    pass\n",
            )
            .unwrap();
        }
        let reg = ToolRegistry::new(dir.path()).with_find_definition(true);
        let out = find(&reg, serde_json::json!({"name": "run"}), 50_000);
        assert!(
            out.contains("[cut at 20 of 25 definitions; pass path to narrow the search]"),
            "{out}"
        );
    }

    #[test]
    fn find_definition_stays_within_the_byte_budget_and_keeps_its_notes() {
        let dir = TempDir::new().unwrap();
        for i in 0..25 {
            std::fs::write(
                dir.path().join(format!("m{i:02}.py")),
                "def run():\n    pass\n",
            )
            .unwrap();
        }
        let reg = ToolRegistry::new(dir.path()).with_find_definition(true);
        let out = find(&reg, serde_json::json!({"name": "run"}), 300);
        assert!(out.len() <= 300, "{} bytes", out.len());
        assert!(
            out.ends_with("[cut at 20 of 25 definitions; pass path to narrow the search]"),
            "{out}"
        );
    }

    /// PR #929 (quorum): the fallback carries the index's kept-from-model
    /// count itself. grep can stop (here: no room at all) before it reaches
    /// those files, and then neither note was given.
    #[test]
    fn the_fallback_says_what_was_kept_even_when_grep_stops_early() {
        let dir = setup_repo();
        let (reg, _) = registry_keeping_src(&dir);
        let reg = reg.with_find_definition(true);
        let args = serde_json::json!({"name": "absent_name"});
        let full = find(&reg, args.clone(), 50_000);
        let note =
            "[2 file(s) kept from the model by the repository's review config were not searched]";
        assert_eq!(full.matches(note).count(), 1, "{full}");
        // A budget with no room for grep once the notice is written.
        let head = full.find("not definitions:\n").unwrap() + "not definitions:\n".len();
        let tight = find(&reg, args, head);
        assert_eq!(tight.matches(note).count(), 1, "{tight}");
    }

    #[test]
    fn find_definition_does_not_search_a_file_kept_from_the_model() {
        let dir = setup_repo();
        std::fs::write(
            dir.path().join("src/auth.py"),
            "def login():\n    return SECRET\n",
        )
        .unwrap();
        let (reg, exclusions) = registry_keeping_src(&dir);
        let reg = reg.with_find_definition(true);
        let out = find(&reg, serde_json::json!({"name": "login"}), 50_000);
        assert!(!out.contains("SECRET"), "{out}");
        // `src/` holds two files, both kept; the note is given once.
        assert_eq!(
            out.matches("2 file(s) kept from the model").count(),
            1,
            "{out}"
        );
        assert_eq!(exclusions.definition_skipped(), 2);
    }
}
