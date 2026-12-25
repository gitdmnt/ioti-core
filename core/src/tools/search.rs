//! grep, glob. Both walk with `ignore` (respects .gitignore, skips hidden files).

use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use globset::{Glob as GlobPattern, GlobMatcher};
use ignore::WalkBuilder;
use ioti_router::ToolDef;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::hashline::{self, FileText};
use super::{display, parse, resolve, resolve_readable, slashed};
use crate::agent::{Tool, ToolCx, ToolOutput};

const MAX_MATCHES: usize = 200;
/// Per-file match caps (omp 18.22 `MULTI_FILE_PER_FILE_MATCHES`, `SINGLE_FILE_MATCHES`): a
/// directory search keeps the first 10 hits of each file so one hot file cannot fill the
/// reply; a single file has no other files to make room for and keeps 50.
const MULTI_FILE_PER_FILE_MATCHES: usize = 10;
const SINGLE_FILE_MATCHES: usize = 50;
const MAX_FILES: usize = 500;

fn walk(root: &Path) -> impl Iterator<Item = PathBuf> {
    WalkBuilder::new(root)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .build()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
}

/// The path a `glob` pattern is matched against: `path` relative to the working directory, or, when the search
/// root is outside it, relative to that root (its directory when it is a file).
fn pattern_path(cx: &ToolCx, root: &Path, path: &Path) -> String {
    let shown = display(cx, path);
    if !Path::new(&shown).is_absolute() {
        return shown;
    }
    let base = if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    path.strip_prefix(base).map(slashed).unwrap_or(shown)
}

fn matcher(pattern: &str) -> Result<GlobMatcher, ToolOutput> {
    GlobPattern::new(pattern)
        .map(|g| g.compile_matcher())
        .map_err(|e| {
            ToolOutput::error(format!(
                "Invalid glob `{pattern}`: {e}. Use patterns like `**/*.rs` or `src/*.{{ts,tsx}}`."
            ))
        })
}

/// Grep, ported in its output from omp 18.22 (`tools/grep.ts`): every file with a hit is a
/// section headed `[PATH#TAG]`, where the tag is the whole file's snapshot tag (as `read`
/// gives it), and its rows are `*LINE:TEXT` (hit) or ` LINE:TEXT` (context). The rows shown are
/// recorded as seen, so `edit` can patch them under that header without a `read` first.
/// omp's context defaults are 0 lines before and after; the fields set them (tests).
#[derive(Default)]
pub struct Grep {
    pub context_before: usize,
    pub context_after: usize,
}

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
}

fn grep_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": { "type": "string", "description": "Regular expression (Rust regex syntax), matched per line." },
            "path": { "type": "string", "description": "File or directory to search: relative to the working directory, `~/`, or absolute. Default: the working directory." },
            "glob": { "type": "string", "description": "Only search files whose relative path matches (relative to `path` when it is outside the working directory), e.g. `**/*.rs`." },
            "ignore_case": { "type": "boolean", "description": "Case-insensitive match. Default false." }
        },
        "required": ["pattern"]
    })
}

/// Byte budget of the rows of one `grep` reply. Like a `read` page, the reply stays under the
/// agent loop's spill threshold (12 KiB), so the rows recorded as seen are exactly the ones
/// the model received (omp records only the rows its byte cap kept).
const MAX_BYTES: usize = 10 * 1024;

/// One file's hits: its rows in line order, `None` between rows that are not adjacent.
struct Section {
    header: String,
    rows: Vec<Option<Row>>,
}

struct Row {
    line: u32,
    text: String,
    /// Cut at `MAX_COLUMNS`: shown, but not seen in full.
    cut: bool,
}

