//! read, write, edit. File edits follow omp's hashline scheme (see `hashline`): `read` tags
//! what it shows, `edit` patches by line number under that tag.

use std::path::Path;

use futures::future::BoxFuture;
use ioti_router::{Content, ToolDef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::hashline::{self, FileText};
use super::media::{self, Media};
use super::{display, parse, resolve, resolve_readable};
use crate::agent::{Tool, ToolCx, ToolOutput};
use ioti_web::fetch::selector::{LineRange, parse_line_ranges, parse_tail_count};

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
            "path": { "type": "string", "description": "File or directory path: relative to the working directory, `~/`, or absolute; optionally followed by a line selector: `:50`, `:50-200`, `:50+150`, `:-60`, `:5-16,960-973`, `:raw`, `:raw:2-4`." }
        },
        "required": ["path"]
    })
}

const READ_DESCRIPTION: &str = "Read a text file as `[PATH#TAG]` plus `LINE:TEXT` rows, list a directory, or read an image, PDF or audio file.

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
- A file `edit` cannot change (not UTF-8, or where it cannot write, such as outside the working directory and the other directories this conversation may write) shows as `[PATH]` with `LINE|TEXT` rows, without a tag.
- A page holds about 10 KB; its closing notice names the selector that continues. Lines over 512 chars are cut with `…`; read them with :raw before editing them.
- Markdown read bare that exceeds a page: the text before the first heading, then a heading outline (`## Title :325-557 12.3KB`; not file lines, not edit anchors). Read a section by its range; :1- or :raw for the whole file.
- Directory: one entry per line, `/` marks a subdirectory.
- Image (PNG, JPEG, GIF, WebP): a line with its type, size and pixels, then the image inline, resized to fit.
- PDF: its text as `[PATH]` with `LINE|TEXT` rows; page through it with the line selectors.
- Audio (WAV, MP3, FLAC, Ogg, AAC, M4A, AIFF, ...): a line with its format, length, sample rate, channels and size, then the audio itself when this model accepts audio.";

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
    if resolve_readable(cx, raw).exists() {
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
    /// The first selected line the page had no room for.
    cut_at: Option<usize>,
}

/// Render the selected lines of `lines` (the whole file). `shown` is the path the notices
/// name for the next call. `Err` is a selector that selects nothing.
fn render_page(
    lines: &[&str],
    selection: &Selection,
    raw: bool,
    shown: &str,
    budget: usize,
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
            if first_shown.is_some() && (rows.len() >= MAX_LINES || bytes + row.len() > budget) {
                cut_at = Some(number);
                break 'spans;
            }
            if row.len() > budget {
                // A single line larger than a page: show its head and say so.
                let mut head = budget;
                while !row.is_char_boundary(head) {
                    head -= 1;
                }
                rows.push(row[..head].to_owned());
                notices.push(format!(
                    "[Line {number} is {}, exceeds {} limit; only its first {} are shown. It cannot be displayed in full, so change it with `bash` or `write`, not `edit`.]",
                    format_bytes(line.len()),
                    format_bytes(budget),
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
        cut_at,
    })
}

/// Markdown flavors whose bare reads become an outline when they do not fit one page.
fn is_markdown(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["md", "markdown", "mdown", "mkd", "mkdn", "mdwn", "mdx"]
            .iter()
            .any(|m| e.eq_ignore_ascii_case(m))
    })
}

/// One ATX heading: its 1-based line, level (number of `#`) and text.
#[derive(Debug, PartialEq, Eq)]
struct Heading {
    line: usize,
    level: usize,
    text: String,
}

/// The opening fence of a fenced code block: its character and run length.
fn fence_open(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start();
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let run = t.chars().take_while(|x| *x == c).count();
    // A backtick fence's info string has no backticks (CommonMark), so "```x```" is inline code.
    (run >= 3 && !(c == '`' && t[run..].contains('`'))).then_some((c, run))
}

