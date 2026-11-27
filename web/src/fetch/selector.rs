//! URL read selectors (omp `parseReadUrlTarget`, `line-ranges.ts`, `parseTailCount`): `:50`,
//! `:50-100`, `:50+150`, `:5-10,20-30`, `:-60`, `:raw`, and `:raw:N-M` / `:N-M:raw`. A URL that
//! would otherwise end like `host:port` takes a trailing slash before the selector
//! (`https://example.com/:80` reads line 80 of `https://example.com/`).

use std::sync::LazyLock;

use regex::Regex;

/// Inclusive 1-based line range; `end_line` `None` runs to the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineRange {
    pub start_line: usize,
    pub end_line: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedSelector {
    None,
    Raw,
    Lines { ranges: Vec<LineRange>, raw: bool },
    Tail { count: usize, raw: bool },
}

impl ParsedSelector {
    pub fn is_raw(&self) -> bool {
        match self {
            Self::None => false,
            Self::Raw => true,
            Self::Lines { raw, .. } | Self::Tail { raw, .. } => *raw,
        }
    }
}

/// A readable URL split from its trailing read selector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedReadUrlTarget {
    pub path: String,
    pub sel: ParsedSelector,
}

/// `https:/host` (one slash) → `https://host`.
pub fn repair_collapsed_scheme(value: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(https?):/").unwrap());
    if let Some(m) = RE.find(value)
        && !value[m.end()..].starts_with('/')
    {
        let scheme = &value[..m.end() - 2];
        return format!("{scheme}://{}", &value[m.end()..]);
    }
    value.to_string()
}

pub fn is_readable_url_path(value: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:https?://?|www\.)").unwrap());
    RE.is_match(value)
}

/// Repair a collapsed scheme, then add `https://` when no scheme is present.
pub fn normalize_url(url: &str) -> String {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").unwrap());
    let url = repair_collapsed_scheme(url);
    if SCHEME.is_match(&url) {
        url
    } else {
        format!("https://{url}")
    }
}

fn parse_chunk(sel: &str, pin_bare: bool) -> Result<Option<LineRange>, String> {
    static CHUNK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^L?(\d+)(?:(\.\.|[-+])L?(\d+)?)?$").unwrap());
    let Some(c) = CHUNK.captures(sel) else {
        return Ok(None);
    };
    let start: usize = c[1].parse().unwrap_or(usize::MAX);
    if start < 1 {
        return Err("Line selector 0 is invalid; lines are 1-indexed. Use :1.".into());
    }
    let sep = c
        .get(2)
        .map(|m| if m.as_str() == ".." { "-" } else { m.as_str() });
    let rhs: Option<usize> = c.get(3).map(|m| m.as_str().parse().unwrap_or(usize::MAX));
    let end = match sep {
        Some("+") => match rhs {
            Some(n) if n >= 1 => Some(start.saturating_add(n - 1)),
            _ => {
                return Err(format!(
                    "Invalid range {start}+{}: count must be >= 1.",
                    rhs.unwrap_or(0)
                ));
            }
        },
        Some(_) => match rhs {
            Some(end) if end < start => {
                return Err(format!(
                    "Invalid range {start}-{end}: end must be >= start."
                ));
            }
            other => other,
        },
        None if pin_bare => Some(start),
        None => None,
    };
    Ok(Some(LineRange {
        start_line: start,
        end_line: end,
    }))
}

/// Sort ranges by start and merge overlapping/adjacent ones; an open range absorbs the rest.
pub fn merge_line_ranges(ranges: &[LineRange]) -> Vec<LineRange> {
    let mut sorted = ranges.to_vec();
    sorted.sort_by_key(|r| r.start_line);
    let mut merged: Vec<LineRange> = Vec::new();
    for current in sorted {
        let Some(last) = merged.last_mut() else {
            merged.push(current);
            continue;
        };
        let Some(last_end) = last.end_line else { break };
        if current.start_line <= last_end + 1 {
            if current.end_line.is_none_or(|e| e > last_end) {
                last.end_line = current.end_line;
            }
            continue;
        }
        merged.push(current);
    }
    merged
}

/// Comma-separated ranges (`5-16,960-973`, `19,59`). A lone bare `N` means "from N onward"
/// unless `single`; inside a comma list a bare number is that one line.
pub fn parse_line_ranges(sel: &str, single: bool) -> Result<Option<Vec<LineRange>>, String> {
    let chunks: Vec<&str> = sel.split(',').collect();
    let pin_bare = single || chunks.len() > 1;
    let mut parsed = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        match parse_chunk(chunk, pin_bare)? {
            Some(r) => parsed.push(r),
            None => return Ok(None),
        }
    }
    if parsed.is_empty() {
        return Ok(None);
    }
    Ok(Some(merge_line_ranges(&parsed)))
}

/// `-N` → N (last N lines); `None` when not tail-shaped.
pub fn parse_tail_count(sel: &str) -> Result<Option<usize>, String> {
    static TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-(\d+)$").unwrap());
    let Some(c) = TAIL.captures(sel) else {
        return Ok(None);
    };
    let count: usize = c[1].parse().unwrap_or(usize::MAX);
    if count < 1 {
        return Err(
            "Tail selector -0 is invalid; use :-N with N >= 1 to read the last N lines.".into(),
        );
    }
    Ok(Some(count))
}

