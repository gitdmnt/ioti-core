//! read, write, edit. File edits follow omp's hashline scheme (see `hashline`): `read` tags
//! what it shows, `edit` patches by line number under that tag.

use std::path::Path;

use futures::future::BoxFuture;
use router::{Content, ToolDef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::hashline::{self, FileText};
use super::{display, parse, resolve, resolve_readable};
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::web::fetch::selector::{LineRange, parse_line_ranges, parse_tail_count};

/// Line budget of one `read` page.
const MAX_LINES: usize = 2_000;
/// Byte budget of the rows of one `read` page. With the header and the notice a page stays
/// under the agent loop's spill threshold (12 KiB), so the lines recorded as seen are exactly
/// the ones the model received.
const MAX_BYTES: usize = 10 * 1024;
/// Context a single non-raw range shows around itself (omp).
const RANGE_LEADING_CONTEXT_LINES: usize = 1;
const RANGE_TRAILING_CONTEXT_LINES: usize = 3;

fn error_text(out: ToolOutput) -> String {
    out.content
        .into_iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text),
            _ => None,
        })
        .collect()
}

pub struct Read;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    // Not in the schema: accepted so a model that still passes them gets the page it meant.
    offset: Option<usize>,
    limit: Option<usize>,
}

fn read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "File or directory path, relative to the working directory, optionally followed by a line selector: `:50`, `:50-200`, `:50+150`, `:-60`, `:5-16,960-973`, `:raw`, `:raw:2-4`." }
        },
        "required": ["path"]
    })
}

const READ_DESCRIPTION: &str = "Read a text file as `[PATH#TAG]` plus `LINE:TEXT` rows, or list a directory.

Put line ranges in `path`, never a separate range/offset/limit parameter:
- `{\"path\":\"notes.txt:450-455\"}` reads lines 450-455; `{\"path\":\"notes.txt:-5\"}` reads the last 5.
- Include the selector on every ranged call; repeating a bare path does not advance through the file.

Path suffixes:
- :50 or :50- starts at line 50; :50-200 inclusive; :50+150 counts lines; :-60 last 60.
- Commas join ranges (:5-16,960-973) or individual lines (:19,59).
- A single non-raw range also shows 1 line before and 3 after (:50-80 shows 49-83).
- :raw verbatim without anchors/prefixes; combine :2-4:raw or :raw:2-4 for exactly those lines.
- Beside :raw a bare number is that one line (:17:raw), :17-:raw runs on.

Output:
- Selected file: `[foo.ts#1A2B]` snapshot+lines. Copy `[FILENAME#TAG]` for anchored edits; NEVER invent tag.
- A page holds about 10 KB; its closing notice names the selector that continues. Lines over 512 chars are cut with `…`; read them with :raw before editing them.
- Directory: one entry per line, `/` marks a subdirectory.";

/// What part of the file to show.
#[derive(Debug, PartialEq, Eq)]
enum Selection {
    All,
    Lines(Vec<LineRange>),
    Tail(usize),
}

/// Split `raw` into the path and its trailing selector. A path that exists as written wins,
/// so file names containing `:` stay readable.
fn split_selector(cx: &ToolCx, raw: &str) -> Result<(String, Selection, bool), String> {
    if resolve_readable(cx, raw).is_ok_and(|p| p.exists()) {
        return Ok((raw.to_owned(), Selection::All, false));
    }
    let selector_shaped = |token: &str| {
        token.eq_ignore_ascii_case("raw")
            || !matches!(parse_tail_count(token), Ok(None))
            || !matches!(parse_line_ranges(token, false), Ok(None))
    };
    let mut path = raw;
    let mut tokens: Vec<&str> = Vec::new();
    while tokens.len() < 2
        && let Some((head, tail)) = path.rsplit_once(':')
        && !head.is_empty()
        && selector_shaped(tail)
    {
        tokens.push(tail);
        path = head;
    }
    let is_raw = tokens.iter().any(|t| t.eq_ignore_ascii_case("raw"));
    let mut selection = Selection::All;
    for token in tokens.iter().filter(|t| !t.eq_ignore_ascii_case("raw")) {
        if selection != Selection::All {
            return Err(format!(
                "Invalid selector on `{raw}`: use one line selector (`:N`, `:N-M`, `:N+K`, `:-N`, or a comma list), optionally with `:raw`."
            ));
        }
        selection = if let Some(count) = parse_tail_count(token)? {
            Selection::Tail(count)
        } else if let Some(ranges) = parse_line_ranges(token, is_raw)? {
            Selection::Lines(ranges)
        } else {
            Selection::All
        };
    }
    Ok((path.to_owned(), selection, is_raw))
}

