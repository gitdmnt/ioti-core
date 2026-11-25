//! Paging of URL read output (omp `executeReadUrl`, `truncateHead`, and the in-memory selector
//! display `buildInMemorySelectorResult` the read tool applies to URL bodies).

use super::format_bytes;
use super::selector::{LineRange, ParsedSelector, merge_line_ranges};

/// Byte budget of one displayed page (omp `DEFAULT_MAX_BYTES`).
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
/// Line budget of a selector read (omp `DEFAULT_MAX_LINES`).
pub const DEFAULT_MAX_LINES: usize = 3000;
/// Context lines a single non-raw range shows around itself.
const RANGE_LEADING_CONTEXT_LINES: usize = 1;
const RANGE_TRAILING_CONTEXT_LINES: usize = 3;
const ENTITY_LABEL: &str = "URL output";

#[derive(Debug, Default)]
pub struct Truncation {
    pub content: String,
    pub truncated: bool,
    pub by_bytes: bool,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// Not even the first line fits the byte budget; `content` is empty.
    pub first_line_exceeds_limit: bool,
}

/// Keep whole leading lines within `max_lines` and `max_bytes` (omp `truncateHead`).
pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let total_bytes = content.len();
    let total_lines = content.matches('\n').count() + 1;
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Truncation {
            content: content.to_string(),
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            ..Default::default()
        };
    }
    let mut included = 0usize;
    let mut used = 0usize;
    let mut cut = 0usize;
    let mut by_bytes = false;
    for line in content.split('\n') {
        if included >= max_lines {
            break;
        }
        let sep = usize::from(included > 0);
        if used + sep + line.len() > max_bytes {
            by_bytes = true;
            if included == 0 {
                return Truncation {
                    truncated: true,
                    by_bytes: true,
                    total_lines,
                    total_bytes,
                    first_line_exceeds_limit: true,
                    ..Default::default()
                };
            }
            break;
        }
        used += sep + line.len();
        cut = if included == 0 {
            line.len()
        } else {
            cut + 1 + line.len()
        };
        included += 1;
    }
    Truncation {
        content: content[..cut].to_string(),
        truncated: true,
        by_bytes,
        total_lines,
        total_bytes,
        output_lines: included,
        output_bytes: cut,
        first_line_exceeds_limit: false,
    }
}

/// The longest prefix of `text` within `max_bytes`, cut on a char boundary.
pub fn truncate_head_bytes(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The page a bare URL read returns: the first `max_lines` lines of `output` (header included)
/// within the byte budget. When cut, `write_artifact` saves the full output and the notice
/// cites it so the rest can be paged.
pub fn page_url_output(
    output: &str,
    max_lines: usize,
    write_artifact: impl FnOnce() -> Option<String>,
) -> String {
    let t = truncate_head(output, max_lines, DEFAULT_MAX_BYTES);
    if !t.truncated {
        return output.to_string();
    }
    let artifact = write_artifact()
        .map(|p| format!(". Read {p} for full output"))
        .unwrap_or_default();
    if t.first_line_exceeds_limit {
        // A minified page's first line exceeds the budget: show its head instead.
        let preview = truncate_head_bytes(output, DEFAULT_MAX_BYTES);
        let first_line_bytes = output.find('\n').unwrap_or(output.len());
        return format!(
            "{preview}\n\n[Showing line 1 (partial, {} of {}) of {}{artifact}]",
            format_bytes(preview.len()),
            format_bytes(first_line_bytes),
            t.total_lines
        );
    }
    let end = t.output_lines;
    let limit = if t.by_bytes {
        format!(" ({} limit)", format_bytes(DEFAULT_MAX_BYTES))
    } else {
        String::new()
    };
    format!(
        "{}\n\n[Showing lines 1-{end} of {}{limit}. Use :{} to continue{artifact}]",
        t.content,
        t.total_lines,
        end + 1
    )
}

fn count_split_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    text.matches('\n').count() + usize::from(!text.ends_with('\n'))
}

/// Raw reads keep the addressable empty line of an empty source.
fn count_raw_lines(text: &str) -> usize {
    if text.is_empty() {
        1
    } else {
        count_split_lines(text)
    }
}

/// Lines a selector addresses: `\n`-separated, a terminal newline closing the last line.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    body.split('\n').collect()
}

/// Render `sel` (lines or tail) against the URL body `text`, as the read tool does.
pub fn render_selector(text: &str, sel: &ParsedSelector) -> String {
    let raw = sel.is_raw();
    let total = if raw {
        count_raw_lines(text)
    } else {
        count_split_lines(text)
    };
    let ranges = match sel {
        ParsedSelector::Lines { ranges, .. } => ranges.clone(),
        ParsedSelector::Tail { count, .. } => {
            let start = total.saturating_sub(*count) + 1;
            vec![LineRange {
                start_line: start,
                end_line: Some(start.max(total)),
            }]
        }
        ParsedSelector::None | ParsedSelector::Raw => vec![LineRange {
            start_line: 1,
            end_line: None,
        }],
    };
    let ranges = merge_line_ranges(&ranges);
    let mut lines = split_lines(text);
    if raw && lines.is_empty() {
        lines.push("");
    }
    if ranges.len() > 1 {
        return render_multi_range(&lines, total, &ranges, raw);
    }
    render_single_range(&lines, total, ranges[0], raw)
}