/// Rows to show for `hits` (0-based line indices, ascending) with context around each.
fn rows_for(
    lines: &[&str],
    hits: &[usize],
    before: usize,
    after: usize,
    tagged: bool,
) -> Vec<Option<Row>> {
    let mut rows = Vec::new();
    let mut next = 0; // first line index not yet emitted
    for (n, &hit) in hits.iter().enumerate() {
        let start = hit.saturating_sub(before).max(next);
        let end = (hit + after).min(lines.len() - 1);
        if start > end {
            continue; // already shown as context of an earlier hit
        }
        if start > next && !rows.is_empty() {
            rows.push(None);
        }
        for (index, &line) in lines.iter().enumerate().take(end + 1).skip(start) {
            let is_hit = hits[n..].binary_search(&index).is_ok();
            let cut = line.chars().count() > hashline::MAX_COLUMNS;
            let text = if cut {
                let head: String = line.chars().take(hashline::MAX_COLUMNS).collect();
                format!("{head}…")
            } else {
                line.to_owned()
            };
            let marker = if is_hit { '*' } else { ' ' };
            let sep = if tagged { ':' } else { '|' };
            rows.push(Some(Row {
                line: index as u32 + 1,
                text: format!("{marker}{}{sep}{text}", index + 1),
                cut,
            }));
            next = index + 1;
        }
    }
    rows
}

impl Section {
    fn row_text(row: &Option<Row>) -> &str {
        row.as_ref().map_or("...", |r| r.text.as_str())
    }
}

/// Where the byte budget stopped the output.
enum Cut {
    /// Before a section: the files from there on are not shown.
    BeforeFile,
    /// Inside the section with this header.
    Inside(String),
}

#[derive(Default)]
struct GrepOutput {
    body: String,
    bytes: usize,
    matches: usize,
    stopped_at_matches: bool,
    cut: Option<Cut>,
    untagged: bool,
    /// Files whose hits past the per-file cap were dropped and whose section was shown whole.
    capped: Vec<String>,
}

impl GrepOutput {
    /// Append as much of `section` as fits the byte budget (the header with at least one row,
    /// whole rows only). Returns the lines kept as seen, or `None` when nothing fit.
    fn push(&mut self, section: &Section) -> Option<Vec<u32>> {
        let sep = if self.body.is_empty() { 0 } else { 2 };
        let first = section
            .rows
            .first()
            .map_or(0, |r| Section::row_text(r).len() + 1);
        if self.bytes + sep + section.header.len() + 1 + first > MAX_BYTES {
            self.cut = Some(Cut::BeforeFile);
            return None;
        }
        if sep > 0 {
            self.body.push_str("\n\n");
        }
        self.body.push_str(&section.header);
        self.bytes += sep + section.header.len() + 1;
        let mut seen = Vec::new();
        for row in &section.rows {
            let text = Section::row_text(row);
            if self.bytes + text.len() + 1 > MAX_BYTES {
                self.cut = Some(Cut::Inside(section.header.clone()));
                break;
            }
            self.body.push('\n');
            self.body.push_str(text);
            self.bytes += text.len() + 1;
            if let Some(row) = row
                && !row.cut
            {
                seen.push(row.line);
            }
        }
        Some(seen)
    }
}