fn is_url_selector_token(token: &str) -> bool {
    if token.eq_ignore_ascii_case("raw") {
        return true;
    }
    if let Some(n) = token.strip_prefix('-')
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        return n.parse::<u64>().map_or(true, |n| n > 0);
    }
    matches!(parse_line_ranges(token, false), Ok(Some(_)))
}

/// Peel trailing `:tok` selector segments off a URL while each looks like a selector and the
/// remainder still parses as a URL; tokens come back left-to-right.
fn try_extract_embedded_url_selector(read_path: &str) -> Option<(String, Vec<String>)> {
    let mut base = read_path;
    let mut sels: Vec<String> = Vec::new();
    while let Some(idx) = base.rfind(':') {
        if idx == 0 {
            break;
        }
        let candidate = &base[idx + 1..];
        let remainder = &base[..idx];
        if !is_readable_url_path(remainder) || !is_url_selector_token(candidate) {
            break;
        }
        let probe = if remainder.starts_with("http://") || remainder.starts_with("https://") {
            remainder.to_string()
        } else {
            format!("https://{remainder}")
        };
        if url::Url::parse(&probe).is_err() {
            break;
        }
        sels.insert(0, candidate.to_string());
        base = remainder;
    }
    (!sels.is_empty()).then(|| (base.to_string(), sels))
}

/// Split a readable URL from its selector; `Ok(None)` when `read_path` is not an http(s)/www URL.
pub fn parse_read_url_target(read_path: &str) -> Result<Option<ParsedReadUrlTarget>, String> {
    let repaired = repair_collapsed_scheme(read_path);
    let embedded = try_extract_embedded_url_selector(&repaired);
    let (url_path, tokens) = match embedded {
        Some((p, t)) => (p, t),
        None => (repaired, Vec::new()),
    };
    if !is_readable_url_path(&url_path) {
        return Ok(None);
    }
    let raw = tokens.iter().any(|t| t.eq_ignore_ascii_case("raw"));
    let mut ranges: Option<Vec<LineRange>> = None;
    let mut tail: Option<usize> = None;
    for token in &tokens {
        if token.eq_ignore_ascii_case("raw") {
            continue;
        }
        if ranges.is_some() || tail.is_some() {
            return Err(
                "URL selector has multiple range groups; combine them with commas (e.g. `:5-10,20-30`)."
                    .into(),
            );
        }
        ranges = parse_line_ranges(token, raw)?;
        if ranges.is_some() {
            continue;
        }
        match parse_tail_count(token)? {
            Some(n) => tail = Some(n),
            None => return Err(format!("Invalid URL line selector: {token}")),
        }
    }
    let sel = match (ranges, tail) {
        (Some(ranges), _) => ParsedSelector::Lines { ranges, raw },
        (None, Some(count)) => ParsedSelector::Tail { count, raw },
        _ if raw => ParsedSelector::Raw,
        _ => ParsedSelector::None,
    };
    Ok(Some(ParsedReadUrlTarget {
        path: url_path,
        sel,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> ParsedReadUrlTarget {
        parse_read_url_target(s).unwrap().unwrap()
    }

    #[test]
    fn selectors() {
        assert_eq!(parse("https://example.com").sel, ParsedSelector::None);
        assert_eq!(parse("https://example.com/").path, "https://example.com/");
        let t = parse("https://example.com/a:50-100");
        assert_eq!(t.path, "https://example.com/a");
        assert_eq!(
            t.sel,
            ParsedSelector::Lines {
                ranges: vec![LineRange {
                    start_line: 50,
                    end_line: Some(100)
                }],
                raw: false
            }
        );
        assert_eq!(parse("https://example.com/a:raw").sel, ParsedSelector::Raw);
        assert_eq!(
            parse("https://example.com/a:-60").sel,
            ParsedSelector::Tail {
                count: 60,
                raw: false
            }
        );
        assert_eq!(
            parse("https://example.com/a:17:raw").sel,
            ParsedSelector::Lines {
                ranges: vec![LineRange {
                    start_line: 17,
                    end_line: Some(17)
                }],
                raw: true
            }
        );
        assert_eq!(
            parse("https://example.com/a:5-10,20-30").sel,
            ParsedSelector::Lines {
                ranges: vec![
                    LineRange {
                        start_line: 5,
                        end_line: Some(10)
                    },
                    LineRange {
                        start_line: 20,
                        end_line: Some(30)
                    }
                ],
                raw: false
            }
        );
        // A bare `host:port` reads as a selector; the port form needs a trailing slash.
        assert_eq!(
            parse("https://example.com:8080").path,
            "https://example.com"
        );
        assert_eq!(
            parse("https://example.com:8080/").path,
            "https://example.com:8080/"
        );
        assert!(parse_read_url_target("https://example.com/a:5-10:20-30").is_err());
        assert_eq!(parse("https:/example.com").path, "https://example.com");
        assert!(parse_read_url_target("notes.txt:5").unwrap().is_none());
    }
}