/// ATX headings outside fenced code blocks and front matter.
// ponytail: no setext (`===`/`---` underlined) headings and no HTML-comment skipping; the
// docs here use ATX headings only.
fn markdown_headings(lines: &[&str]) -> Vec<Heading> {
    let mut start = 0;
    if lines.first().is_some_and(|l| l.trim_end() == "---")
        && let Some(end) = lines[1..]
            .iter()
            .position(|l| matches!(l.trim_end(), "---" | "..."))
    {
        start = end + 2;
    }
    let mut fence: Option<(char, usize)> = None;
    let mut headings = Vec::new();
    for (index, line) in lines.iter().enumerate().skip(start) {
        if let Some((c, run)) = fence {
            let t = line.trim();
            if t.len() >= run && t.chars().all(|x| x == c) {
                fence = None;
            }
            continue;
        }
        if let Some(open) = fence_open(line) {
            fence = Some(open);
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let t = &line[indent..];
        let level = t.chars().take_while(|c| *c == '#').count();
        if indent > 3 || !(1..=6).contains(&level) {
            continue;
        }
        let rest = &t[level..];
        if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
            continue;
        }
        // Drop the optional closing sequence: trailing `#`s after a space.
        let mut text = rest.trim();
        let stripped = text.trim_end_matches('#');
        if stripped.is_empty() || stripped.ends_with([' ', '\t']) {
            text = stripped.trim_end();
        }
        headings.push(Heading {
            line: index + 1,
            level,
            text: text.to_owned(),
        });
    }
    headings
}

/// Longest heading text an outline row shows.
const OUTLINE_TEXT_CHARS: usize = 200;