fn render_single_range(lines: &[&str], total: usize, range: LineRange, raw: bool) -> String {
    let offset = range.start_line;
    let limit = range.end_line.map(|e| e - range.start_line + 1);
    let requested_start = offset.saturating_sub(1);
    if requested_start >= total {
        let suggestion = if total == 0 {
            format!("The {ENTITY_LABEL} is empty.")
        } else {
            format!("Use :1 to read from the start, or :{total} to read the last line.")
        };
        return format!(
            "Line {} is beyond end of {ENTITY_LABEL} ({total} lines total). {suggestion}",
            requested_start + 1
        );
    }
    let requested_end = limit.map_or(total, |l| (requested_start + l).min(total));
    let mut start = if !raw && offset > 1 {
        requested_start.saturating_sub(RANGE_LEADING_CONTEXT_LINES)
    } else {
        requested_start
    };
    let end = if !raw && limit.is_some() {
        (requested_end + RANGE_TRAILING_CONTEXT_LINES).min(total)
    } else {
        requested_end
    };
    let mut selected = lines[start..end].join("\n");
    let mut t = truncate_head(&selected, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    // The leading context line must not cost the requested start line its place on the page.
    if !raw
        && start < requested_start
        && (t.first_line_exceeds_limit
            || (t.truncated && t.output_lines <= requested_start - start))
    {
        start = requested_start;
        selected = lines[start..end].join("\n");
        t = truncate_head(&selected, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    }
    let start_display = start + 1;
    if t.first_line_exceeds_limit {
        let first = lines[start];
        let snippet = truncate_head_bytes(first, DEFAULT_MAX_BYTES);
        if snippet.is_empty() {
            return format!(
                "[Line {start_display} is {}, exceeds {} limit. Unable to display a valid UTF-8 snippet.]",
                format_bytes(first.len()),
                format_bytes(DEFAULT_MAX_BYTES)
            );
        }
        return format!(
            "{snippet}\n\n[Showing line {start_display} (partial, {} of {}) of {total}]",
            format_bytes(snippet.len()),
            format_bytes(first.len())
        );
    }
    if t.truncated {
        let end_display = start_display + t.output_lines.saturating_sub(1);
        let limit_note = if t.by_bytes {
            format!(" ({} limit)", format_bytes(DEFAULT_MAX_BYTES))
        } else {
            String::new()
        };
        return format!(
            "{}\n\n[Showing lines {start_display}-{end_display} of {total}{limit_note}. Use :{} to continue]",
            t.content,
            end_display + 1
        );
    }
    let user_limited = limit.map(|_| end - start);
    if !raw
        && let Some(shown) = user_limited
        && start + shown < total
    {
        let remaining = total - (start + shown);
        return format!(
            "{selected}\n\n[{remaining} more lines in {ENTITY_LABEL}. Use :{} to continue]",
            start + shown + 1
        );
    }
    selected
}

fn render_multi_range(lines: &[&str], total: usize, ranges: &[LineRange], raw: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let mut prev_end: Option<usize> = None;
    for r in ranges {
        if r.start_line > total {
            let bound = match r.end_line {
                Some(e) => format!("{}-{e}", r.start_line),
                None => r.start_line.to_string(),
            };
            notices.push(format!(
                "[Range {bound} is beyond end of {ENTITY_LABEL} ({total} lines total); skipped]"
            ));
            continue;
        }
        let end = r.end_line.unwrap_or(total).min(total);
        // Non-raw spans that do not touch are separated by an ellipsis line.
        if !raw && prev_end.is_some_and(|p| r.start_line > p + 1) {
            parts.push("…".into());
        }
        parts.push(lines[r.start_line - 1..end].join("\n"));
        prev_end = Some(end);
    }
    let text = parts.join("\n");
    if notices.is_empty() {
        return text;
    }
    let notice = notices.join("\n");
    if text.is_empty() {
        notice
    } else {
        format!("{text}\n{notice}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(n: usize) -> String {
        (1..=n)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn pages_at_300_lines() {
        let out = page_url_output(&body(500), 300, || Some("/tmp/a.txt".into()));
        assert!(out.ends_with(
            "l300\n\n[Showing lines 1-300 of 500. Use :301 to continue. Read /tmp/a.txt for full output]"
        ));
        assert_eq!(page_url_output("short", 300, || unreachable!()), "short");
    }

    #[test]
    fn single_range_with_context() {
        let sel = ParsedSelector::Lines {
            ranges: vec![LineRange {
                start_line: 5,
                end_line: Some(6),
            }],
            raw: false,
        };
        assert_eq!(
            render_selector(&body(20), &sel),
            "l4\nl5\nl6\nl7\nl8\nl9\n\n[11 more lines in URL output. Use :10 to continue]"
        );
        let raw = ParsedSelector::Lines {
            ranges: vec![LineRange {
                start_line: 5,
                end_line: Some(6),
            }],
            raw: true,
        };
        assert_eq!(render_selector(&body(20), &raw), "l5\nl6");
    }

    #[test]
    fn tail_and_multi() {
        let tail = ParsedSelector::Tail {
            count: 2,
            raw: false,
        };
        // A tail is a bounded range, so it shows one leading context line too.
        assert_eq!(render_selector(&body(5), &tail), "l3\nl4\nl5");
        let multi = ParsedSelector::Lines {
            ranges: vec![
                LineRange {
                    start_line: 1,
                    end_line: Some(1),
                },
                LineRange {
                    start_line: 3,
                    end_line: Some(3),
                },
                LineRange {
                    start_line: 9,
                    end_line: Some(9),
                },
            ],
            raw: false,
        };
        assert_eq!(
            render_selector(&body(5), &multi),
            "l1\n…\nl3\n[Range 9-9 is beyond end of URL output (5 lines total); skipped]"
        );
    }
}