fn format_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n}B")
    } else {
        format!("{:.1}KB", n as f64 / 1024.0)
    }
}

/// One rendered page of a file.
struct Page {
    rows: Vec<String>,
    /// Lines shown in full (not column-cut).
    seen: Vec<u32>,
    notices: Vec<String>,
}

/// Render the selected lines of `lines` (the whole file). `shown` is the path the notices
/// name for the next call. `Err` is a selector that selects nothing.
fn render_page(
    lines: &[&str],
    selection: &Selection,
    raw: bool,
    shown: &str,
) -> Result<Page, String> {
    let total = lines.len();
    let beyond = |line: usize| {
        let suggestion = if total == 0 {
            "The file is empty.".to_owned()
        } else {
            format!("Use :1 to read from the start, or :{total} to read the last line.")
        };
        format!("Line {line} is beyond end of file ({total} lines total). {suggestion}")
    };
    let mut notices = Vec::new();
    // Inclusive 1-based spans, and whether the caller bounded the end of a single span.
    let mut bounded = false;
    let spans: Vec<(usize, usize)> = match selection {
        Selection::All => vec![(1, total)],
        Selection::Tail(count) => vec![(total.saturating_sub(*count) + 1, total)],
        Selection::Lines(ranges) if ranges.len() == 1 => {
            let range = ranges[0];
            if range.start_line > total {
                return Err(beyond(range.start_line));
            }
            bounded = range.end_line.is_some();
            let end = range.end_line.unwrap_or(total).min(total);
            if raw {
                vec![(range.start_line, end)]
            } else {
                let lead = if range.start_line > 1 {
                    RANGE_LEADING_CONTEXT_LINES
                } else {
                    0
                };
                let trail = if bounded {
                    RANGE_TRAILING_CONTEXT_LINES
                } else {
                    0
                };
                vec![(range.start_line - lead, (end + trail).min(total))]
            }
        }
        Selection::Lines(ranges) => {
            let mut spans = Vec::new();
            for range in ranges {
                if range.start_line > total {
                    let bound = match range.end_line {
                        Some(end) => format!("{}-{end}", range.start_line),
                        None => range.start_line.to_string(),
                    };
                    notices.push(format!(
                        "[Range {bound} is beyond end of file ({total} lines total); skipped]"
                    ));
                    continue;
                }
                spans.push((range.start_line, range.end_line.unwrap_or(total).min(total)));
            }
            spans
        }
    };
    let single = spans.len() == 1;
    let mut rows: Vec<String> = Vec::new();
    let mut seen = Vec::new();
    let mut bytes = 0;
    let mut first_shown = None;
    let mut last_shown = 0;
    let mut cut_at = None;
    'spans: for (index, &(start, end)) in spans.iter().enumerate() {
        if index > 0 && !raw && !rows.is_empty() {
            rows.push("…".into());
        }
        for number in start..=end {
            let line = lines[number - 1];
            let cut = !raw && line.chars().count() > hashline::MAX_COLUMNS;
            let text = if cut {
                let head: String = line.chars().take(hashline::MAX_COLUMNS).collect();
                format!("{head}…")
            } else {
                line.to_owned()
            };
            let row = if !raw {
                format!("{number}:{text}")
            } else {
                text
            };
            if first_shown.is_some() && (rows.len() >= MAX_LINES || bytes + row.len() > MAX_BYTES) {
                cut_at = Some(number);
                break 'spans;
            }
            if row.len() > MAX_BYTES {
                // A single line larger than a page: show its head and say so.
                let mut head = MAX_BYTES;
                while !row.is_char_boundary(head) {
                    head -= 1;
                }
                rows.push(row[..head].to_owned());
                notices.push(format!(
                    "[Line {number} is {}, exceeds {} limit; only its first {} are shown. It cannot be displayed in full, so change it with `bash` or `write`, not `edit`.]",
                    format_bytes(line.len()),
                    format_bytes(MAX_BYTES),
                    format_bytes(head)
                ));
                first_shown.get_or_insert(number);
                last_shown = number;
                if number < spans[spans.len() - 1].1 {
                    cut_at = Some(number + 1);
                }
                break 'spans;
            }
            bytes += row.len() + 1;
            rows.push(row);
            if !cut {
                seen.push(number as u32);
            }
            first_shown.get_or_insert(number);
            last_shown = number;
        }
    }
    if let (Some(next), Some(first)) = (cut_at, first_shown) {
        notices.push(format!(
            "[Showing lines {first}-{last_shown} of {total}. Use {shown}:{next} to continue]"
        ));
    } else if single && bounded && !raw && last_shown < total {
        notices.push(format!(
            "[{} more lines in file. Use {shown}:{} to continue]",
            total - last_shown,
            last_shown + 1
        ));
    }
    Ok(Page {
        rows,
        seen,
        notices,
    })
}