impl Tool for Grep {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "grep".into(),
            description: format!(
                "Search file contents with a regex (Rust syntax), matched per line. Respects .gitignore and skips hidden and binary files.

Output: one section per file, `[PATH#TAG]` then `*LINE:TEXT` per matching line (` LINE:TEXT` for context, `...` between separated rows). The tag is the file's `read` snapshot tag: `edit` can patch the shown lines directly under that `[PATH#TAG]`, no `read` needed first. Lines not shown (behind `...` or outside the section) and rows cut with `…` are unseen: `read` them before editing. A file shown as `[PATH]` with `LINE|TEXT` rows (not UTF-8, over 64 MiB, or where `edit` cannot write, such as outside the working directory and the other directories this conversation may write) cannot be edited.
At most {MULTI_FILE_PER_FILE_MATCHES} matches per file when searching a directory ({SINGLE_FILE_MATCHES} when `path` is one file), {MAX_MATCHES} in total and about {} KB of rows per call.",
                MAX_BYTES / 1024
            ),
            parameters: grep_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: GrepArgs = match parse("grep", args, &grep_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let root = resolve_readable(cx, a.path.as_deref().unwrap_or("."));
            let re = match RegexBuilder::new(&a.pattern)
                .case_insensitive(a.ignore_case)
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Invalid regex: {e}. Escape special characters (e.g. `\\(`) or simplify the pattern."
                    ));
                }
            };
            let filter = match a.glob.as_deref().map(matcher).transpose() {
                Ok(f) => f,
                Err(e) => return e,
            };
            let cx2 = cx.clone();
            let pattern = a.pattern.clone();
            let (before, after) = (self.context_before, self.context_after);
            let per_file = if root.is_file() {
                SINGLE_FILE_MATCHES
            } else {
                MULTI_FILE_PER_FILE_MATCHES
            };
            let job = tokio::task::spawn_blocking(move || {
                let store = hashline::for_thread(cx2.thread_id);
                let mut out = GrepOutput::default();
                for path in walk(&root) {
                    if filter
                        .as_ref()
                        .is_some_and(|f| !f.is_match(pattern_path(&cx2, &root, &path)))
                    {
                        continue;
                    }
                    let rel = display(&cx2, &path);
                    let Ok(bytes) = std::fs::read(&path) else {
                        continue;
                    };
                    if bytes[..bytes.len().min(8192)].contains(&0) {
                        continue;
                    }
                    // Lines as `read` numbers them: BOM stripped, CR/CRLF normalized to LF.
                    let decoded = FileText::decode(&bytes).ok();
                    let utf8 = decoded.is_some();
                    let file =
                        decoded.unwrap_or_else(|| FileText::new(&String::from_utf8_lossy(&bytes)));
                    let text = file.text.as_str();
                    let mut lines: Vec<&str> = text.split('\n').collect();
                    if text.is_empty() || text.ends_with('\n') {
                        lines.pop();
                    }
                    let mut hits = Vec::new();
                    let mut capped = false;
                    for (index, line) in lines.iter().enumerate() {
                        if re.is_match(line) {
                            if hits.len() == per_file {
                                capped = true;
                                break;
                            }
                            hits.push(index);
                            if out.matches + hits.len() >= MAX_MATCHES {
                                out.stopped_at_matches = true;
                                break;
                            }
                        }
                    }
                    if hits.is_empty() {
                        if out.stopped_at_matches {
                            break;
                        }
                        continue;
                    }
                    out.matches += hits.len();
                    // omp tags a file when it is UTF-8 and at most 64 MiB; untagged files
                    // show `LINE|TEXT` rows that `edit` cannot use. Files `edit` may not touch
                    // (outside the working directory and `ToolCx::writable`, spilled outputs included) get no tag either,
                    // like omp's immutable sources.
                    let tag = (utf8
                        && bytes.len() <= hashline::MAX_TAGGED_FILE_BYTES
                        && resolve(&cx2, &path.display().to_string()).is_ok())
                    .then(|| hashline::file_hash(text));
                    let section = Section {
                        header: match &tag {
                            Some(tag) => hashline::format_header(&rel, tag),
                            None => format!("[{rel}]"),
                        },
                        rows: rows_for(&lines, &hits, before, after, tag.is_some()),
                    };
                    let Some(seen) = out.push(&section) else {
                        break;
                    };
                    match &tag {
                        // An empty set would mean "unrestricted": 0 marks "nothing seen in full".
                        Some(_) => {
                            let seen = if seen.is_empty() { vec![0] } else { seen };
                            store.record(&path, text, Some(&seen));
                        }
                        None => out.untagged = true,
                    }
                    if capped && out.cut.is_none() {
                        out.capped.push(rel);
                    }
                    if out.cut.is_some() || out.stopped_at_matches {
                        break;
                    }
                }
                out
            });
            let out = match job.await {
                Ok(f) => f,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "grep failed: {e}. Try again with a narrower path."
                    ));
                }
            };
            if out.body.is_empty() {
                return ToolOutput::text(format!(
                    "No matches for /{pattern}/. Try a broader pattern, `ignore_case`, or a different path."
                ));
            }
            let mut notices = Vec::new();
            match &out.cut {
                Some(Cut::BeforeFile) => notices.push(format!(
                    "[Output stopped at {} KB; files after the last section are not shown. Narrow the pattern, `path` or `glob`.]",
                    MAX_BYTES / 1024
                )),
                Some(Cut::Inside(header)) => notices.push(format!(
                    "[Output stopped at {} KB inside {header}; its later rows and the files after it are not shown. Narrow the pattern, `path` or `glob`.]",
                    MAX_BYTES / 1024
                )),
                None if out.stopped_at_matches => notices.push(format!(
                    "[Stopped at {MAX_MATCHES} matches. Narrow the pattern, `path` or `glob`.]"
                )),
                None => {}
            }
            if !out.capped.is_empty() {
                notices.push(if per_file == SINGLE_FILE_MATCHES {
                    format!(
                        "[More than {per_file} matches; grep keeps the first {per_file} in a file. Narrow the pattern, or `read` the file for the rest.]"
                    )
                } else {
                    let shown = out.capped.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
                    let rest = out.capped.len().saturating_sub(5);
                    let names = match rest {
                        0 => shown,
                        1 => format!("{shown} and 1 more file"),
                        n => format!("{shown} and {n} more files"),
                    };
                    format!(
                        "[More than {per_file} matches in {names}; grep keeps the first {per_file} per file when searching a directory. Search one file alone for up to {SINGLE_FILE_MATCHES}.]"
                    )
                });
            }
            if out.untagged {
                notices.push(
                    "[Sections headed `[PATH]` without a tag (`LINE|TEXT` rows) cannot be edited with `edit`.]"
                        .into(),
                );
            }
            let mut text = out.body;
            if !notices.is_empty() {
                text.push_str("\n\n");
                text.push_str(&notices.join("\n"));
            }
            ToolOutput::text(text)
        })
    }
}

