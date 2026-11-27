//! omp `utils/turndown.ts` (`createTurndown`, `normalizeTablesHtml`) over `html-to-markdown-rs`.

use std::sync::LazyLock;

use html_to_markdown_rs::{CodeBlockStyle, ConversionOptions, HeadingStyle};
use regex::{Captures, Regex};

use super::ConvertError;

/// GFM markdown with omp's turndown settings: ATX headings, fenced code, `-` bullets, `\*`/`\_`
/// escapes, and unescaped intraword underscores (`snake_case`, not `snake\_case`).
pub(super) fn turndown(html: &str) -> Result<String, ConvertError> {
    let options = ConversionOptions {
        heading_style: HeadingStyle::Atx,
        code_block_style: CodeBlockStyle::Backticks,
        bullets: "-".into(),
        escape_asterisks: true,
        escape_underscores: true,
        extract_metadata: false,
        compact_tables: true,
        ..ConversionOptions::default()
    };
    let markdown = html_to_markdown_rs::convert(html, options)
        .map_err(|e| e.to_string())?
        .content
        .unwrap_or_default();
    Ok(unescape_intraword_underscores(&markdown))
}

/// Drop the backslash from `\_` runs between two letters or digits: CommonMark never opens or
/// closes `_` emphasis there.
fn unescape_intraword_underscores(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\'
            && chars.get(i + 1) == Some(&'_')
            && i > 0
            && chars[i - 1].is_alphanumeric()
        {
            let mut end = i;
            while chars.get(end) == Some(&'\\') && chars.get(end + 1) == Some(&'_') {
                end += 2;
            }
            if chars.get(end).is_some_and(|c| c.is_alphanumeric()) {
                out.extend(std::iter::repeat_n('_', (end - i) / 2));
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Strip `<p>` wrappers inside table cells (joining paragraphs with a space) and wrap the first
/// row in `<thead>` when missing, so tables render as GFM tables.
pub(super) fn normalize_tables_html(html: &str) -> String {
    static CELL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<(td|th)([^>]*)>([\s\S]*?)</(td|th)>").unwrap());
    static LEADING_P: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*<p>").unwrap());
    static TRAILING_P: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</p>\s*$").unwrap());
    static BETWEEN_P: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</p>\s*<p>").unwrap());
    static TABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)<table([^>]*)>\s*(?:<tbody>\s*)?(<tr[\s\S]*?</tr>)([\s\S]*?)</(?:tbody>\s*</)?table>")
            .unwrap()
    });
    static TD_OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<td").unwrap());
    static TD_CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</td>").unwrap());

    let result = CELL.replace_all(html, |c: &Captures| {
        let inner = LEADING_P.replace(&c[3], "");
        let inner = TRAILING_P.replace(&inner, "");
        let inner = BETWEEN_P.replace_all(&inner, " ");
        format!("<{}{}>{}</{}>", &c[1], &c[2], inner, &c[4])
    });
    TABLE
        .replace_all(&result, |c: &Captures| {
            let head = TD_OPEN.replace_all(&c[2], "<th");
            let head = TD_CLOSE.replace_all(&head, "</th>");
            format!(
                "<table{}><thead>{}</thead><tbody>{}</tbody></table>",
                &c[1], head, &c[3]
            )
        })
        .into_owned()
}