fn list_directory(path: &Path, shown: &str) -> ToolOutput {
    let mut entries: Vec<String> = match std::fs::read_dir(path) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.path().is_dir() {
                    format!("{name}/")
                } else {
                    name
                }
            })
            .collect(),
        Err(e) => return ToolOutput::error(format!("Cannot list `{shown}`: {e}.")),
    };
    entries.sort();
    ToolOutput::text(if entries.is_empty() {
        "(empty directory)".into()
    } else {
        entries.join("\n")
    })
}

impl Tool for Read {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "read".into(),
            description: READ_DESCRIPTION.into(),
            parameters: read_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ReadArgs = match parse("read", args, &read_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let (shown, mut selection, raw) = match split_selector(cx, &a.path) {
                Ok(split) => split,
                Err(e) => return ToolOutput::error(e),
            };
            if selection == Selection::All && (a.offset.is_some() || a.limit.is_some()) {
                let start = a.offset.unwrap_or(1).max(1);
                selection = Selection::Lines(vec![LineRange {
                    start_line: start,
                    end_line: a.limit.map(|l| start.saturating_add(l.max(1) - 1)),
                }]);
            }
            let path = match resolve_readable(cx, &shown) {
                Ok(p) => p,
                Err(e) => return e,
            };
            if path.is_dir() {
                return list_directory(&path, &shown);
            }
            let bytes = match tokio::fs::read(&path).await {
                Ok(b) => b,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Cannot read `{shown}`: {e}. Check the path with `glob` (e.g. pattern \"**/{}\").",
                        path.file_name()
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_default()
                    ));
                }
            };
            if bytes[..bytes.len().min(8192)].contains(&0) {
                return ToolOutput::error(format!(
                    "`{shown}` is a binary file; inspect it with `bash` (e.g. `file`, `xxd | head`)."
                ));
            }
            // Not UTF-8: show it lossily, without a tag, because `edit` refuses it.
            let (file, invalid_at) = match FileText::decode(&bytes) {
                Ok(file) => (file, None),
                Err(valid_up_to) => (
                    FileText::new(&String::from_utf8_lossy(&bytes)),
                    Some(valid_up_to),
                ),
            };
            let text = file.text.as_str();
            let mut lines: Vec<&str> = text.split('\n').collect();
            if text.is_empty() || text.ends_with('\n') {
                lines.pop();
            }
            let shown_path = display(cx, &path);
            let mut page = match render_page(&lines, &selection, raw, &shown_path) {
                Ok(page) => page,
                Err(e) => return ToolOutput::error(e),
            };
            if let Some(at) = invalid_at {
                page.notices.push(format!(
                    "[Not valid UTF-8 (first invalid byte at {at}); undecodable bytes are shown as \u{fffd}. `edit` refuses this file: convert it with `bash`, or replace it with `write`.]"
                ));
            }
            let mut out = String::new();
            if invalid_at.is_none() {
                // An empty set would mean "unrestricted": 0 marks "restricted, nothing shown".
                let seen = if page.seen.is_empty() && !lines.is_empty() {
                    vec![0]
                } else {
                    page.seen
                };
                let tag = hashline::for_thread(cx.thread_id).record(&path, text, Some(&seen));
                if !raw {
                    out.push_str(&hashline::format_header(&shown_path, &tag));
                    out.push('\n');
                }
            }
            if lines.is_empty() && page.notices.is_empty() {
                page.notices.push("[Empty file]".into());
            }
            out.push_str(&page.rows.join("\n"));
            if !page.notices.is_empty() {
                if !page.rows.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&page.notices.join("\n"));
            }
            ToolOutput::text(out)
        })
    }
}