pub struct Glob;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

fn glob_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": { "type": "string", "description": "Glob matched against paths relative to the working directory (relative to `path` when it is outside it), e.g. `**/*.rs`, `src/**/test_*.py`." },
            "path": { "type": "string", "description": "Directory to search: relative to the working directory, `~/`, or absolute. Default: the working directory." }
        },
        "required": ["pattern"]
    })
}

impl Tool for Glob {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "glob".into(),
            description: format!(
                "Find files by path pattern. Returns matching paths relative to the working directory (whole paths outside it), sorted (at most {MAX_FILES}). \
                 Respects .gitignore and skips hidden files."
            ),
            parameters: glob_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: GlobArgs = match parse("glob", args, &glob_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let root = resolve_readable(cx, a.path.as_deref().unwrap_or("."));
            let m = match matcher(&a.pattern) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let cx2 = cx.clone();
            let job = tokio::task::spawn_blocking(move || {
                let mut out: Vec<String> = walk(&root)
                    .filter(|p| m.is_match(pattern_path(&cx2, &root, p)))
                    .map(|p| display(&cx2, &p))
                    .collect();
                out.sort();
                out
            });
            let mut found = match job.await {
                Ok(f) => f,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "glob failed: {e}. Try again with a narrower path."
                    ));
                }
            };
            if found.is_empty() {
                return ToolOutput::text(format!(
                    "No files match `{}`. Try `**/` in front, or a broader pattern.",
                    a.pattern
                ));
            }
            let total = found.len();
            found.truncate(MAX_FILES);
            let mut text = found.join("\n");
            if total > MAX_FILES {
                text.push_str(&format!(
                    "\n[{total} files matched; showing {MAX_FILES}. Narrow the pattern or `path`.]"
                ));
            }
            ToolOutput::text(text)
        })
    }
}