/// The outline of a Markdown file too large for one page: the preamble before the first
/// heading as ordinary `LINE:TEXT` rows, then one row per heading. Heading rows start with
/// `#`, never with a line number, so they are not edit anchors and their lines stay unseen.
/// `None` when the file has no headings.
fn markdown_outline(lines: &[&str], shown: &str) -> Option<Page> {
    let headings = markdown_headings(lines);
    let first = headings.first()?.line;
    let total = lines.len();
    // offsets[i]: bytes of lines 1..=i, newlines included.
    let mut offsets = Vec::with_capacity(total + 1);
    offsets.push(0);
    for line in lines {
        offsets.push(offsets.last().unwrap() + line.len() + 1);
    }
    // A section runs to the line before the next heading of the same or a higher level.
    let ends: Vec<usize> = headings
        .iter()
        .enumerate()
        .map(|(i, h)| {
            headings[i + 1..]
                .iter()
                .find(|n| n.level <= h.level)
                .map_or(total, |n| n.line - 1)
        })
        .collect();
    let rows_at = |depth: usize| -> Vec<String> {
        headings
            .iter()
            .zip(&ends)
            .filter(|(h, _)| h.level <= depth)
            .map(|(h, &end)| {
                let mut text: String = h.text.chars().take(OUTLINE_TEXT_CHARS).collect();
                if text.len() < h.text.len() {
                    text.push('…');
                }
                format!(
                    "{} {text} :{}-{end} {}",
                    "#".repeat(h.level),
                    h.line,
                    format_bytes(offsets[end] - offsets[h.line - 1])
                )
            })
            .collect()
    };
    let size = |rows: &[String]| rows.iter().map(|r| r.len() + 1).sum::<usize>();
    // The preamble keeps up to a quarter page; the outline gets the rest and the preamble then
    // takes whatever the outline left, so the whole reply stays one page.
    let preamble_full: usize = (1..first)
        .map(|n| n.to_string().len() + 2 + lines[n - 1].len())
        .sum();
    let outline_budget = MAX_BYTES - preamble_full.min(MAX_BYTES / 4);
    // Deepest heading level whose outline fits; failing that, the shallowest level, cut.
    let max_level = headings.iter().map(|h| h.level).max().unwrap_or(1);
    let min_level = headings.iter().map(|h| h.level).min().unwrap_or(1);
    let depth = (min_level..=max_level)
        .rev()
        .find(|&d| size(&rows_at(d)) <= outline_budget)
        .unwrap_or(min_level);
    let mut outline = rows_at(depth);
    let listed: Vec<&Heading> = headings.iter().filter(|h| h.level <= depth).collect();
    let mut notices = Vec::new();
    let mut used = 0;
    if let Some(keep) = outline.iter().position(|r| {
        used += r.len() + 1;
        used > outline_budget
    }) {
        outline.truncate(keep);
        let next = listed[keep].line;
        notices.push(format!(
            "[Outline cut: {keep} of {} headings shown. Read {shown}:{next}- from the next one, or list the rest with `grep` (pattern `^#`, path {shown})]",
            listed.len()
        ));
    } else if depth < max_level {
        notices.push(format!(
            "[{} headings deeper than {} omitted to fit the page; read a section's range to see them]",
            headings.len() - listed.len(),
            "#".repeat(depth)
        ));
    }
    let outline_bytes = size(&outline);
    let mut rows = Vec::new();
    let mut seen = Vec::new();
    if first > 1 {
        let preamble = render_page(
            &lines[..first - 1],
            &Selection::All,
            false,
            shown,
            MAX_BYTES - outline_bytes,
        )
        .ok()?;
        rows = preamble.rows;
        seen = preamble.seen;
        // The page's own continue notice counts lines of the preamble, not of the file.
        for notice in preamble.notices {
            if !notice.starts_with("[Showing lines") {
                notices.insert(0, notice);
            }
        }
        if let Some(next) = preamble.cut_at {
            notices.insert(
                0,
                format!("[Preamble cut; the rest is {shown}:{next}-{}]", first - 1),
            );
        }
        rows.push(String::new());
    }
    rows.push(format!(
        "[Outline of {total} lines ({}): heading, line range, size. Heading rows are not file lines; read a range before editing it]",
        format_bytes(offsets[total])
    ));
    rows.extend(outline);
    // A section that stops before the end of the file makes the better example.
    let example = headings
        .iter()
        .zip(&ends)
        .find(|(_, end)| **end < total)
        .map_or((first, ends[0]), |(h, end)| (h.line, *end));
    notices.push(format!(
        "[Read a section by its range ({shown}:{}-{}); the whole file with {shown}:1- (paged) or {shown}:raw]",
        example.0, example.1
    ));
    Some(Page {
        rows,
        seen,
        notices,
        cut_at: None,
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
            let path = resolve_readable(cx, &shown);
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
            let shown_path = display(cx, &path);
            // A PDF's text stands in for the file; `edit` cannot change it, so it gets no tag.
            let mut pdf = None;
            match media::sniff(&bytes, &path) {
                Some(Media::Image(mime)) => return media::image(bytes, mime, &shown_path).await,
                Some(Media::Audio(info)) => {
                    return media::audio_output(&bytes, &info, &shown_path, cx.model.as_ref());
                }
                Some(Media::Pdf) => match media::pdf_text(&bytes, &shown_path, &cx.cancel).await {
                    Ok(text) => pdf = Some(text),
                    // A text file that merely starts like a PDF reads as text.
                    Err(e) if !media::looks_like_text(&bytes) => return e,
                    Err(_) => {}
                },
                None => {}
            }
            if pdf.is_none() && bytes[..bytes.len().min(8192)].contains(&0) {
                return ToolOutput::error(format!(
                    "`{shown}` is a binary file; inspect it with `bash` (e.g. `file`, `xxd | head`)."
                ));
            }
            // Not UTF-8: show it lossily, without a tag, because `edit` refuses it.
            let (file, invalid_at) = match (&pdf, FileText::decode(&bytes)) {
                (Some(text), _) => (FileText::new(text), None),
                (None, Ok(file)) => (file, None),
                (None, Err(valid_up_to)) => (
                    FileText::new(&String::from_utf8_lossy(&bytes)),
                    Some(valid_up_to),
                ),
            };
            let text = file.text.as_str();
            let mut lines: Vec<&str> = text.split('\n').collect();
            if text.is_empty() || text.ends_with('\n') {
                lines.pop();
            }
            let mut page = match render_page(&lines, &selection, raw, &shown_path, MAX_BYTES) {
                Ok(page) => page,
                Err(e) => return ToolOutput::error(e),
            };
            // A bare read of a Markdown file that does not fit one page: its headings instead.
            if page.cut_at.is_some()
                && selection == Selection::All
                && !raw
                && is_markdown(&path)
                && let Some(outline) = markdown_outline(&lines, &shown_path)
            {
                page = outline;
            }
            if let Some(at) = invalid_at {
                page.notices.push(format!(
                    "[Not valid UTF-8 (first invalid byte at {at}); undecodable bytes are shown as \u{fffd}. `edit` refuses this file: convert it with `bash`, or replace it with `write`.]"
                ));
            }
            let mut out = String::new();
            // A file `edit` refuses (a PDF, not UTF-8, or where it cannot write) gets no tag: `[PATH]` and
            // `LINE|TEXT` rows, as `grep` shows it.
            if pdf.is_none()
                && invalid_at.is_none()
                && resolve(cx, &path.display().to_string()).is_ok()
            {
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
            } else if !raw {
                out.push_str(&format!("[{shown_path}]\n"));
                for row in &mut page.rows {
                    let digits = row.bytes().take_while(u8::is_ascii_digit).count();
                    if digits > 0 && row.as_bytes().get(digits) == Some(&b':') {
                        row.replace_range(digits..=digits, "|");
                    }
                }
            }
            if lines.is_empty() && page.notices.is_empty() {
                page.notices.push(if pdf.is_some() {
                    "[No text could be extracted from this PDF]".into()
                } else {
                    "[Empty file]".into()
                });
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
            let root = ioti_platform::fs::canonicalize(&cx.cwd).unwrap_or_else(|_| cx.cwd.clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    fn cx(dir: &Path) -> ToolCx {
        ToolCx {
            thread_id: 7001,
            cwd: dir.to_path_buf(),
            cancel: CancellationToken::new(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        }
    }

    async fn read(path: &str, cx: &ToolCx) -> String {
        let out = Read.call(json!({ "path": path }), cx).await;
        assert!(!out.is_error, "{}", error_text(out));
        error_text(out)
    }

    /// A Markdown file over one page: a preamble, a fenced block with `#` lines, three levels.
    fn big_markdown() -> String {
        let filler = |n: usize| -> String {
            (0..n)
                .map(|i| format!("Body line {i} with enough words to take some room.\n"))
                .collect()
        };
        format!(
            "Preamble line one.\nPreamble line two.\n\
             # Title\n{}## Alpha\n{}```sh\n# not a heading\n## nor this\n```\n\
             ### Alpha one ###\n{}~~~~\n# still code\n~~~\n# still code too\n~~~~\n\
             ## Beta\n{}",
            filler(2),
            filler(80),
            filler(80),
            filler(80)
        )
    }

    #[test]
    fn headings_skip_code_front_matter_and_non_headings() {
        let text = "---\n# yaml comment\n---\n# One #\n    # indented code\n#nospace\n\
                    ```x```\n## Two\n```\n# code\n````\n### Three\n####### seven\n";
        let lines: Vec<&str> = text.lines().collect();
        let got: Vec<(usize, usize, String)> = markdown_headings(&lines)
            .into_iter()
            .map(|h| (h.line, h.level, h.text))
            .collect();
        assert_eq!(
            got,
            vec![
                (4, 1, "One".into()),
                (8, 2, "Two".into()),
                (12, 3, "Three".into())
            ]
        );
    }

    #[tokio::test]
    async fn small_markdown_reads_in_full() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "intro\n# T\nbody\n## S\nmore\n").unwrap();
        let out = read("a.md", &cx(dir.path())).await;
        let body: Vec<&str> = out.lines().skip(1).collect();
        assert_eq!(body, ["1:intro", "2:# T", "3:body", "4:## S", "5:more"]);
    }

    #[tokio::test]
    async fn large_markdown_reads_as_an_outline() {
        let dir = tempfile::tempdir().unwrap();
        let text = big_markdown();
        std::fs::write(dir.path().join("big.markdown"), &text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let line_of = |s: &str| lines.iter().position(|l| *l == s).unwrap() + 1;
        let (title, alpha, one, beta) = (
            line_of("# Title"),
            line_of("## Alpha"),
            line_of("### Alpha one ###"),
            line_of("## Beta"),
        );
        let cx = cx(dir.path());
        let out = read("big.markdown", &cx).await;
        assert!(out.len() < 12 * 1024, "{}", out.len());
        let rows: Vec<&str> = out.lines().collect();
        assert!(rows[0].starts_with("[big.markdown#"), "{out}");
        assert_eq!(rows[1..3], ["1:Preamble line one.", "2:Preamble line two."]);
        let size = |from: usize, to: usize| {
            format_bytes(lines[from - 1..to].iter().map(|l| l.len() + 1).sum())
        };
        let n = lines.len();
        let outline: Vec<&str> = rows
            .iter()
            .copied()
            .filter(|r| r.starts_with('#'))
            .collect();
        assert_eq!(
            outline,
            [
                format!("# Title :{title}-{n} {}", size(title, n)),
                format!("## Alpha :{alpha}-{} {}", beta - 1, size(alpha, beta - 1)),
                format!("### Alpha one :{one}-{} {}", beta - 1, size(one, beta - 1)),
                format!("## Beta :{beta}-{n} {}", size(beta, n)),
            ]
        );
        assert_eq!(
            rows.last().unwrap(),
            &format!(
                "[Read a section by its range (big.markdown:{alpha}-{}); the whole file with big.markdown:1- (paged) or big.markdown:raw]",
                beta - 1
            )
        );
        // Heading rows are not edit anchors: only the preamble counts as seen.
        let head = rows[0];
        let edit = |line: usize| {
            Edit.call(
                json!({"input": format!("{head}\nPUT {line}.={line}:\n+changed\n")}),
                &cx,
            )
        };
        let out = edit(alpha).await;
        assert!(out.is_error && error_text(out).contains("never displayed"));
        let out = edit(1).await;
        assert!(!out.is_error, "{}", error_text(out));
    }

    #[tokio::test]
    async fn selectors_on_markdown_never_outline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.md"), big_markdown()).unwrap();
        let cx = cx(dir.path());
        for selector in ["big.md:1-", "big.md:3-20", "big.md:-5", "big.md:raw"] {
            let out = read(selector, &cx).await;
            assert!(!out.contains("[Outline of"), "{selector}: {out}");
        }
        let out = read("big.md:1-", &cx).await;
        assert!(out.lines().nth(1) == Some("1:Preamble line one."), "{out}");
        assert!(out.contains("[Showing lines 1-"), "{out}");
    }

    #[tokio::test]
    async fn an_outline_too_large_drops_deep_levels_then_cuts() {
        let dir = tempfile::tempdir().unwrap();
        let cx = cx(dir.path());
        // Many short sections: the level-3 rows do not fit, the level-2 rows do.
        let deep: String = (0..300)
            .map(|i| format!("## Part {i}\n### Detail {i} with a longer name\nText.\n"))
            .collect();
        std::fs::write(dir.path().join("deep.md"), &deep).unwrap();
        let out = read("deep.md", &cx).await;
        assert!(out.len() < 12 * 1024, "{}", out.len());
        assert!(out.contains("\n## Part 299 :"), "{out}");
        assert!(!out.contains("### Detail"), "{out}");
        assert!(
            out.contains("[300 headings deeper than ## omitted to fit the page; read a section's range to see them]"),
            "{out}"
        );
        // Even the top level does not fit: cut, with the way on.
        let wide: String = (0..900)
            .map(|i| format!("# Chapter {i}\nText.\n"))
            .collect();
        std::fs::write(dir.path().join("wide.md"), &wide).unwrap();
        let out = read("wide.md", &cx).await;
        assert!(out.len() < 12 * 1024, "{}", out.len());
        let shown = out.lines().filter(|l| l.starts_with("# Chapter")).count();
        assert!(shown > 100 && shown < 900, "{shown}");
        let next = 2 * shown + 1;
        assert!(
            out.contains(&format!(
                "[Outline cut: {shown} of 900 headings shown. Read wide.md:{next}- from the next one, or list the rest with `grep` (pattern `^#`, path wide.md)]"
            )),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_long_preamble_is_cut_and_headingless_markdown_pages() {
        let dir = tempfile::tempdir().unwrap();
        let cx = cx(dir.path());
        let prose: String = (0..400)
            .map(|i| format!("Prose line {i} goes on.\n"))
            .collect();
        std::fs::write(
            dir.path().join("long.md"),
            format!("{prose}# Late\nText.\n"),
        )
        .unwrap();
        let out = read("long.md", &cx).await;
        assert!(out.len() < 12 * 1024, "{}", out.len());
        let shown = out.lines().filter(|l| l.contains(":Prose line ")).count();
        assert!(shown > 10 && shown < 400, "{shown}");
        assert!(
            out.contains(&format!(
                "[Preamble cut; the rest is long.md:{}-400]",
                shown + 1
            )),
            "{out}"
        );
        assert!(out.contains("\n# Late :401-402 13B"), "{out}");

        std::fs::write(dir.path().join("flat.md"), &prose).unwrap();
        let out = read("flat.md", &cx).await;
        assert!(!out.contains("[Outline of"), "{out}");
        assert!(out.contains("[Showing lines 1-"), "{out}");
    }
}