pub struct Write;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

fn write_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "File path, relative to the working directory. Parent directories are created." },
            "content": { "type": "string", "description": "The complete new file content." }
        },
        "required": ["path", "content"]
    })
}

impl Tool for Write {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "write".into(),
            description: "SHOULD `edit` existing files; `write` for required new files or whole-file replacement. NEVER create docs or emojis unless requested. The reply carries the new `[PATH#TAG]` header for follow-up edits.".into(),
            parameters: write_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: WriteArgs = match parse("write", args, &write_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let path = match resolve(cx, &a.path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            if path.is_dir() {
                return ToolOutput::error(format!(
                    "`{}` is a directory; pass a file path inside it.",
                    a.path
                ));
            }
            if let Some(parent) = path.parent()
                && let Err(e) = tokio::fs::create_dir_all(parent).await
            {
                return ToolOutput::error(format!(
                    "Cannot create the parent directory of `{}`: {e}.",
                    a.path
                ));
            }
            // Under the same per-file lock as `edit`, so an edit's final check and its write
            // are never split by this write.
            let written = {
                let _lock = hashline::lock_files([path.clone()]);
                std::fs::write(&path, &a.content)
            };
            if let Err(e) = written {
                return ToolOutput::error(format!("Cannot write `{}`: {e}.", a.path));
            }
            let shown = display(cx, &path);
            let bytes = a.content.len();
            // The model wrote every line, so the snapshot is unrestricted (no seen-lines set).
            let text = FileText::new(&a.content).text;
            let tag = hashline::for_thread(cx.thread_id).record(&path, &text, None);
            ToolOutput::text(format!(
                "{}\nSuccessfully wrote {bytes} bytes to {shown}",
                hashline::format_header(&shown, &tag)
            ))
        })
    }
}

pub struct Edit;

#[derive(Deserialize)]
struct EditArgs {
    input: String,
}

fn edit_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "input": { "type": "string", "description": "The hashline patch: one `[PATH#TAG]` header per file, each followed by its ops." }
        },
        "required": ["input"]
    })
}

impl Tool for Edit {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "edit".into(),
            description: hashline::DESCRIPTION.into(),
            parameters: edit_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: EditArgs = match parse("edit", args, &edit_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let root = cx.cwd.canonicalize().unwrap_or_else(|_| cx.cwd.clone());
            let fs = hashline::Fs {
                cwd: &root,
                resolve: &|path| resolve(cx, path).map_err(error_text),
            };
            match hashline::edit(&a.input, &fs, &hashline::for_thread(cx.thread_id)) {
                Ok(text) => ToolOutput::text(text),
                Err(text) => ToolOutput::error(text),
            }
        })
    }
}
