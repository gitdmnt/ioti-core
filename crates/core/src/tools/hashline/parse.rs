//! The hashline patch language (omp `pi-edit/src/modes/hashline/{tokenizer,parser,input}.rs`):
//! `[PATH#TAG]` sections of `PUT`/`CUT`/`REM`/`MV` ops with `+TEXT` body rows. Parsing also
//! recovers the slips omp recovers (bare body rows, pasted `N:TEXT` rows, apply_patch
//! envelopes) and names the fix for the ones it rejects.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::messages::{self as msg, RangeOp, json_quote};

const HASH_LENGTH: usize = 4;
const MAX_EXPANDED_RANGE_LINES: u32 = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Bof,
    Eof,
    Before(u32),
    After(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteTarget {
    Gap(Cursor),
    /// Inclusive line range replaced by the register.
    Span(u32, u32),
}

/// One primitive edit against the original line numbers. `line_num` is the patch line of the
/// op that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Insert {
        cursor: Cursor,
        text: String,
        line_num: u32,
        /// Body row of a `PUT N.=M:` (lands in place of the deleted range).
        replacement: bool,
    },
    Delete {
        line: u32,
        line_num: u32,
    },
    /// Capture `start..=end` into a register; the matching `Delete`s follow it.
    Cut {
        start: u32,
        end: u32,
        register: Option<String>,
        line_num: u32,
    },
    Paste {
        at: PasteTarget,
        register: Option<String>,
        line_num: u32,
    },
}

impl Edit {
    pub fn line_num(&self) -> u32 {
        match self {
            Self::Insert { line_num, .. }
            | Self::Delete { line_num, .. }
            | Self::Cut { line_num, .. }
            | Self::Paste { line_num, .. } => *line_num,
        }
    }

    /// Original lines this edit is anchored to.
    pub fn anchors(&self) -> Vec<u32> {
        match self {
            Self::Delete { line, .. } => vec![*line],
            Self::Cut { start, end, .. }
            | Self::Paste {
                at: PasteTarget::Span(start, end),
                ..
            } => (*start..=*end).collect(),
            Self::Paste {
                at: PasteTarget::Gap(cursor),
                ..
            }
            | Self::Insert { cursor, .. } => match cursor {
                Cursor::Before(line) | Cursor::After(line) => vec![*line],
                Cursor::Bof | Cursor::Eof => Vec::new(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOp {
    Rem,
    Move { dest: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub edits: Vec<Edit>,
    pub file_op: Option<FileOp>,
    pub warnings: Vec<String>,
}

impl Parsed {
    pub fn anchor_lines(&self) -> Vec<u32> {
        let lines: BTreeSet<u32> = self.edits.iter().flat_map(Edit::anchors).collect();
        lines.into_iter().collect()
    }

    pub fn has_clipboard_edit(&self) -> bool {
        has_clipboard_edit(&self.edits)
    }
}

pub fn has_clipboard_edit(edits: &[Edit]) -> bool {
    edits
        .iter()
        .any(|e| matches!(e, Edit::Cut { .. } | Edit::Paste { .. }))
}

// ---------------------------------------------------------------------------------------------
// Tokenizer

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Replace {
        start: u32,
        end: u32,
        register: Option<String>,
    },
    InsertBefore {
        line: u32,
        register: Option<String>,
    },
    InsertAfter {
        line: u32,
        register: Option<String>,
    },
    Cut {
        start: u32,
        end: u32,
        register: Option<String>,
    },
    Bof {
        register: Option<String>,
    },
    Eof {
        register: Option<String>,
    },
    /// `PUT N*`, `PUT >N*`, `CUT N*`: syntax-block locators, which this port does not resolve.
    Block,
    Rem,
    Move {
        dest: String,
    },
}

impl Target {
    fn register(&self) -> Option<&str> {
        match self {
            Self::Replace { register, .. }
            | Self::InsertBefore { register, .. }
            | Self::InsertAfter { register, .. }
            | Self::Cut { register, .. }
            | Self::Bof { register }
            | Self::Eof { register } => register.as_deref(),
            Self::Block | Self::Rem | Self::Move { .. } => None,
        }
    }

    fn set_register(&mut self, name: String) {
        match self {
            Self::Replace { register, .. }
            | Self::InsertBefore { register, .. }
            | Self::InsertAfter { register, .. }
            | Self::Cut { register, .. }
            | Self::Bof { register }
            | Self::Eof { register } => *register = Some(name),
            Self::Block | Self::Rem | Self::Move { .. } => {}
        }
    }

    fn is_cut(&self) -> bool {
        matches!(self, Self::Cut { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Blank,
    EnvelopeBegin,
    EnvelopeEnd,
    Abort,
    Header { path: String, tag: Option<String> },
    Op { target: Target, had_colon: bool },
    Payload(String),
    Raw(String),
}

fn strip_circumfix(s: &str, open: char, close: char) -> Option<&str> {
    s.strip_prefix(open)?.strip_suffix(close)
}

fn parse_number_prefix(raw: &str) -> Option<(u32, usize)> {
    let bytes = raw.as_bytes();
    if !matches!(bytes.first(), Some(b'1'..=b'9')) {
        return None;
    }
    let end = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    Some((raw[..end].parse().ok()?, end))
}

/// `N`, `N.=M` (also `N-M`, `N..M`, `N…M`): `(start, end, bytes used, saw a separator)`.
fn parse_range(raw: &str) -> Option<(u32, u32, usize, bool)> {
    let leading = raw.len() - raw.trim_start().len();
    let (start, used) = parse_number_prefix(&raw[leading..])?;
    let mut cursor = leading + used;
    let mut saw_separator = false;
    while let Some(ch) = raw[cursor..].chars().next() {
        if ch.is_whitespace() || matches!(ch, '-' | '.' | '=' | '…') {
            saw_separator |= !ch.is_whitespace();
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }
    if let Some((end, count)) = parse_number_prefix(&raw[cursor..]) {
        cursor += count;
        while raw
            .as_bytes()
            .get(cursor)
            .is_some_and(u8::is_ascii_whitespace)
        {
            cursor += 1;
        }
        return Some((start, end, cursor, true));
    }
    let closed = saw_separator
        && (cursor == raw.len() || matches!(raw.as_bytes().get(cursor), Some(b':' | b'@')));
    Some((start, start, cursor, closed))
}

fn parse_register_and_colon(raw: &str, mut target: Target) -> Option<(Target, bool)> {
    let mut rest = raw.trim_start();
    if let Some(register_raw) = rest.strip_prefix('@') {
        let name_len = register_raw
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            .count();
        if name_len == 0 || name_len > 64 {
            return None;
        }
        target.set_register(register_raw[..name_len].to_string());
        rest = register_raw[name_len..].trim_start();
    }
    let had_colon = rest.starts_with(':');
    if had_colon {
        rest = rest[1..].trim_start();
    }
    rest.is_empty().then_some((target, had_colon))
}

fn parse_put_target(raw: &str) -> Option<(Target, bool)> {
    let rest = raw.trim_start();
    if let Some(after) = rest.strip_prefix('>') {
        let after = after.trim_start();
        if let Some(tail) = after.strip_prefix('$') {
            return parse_register_and_colon(tail, Target::Eof { register: None });
        }
        let (line, used) = parse_number_prefix(after)?;
        let tail = &after[used..];
        if let Some(tail) = tail.strip_prefix('*') {
            return parse_register_and_colon(tail, Target::Block);
        }
        return parse_register_and_colon(
            tail,
            Target::InsertAfter {
                line,
                register: None,
            },
        );
    }
    if let Some(after) = rest.strip_prefix('<') {
        let after = after.trim_start();
        let (line, used) = parse_number_prefix(after)?;
        let tail = &after[used..];
        let tail = tail.strip_prefix('*').unwrap_or(tail);
        let target = if line == 1 {
            Target::Bof { register: None }
        } else {
            Target::InsertBefore {
                line,
                register: None,
            }
        };
        return parse_register_and_colon(tail, target);
    }
    let (start, end, used, had_separator) = parse_range(rest)?;
    let tail = &rest[used..];
    if let Some(tail) = tail.strip_prefix('*') {
        if had_separator {
            return None;
        }
        return parse_register_and_colon(tail, Target::Block);
    }
    parse_register_and_colon(
        tail,
        Target::Replace {
            start,
            end,
            register: None,
        },
    )
}

fn parse_cut_target(raw: &str) -> Option<(Target, bool)> {
    let rest = raw.trim_start();
    let (start, end, used, had_separator) = parse_range(rest)?;
    let tail = &rest[used..];
    if let Some(tail) = tail.strip_prefix('*') {
        if had_separator {
            return None;
        }
        return parse_register_and_colon(tail, Target::Block);
    }
    parse_register_and_colon(
        tail,
        Target::Cut {
            start,
            end,
            register: None,
        },
    )
}

fn keyword_tail<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    (rest.is_empty() || rest.starts_with(':') || rest.starts_with(char::is_whitespace))
        .then_some(rest)
}

fn unquote_path(raw: &str) -> Option<String> {
    if let Some(inner) = strip_circumfix(raw, '"', '"').or_else(|| strip_circumfix(raw, '\'', '\''))
        && raw.len() >= 2
    {
        return Some(inner.to_string());
    }
    (!raw.starts_with('"') && !raw.starts_with('\'')).then(|| raw.to_string())
}

fn parse_hunk_header(line: &str) -> Option<(Target, bool)> {
    let line = line.trim();
    if let Some(rest) = keyword_tail(line, "REM") {
        return rest.trim().is_empty().then_some((Target::Rem, false));
    }
    if let Some(rest) = keyword_tail(line, "MV") {
        let dest = unquote_path(rest.trim())?;
        return (!dest.is_empty()).then_some((Target::Move { dest }, false));
    }
    if let Some(rest) = keyword_tail(line, "PUT") {
        return parse_put_target(rest);
    }
    if let Some(rest) = keyword_tail(line, "CUT") {
        return parse_cut_target(rest);
    }
    None
}

fn header_path_has_orphan_bracket(path: &str) -> bool {
    let mut depth = 0u32;
    for byte in path.bytes() {
        match byte {
            b'[' => depth += 1,
            b']' if depth == 0 => return true,
            b']' => depth -= 1,
            _ => {}
        }
    }
    false
}

fn parse_header(line: &str) -> Option<(String, Option<String>)> {
    let body = strip_circumfix(line.trim_end(), '[', ']')?;
    if body.is_empty() {
        return None;
    }
    if let Some((path, hash)) = body.rsplit_once('#') {
        if path.is_empty()
            || header_path_has_orphan_bracket(path)
            || hash.len() != HASH_LENGTH
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        return Some((path.to_string(), Some(hash.to_ascii_uppercase())));
    }
    (!header_path_has_orphan_bracket(body)).then(|| (body.to_string(), None))
}

fn classify_line(line: &str) -> Token {
    if line.is_empty() {
        return Token::Blank;
    }
    match line.trim_end() {
        msg::BEGIN_PATCH_MARKER => return Token::EnvelopeBegin,
        msg::END_PATCH_MARKER => return Token::EnvelopeEnd,
        msg::ABORT_MARKER => return Token::Abort,
        _ => {}
    }
    if let Some((path, tag)) = parse_header(line) {
        return Token::Header { path, tag };
    }
    if let Some((target, had_colon)) = parse_hunk_header(line) {
        return Token::Op { target, had_colon };
    }
    match line.strip_prefix('+') {
        Some(text) => Token::Payload(text.to_string()),
        None => Token::Raw(line.to_string()),
    }
}

fn is_hunk_header_text(text: &str) -> bool {
    let lead = text.trim_start();
    ["PUT", "CUT", "REM", "MV"]
        .iter()
        .any(|k| lead.starts_with(k))
        && parse_hunk_header(text).is_some()
}

// ---------------------------------------------------------------------------------------------
// Copied read output

fn is_read_truncation_notice(line: &str) -> bool {
    let Some(body) = strip_circumfix(line.trim(), '[', ']') else {
        return false;
    };
    let showing = body.starts_with("Showing ")
        && (body.contains(" line") || body.contains("lines ") || body.contains("bytes "))
        && (body.contains(" of ") || body.contains(" elided"));
    let more = body
        .split_once(" more line")
        .is_some_and(|(count, _)| count.parse::<usize>().is_ok())
        && body.contains(" in ")
        && body.contains(". Use ")
        && body.ends_with(" to continue");
    let oversized =
        body.starts_with("Line ") && body.contains(" exceeds ") && body.contains(" limit.");
    showing || more || oversized
}

/// A row of `read` output that is not file content: a paging notice or an elision.
fn is_read_metadata_line(line: &str) -> bool {
    static RANGE_ELISION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*[1-9]\d*\s*-\s*[1-9]\d*:.*(?:…|\.\.\.).*$").unwrap());
    static SINGLE_ELISION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(?:…|\.\.\.)\s*$").unwrap());
    is_read_truncation_notice(line) || RANGE_ELISION.is_match(line) || SINGLE_ELISION.is_match(line)
}

/// Drop one leading `N:` / `N|` display prefix (with an optional diff marker).
fn strip_one_leading_hashline_prefix(line: &str) -> String {
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(?:(?:>>>|>>)\s*)?(?:[+*-]\s*)?(\d+)[:|]").unwrap());
    PREFIX.replace(line, "").into_owned()
}

// ---------------------------------------------------------------------------------------------
// Executor: tokens of one section to edits

static UNIFIED_HUNK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@@\s+[-+]?\d+,\d+\s+[-+]?\d+,\d+\s+@@").unwrap());

#[derive(Clone, Debug)]
struct PayloadRow {
    text: String,
    line_num: u32,
    bare: bool,
    minus: bool,
}

struct Pending {
    target: Target,
    line_num: u32,
    payloads: Vec<PayloadRow>,
    had_colon: bool,
    deferred_blanks: Vec<PayloadRow>,
}

#[derive(Default)]
struct Executor {
    edits: Vec<Edit>,
    warnings: Vec<String>,
    pending: Option<Pending>,
    file_op: Option<FileOp>,
    terminated: bool,
    skippable_comments: Vec<(u32, String)>,
    recovered_snapshot_lines: HashSet<u32>,
}

fn fail_at<T>(line: u32, message: &str) -> Result<T, String> {
    Err(format!("line {line}: {message}"))
}

fn validate_range(
    start: u32,
    end: u32,
    line_num: u32,
    op: RangeOp,
    register: Option<&str>,
) -> Result<(), String> {
    if end < start {
        return Err(msg::invalid_absolute_range_message(
            line_num, start, end, op, register,
        ));
    }
    let span = end - start + 1;
    if span > MAX_EXPANDED_RANGE_LINES {
        let op = if op == RangeOp::Replace {
            "replace"
        } else {
            "cut"
        };
        return fail_at(
            line_num,
            &format!(
                "{op} range spans {span} lines; the maximum is {MAX_EXPANDED_RANGE_LINES}. Split it \
                 into smaller hunks."
            ),
        );
    }
    Ok(())
}

fn bodyless_message(target: &Target, had_colon: bool) -> Option<&'static str> {
    if target.is_cut() {
        Some(msg::CUT_TAKES_NO_BODY)
    } else if matches!(target, Target::Rem | Target::Move { .. }) {
        None
    } else if target.register().is_some() {
        Some(msg::REGISTER_PUT_TAKES_NO_BODY)
    } else if !had_colon {
        Some(msg::COLONLESS_PUT_TAKES_NO_BODY)
    } else {
        None
    }
}

fn markdown_bullet(text: &str) -> bool {
    text.trim_start()
        .strip_prefix("- ")
        .and_then(|rest| rest.chars().next())
        .is_some_and(|ch| !ch.is_whitespace())
}

/// A pasted `N:TEXT` (or `N|TEXT`) read-output row.
fn parse_snapshot_row(text: &str) -> Option<(u32, String)> {
    let trimmed = text.trim_start();
    let split = trimmed.find([':', '|'])?;
    let number = &trimmed[..split];
    if number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((number.parse().ok()?, trimmed[split + 1..].to_string()))
}

/// `N.=M:` without the `PUT` keyword.
fn parse_bare_range(text: &str) -> Option<(u32, u32)> {
    let before = text.trim().strip_suffix(':')?.trim();
    let mut numbers = before
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '-' | '.' | '=' | '…'))
        .filter(|part| !part.is_empty());
    let start: u32 = numbers.next()?.parse().ok()?;
    let end: u32 = numbers.next()?.parse().ok()?;
    (numbers.next().is_none() && start != 0 && end != 0).then_some((start, end))
}

fn preview48(text: &str) -> String {
    if text.chars().count() > 48 {
        format!("{}…", text.chars().take(48).collect::<String>())
    } else {
        text.to_string()
    }
}

/// Rows from another patch dialect, with the hashline spelling to use instead.
fn contamination_message(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if [
        "*** Update File:",
        "*** Add File:",
        "*** Delete File:",
        "*** Move to:",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
    {
        return Some(format!(
            "apply_patch sentinel {} is not valid in hashline. File sections start with \
             `[path#HASH]` (no `Update File:` / `Add File:` keyword). Use `PUT N.=M:`, `CUT N.=M`, \
             or `PUT <N:`/`PUT >N:` ops.",
            json_quote(&preview48(trimmed))
        ));
    }
    if trimmed.starts_with("@@") {
        if UNIFIED_HUNK_RE.is_match(trimmed) {
            return Some(
                "unified-diff hunk header (`@@ -N,M +N,M @@`) is not valid in hashline. Use `PUT \
                 N.=M:`, `CUT N.=M`, or `PUT <N:`/`PUT >N:` ops."
                    .to_string(),
            );
        }
        return Some(format!(
            "`@@`-bracketed hunk header {} is not valid in hashline. Drop the `@@ ... @@` brackets \
             and write a header such as `PUT N.=M:`.",
            json_quote(&preview48(trimmed))
        ));
    }
    if !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace())
        && trimmed.split_whitespace().count() == 1
    {
        return Some(format!(
            "hunk headers need a verb and both endpoints. Use `PUT {0}.={0}:` to replace, or `CUT \
             {0}.={0}` to delete.",
            trimmed.trim()
        ));
    }
    let pieces: Vec<&str> = trimmed.trim_end_matches(':').split_whitespace().collect();
    if pieces.len() == 2
        && pieces
            .iter()
            .all(|piece| piece.bytes().all(|b| b.is_ascii_digit()))
    {
        return Some(format!(
            "bare range hunk header {} is not valid. Hunk headers need a verb: use `PUT N.=M:` or \
             `CUT N.=M`.",
            json_quote(trimmed)
        ));
    }
    None
}

fn literal_value(text: &str) -> bool {
    let value = text.trim().trim_end_matches(',').trim();
    (value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\''))))
        || value.parse::<f64>().is_ok()
}

/// Bare body rows that all carry an `N:` display prefix were copied from read output: drop it.
fn strip_uniform_bare_prefixes(rows: &mut [PayloadRow]) {
    let mut saw = false;
    let mut all_literal = true;
    for row in rows.iter().filter(|r| r.bare && !r.text.trim().is_empty()) {
        saw = true;
        let stripped = strip_one_leading_hashline_prefix(&row.text);
        if stripped == row.text {
            return;
        }
        all_literal &= literal_value(&stripped);
    }
    if !saw || all_literal {
        return;
    }
    for row in rows
        .iter_mut()
        .filter(|r| r.bare && !r.text.trim().is_empty())
    {
        row.text = strip_one_leading_hashline_prefix(&row.text);
    }
}

impl Executor {
    fn warn_once(&mut self, warning: &str) {
        if !self.warnings.iter().any(|w| w == warning) {
            self.warnings.push(warning.to_string());
        }
    }

    fn consume_comments(&mut self) -> Result<(), String> {
        for (line_num, text) in std::mem::take(&mut self.skippable_comments) {
            self.handle_raw(&text, line_num)?;
        }
        Ok(())
    }

    fn feed(&mut self, token: Token, line_num: u32) -> Result<(), String> {
        if self.terminated {
            return Ok(());
        }
        match token {
            Token::EnvelopeBegin => self.consume_comments(),
            Token::EnvelopeEnd => {
                self.consume_comments()?;
                self.terminated = true;
                Ok(())
            }
            Token::Abort => {
                self.terminated = true;
                Ok(())
            }
            Token::Header { .. } => {
                self.consume_comments()?;
                self.flush_pending()
            }
            Token::Blank => {
                self.consume_comments()?;
                self.handle_blank("", line_num);
                Ok(())
            }
            Token::Payload(text) => {
                self.consume_comments()?;
                self.handle_literal(&text, line_num)
            }
            Token::Raw(text) => {
                if self.pending.is_none() && text.trim_start().starts_with('#') {
                    self.skippable_comments.push((line_num, text));
                    return Ok(());
                }
                self.consume_comments()?;
                self.handle_raw(&text, line_num)
            }
            Token::Op { target, had_colon } => {
                self.skippable_comments.clear();
                match &target {
                    Target::Block => return fail_at(line_num, msg::BLOCK_RESOLVER_UNAVAILABLE),
                    Target::Replace {
                        start,
                        end,
                        register,
                    } => {
                        validate_range(
                            *start,
                            *end,
                            line_num,
                            RangeOp::Replace,
                            register.as_deref(),
                        )?;
                    }
                    Target::Cut {
                        start,
                        end,
                        register,
                    } => {
                        validate_range(*start, *end, line_num, RangeOp::Cut, register.as_deref())?;
                    }
                    _ => {}
                }
                if had_colon && target.is_cut() {
                    self.warn_once(msg::CUT_COLON_IGNORED_WARNING);
                }
                if had_colon && target.register().is_some() {
                    return fail_at(line_num, msg::COLON_ON_REGISTER_PUT);
                }
                self.flush_pending()?;
                match target {
                    Target::Rem => self.set_file_op(FileOp::Rem, line_num),
                    Target::Move { dest } => self.set_file_op(FileOp::Move { dest }, line_num),
                    target => {
                        self.pending = Some(Pending {
                            target,
                            line_num,
                            payloads: Vec::new(),
                            had_colon,
                            deferred_blanks: Vec::new(),
                        });
                        Ok(())
                    }
                }
            }
        }
    }

    fn finish(mut self) -> Result<Parsed, String> {
        self.consume_comments()?;
        self.flush_pending()?;
        if self.file_op == Some(FileOp::Rem) && !self.edits.is_empty() {
            return Err(
                "`REM` deletes the whole file and cannot be combined with line ops.".to_string(),
            );
        }
        self.normalize_overlaps()?;
        Ok(Parsed {
            edits: self.edits,
            file_op: self.file_op,
            warnings: self.warnings,
        })
    }

    fn set_file_op(&mut self, op: FileOp, line_num: u32) -> Result<(), String> {
        if self.file_op.is_some() {
            return fail_at(
                line_num,
                "only one file-level op (`REM` or `MV`) per section. Merge them under one header.",
            );
        }
        if op == FileOp::Rem && !self.edits.is_empty() {
            return fail_at(line_num, msg::REM_TAKES_NO_BODY);
        }
        self.file_op = Some(op);
        Ok(())
    }

    fn handle_literal(&mut self, text: &str, line_num: u32) -> Result<(), String> {
        let Some(pending) = self.pending.as_mut() else {
            if self.file_op.is_some() {
                return fail_at(line_num, msg::MOVE_TAKES_NO_BODY);
            }
            return fail_at(
                line_num,
                &format!(
                    "payload line has no preceding hunk header. Got {}.",
                    json_quote(&format!("+{text}"))
                ),
            );
        };
        if let Some(message) = bodyless_message(&pending.target, pending.had_colon) {
            return fail_at(line_num, message);
        }
        pending.payloads.append(&mut pending.deferred_blanks);
        pending.payloads.push(PayloadRow {
            text: text.to_string(),
            line_num,
            bare: false,
            minus: false,
        });
        if is_hunk_header_text(text) {
            self.warnings
                .push(msg::literal_op_row_warning(line_num, text));
        }
        Ok(())
    }

    fn handle_raw(&mut self, text: &str, line_num: u32) -> Result<(), String> {
        if self.pending.is_none() && is_read_metadata_line(text) {
            self.warn_once(msg::READ_METADATA_IGNORED_WARNING);
            return Ok(());
        }
        if let Some(message) = contamination_message(text) {
            return fail_at(line_num, &message);
        }
        if self.file_op.is_some() {
            return fail_at(line_num, msg::MOVE_TAKES_NO_BODY);
        }
        if let Some(pending) = self.pending.as_mut() {
            if text.trim().is_empty() {
                self.handle_blank(text, line_num);
                return Ok(());
            }
            if let Some(message) = bodyless_message(&pending.target, pending.had_colon) {
                return fail_at(line_num, message);
            }
            let minus = text.trim_start().starts_with('-');
            pending.payloads.append(&mut pending.deferred_blanks);
            pending.payloads.push(PayloadRow {
                text: text.to_string(),
                line_num,
                bare: true,
                minus,
            });
            if !minus {
                self.warn_once(msg::BARE_BODY_AUTO_PIPED_WARNING);
            }
            return Ok(());
        }
        if text.trim().is_empty() {
            return Ok(());
        }
        if let Some((start, end)) = parse_bare_range(text) {
            validate_range(start, end, line_num, RangeOp::Replace, None)?;
            self.pending = Some(Pending {
                target: Target::Replace {
                    start,
                    end,
                    register: None,
                },
                line_num,
                payloads: Vec::new(),
                had_colon: true,
                deferred_blanks: Vec::new(),
            });
            self.warn_once(msg::BARE_RANGE_AUTO_PUT_WARNING);
            return Ok(());
        }
        if let Some((line, value)) = parse_snapshot_row(text) {
            if !self.recovered_snapshot_lines.insert(line) {
                return fail_at(line_num, &msg::repeated_snapshot_row_message(line));
            }
            self.push_insert(Cursor::Before(line), value, line_num, true);
            self.push_delete_range(line, line, line_num);
            self.warn_once(msg::SNAPSHOT_ROWS_AUTO_PUT_WARNING);
            return Ok(());
        }
        fail_at(
            line_num,
            &format!(
                "payload line has no preceding hunk header. Use `PUT N.=M:`, `CUT N.=M`, or `PUT \
                 <N:`/`PUT >N:` above the body. Got {}.",
                json_quote(text)
            ),
        )
    }

    /// Blank rows inside a body count only when more body follows.
    fn handle_blank(&mut self, text: &str, line_num: u32) {
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        if bodyless_message(&pending.target, pending.had_colon).is_some()
            || pending.payloads.is_empty()
        {
            return;
        }
        pending.deferred_blanks.push(PayloadRow {
            text: text.to_string(),
            line_num,
            bare: true,
            minus: false,
        });
    }

    fn flush_pending(&mut self) -> Result<(), String> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(());
        };
        self.resolve_minus_rows(&mut pending.payloads)?;
        strip_uniform_bare_prefixes(&mut pending.payloads);
        let line = pending.line_num;
        let rows = pending.payloads;
        match pending.target {
            Target::Rem | Target::Move { .. } | Target::Block => {}
            Target::Cut {
                start,
                end,
                register,
            } => {
                self.edits.push(Edit::Cut {
                    start,
                    end,
                    register,
                    line_num: line,
                });
                self.push_delete_range(start, end, line);
            }
            Target::Replace {
                start,
                end,
                register,
            } => {
                if register.is_some() {
                    self.push_paste(PasteTarget::Span(start, end), register, line);
                } else if rows.is_empty() {
                    if !pending.had_colon {
                        return fail_at(line, msg::COLONLESS_SPAN_PUT);
                    }
                    self.push_delete_range(start, end, line);
                    self.warn_once(msg::EMPTY_PUT_AUTO_CUT_WARNING);
                } else {
                    for row in rows {
                        self.push_insert(Cursor::Before(start), row.text, line, true);
                    }
                    self.push_delete_range(start, end, line);
                }
            }
            target => {
                let (cursor, register) = match target {
                    Target::InsertBefore { line, register } => (Cursor::Before(line), register),
                    Target::InsertAfter { line, register } => (Cursor::After(line), register),
                    Target::Bof { register } => (Cursor::Bof, register),
                    Target::Eof { register } => (Cursor::Eof, register),
                    _ => return Ok(()),
                };
                if register.is_some() || (!pending.had_colon && rows.is_empty()) {
                    self.push_paste(PasteTarget::Gap(cursor), register, line);
                } else if rows.is_empty() {
                    return fail_at(line, msg::EMPTY_INSERT);
                } else {
                    for row in rows {
                        self.push_insert(cursor, row.text, line, false);
                    }
                }
            }
        }
        Ok(())
    }

    /// Bare `-` rows are Markdown bullets (kept), unified-diff old rows next to `+` rows
    /// (dropped), or an error.
    fn resolve_minus_rows(&mut self, rows: &mut Vec<PayloadRow>) -> Result<(), String> {
        let Some(first_minus) = rows.iter().find(|r| r.minus).map(|r| r.line_num) else {
            return Ok(());
        };
        let all_bullets = rows
            .iter()
            .filter(|r| r.minus)
            .all(|r| markdown_bullet(&r.text));
        let has_explicit = rows.iter().any(|r| !r.bare);
        let explicit_bullet = rows.iter().any(|r| !r.bare && markdown_bullet(&r.text));
        if all_bullets && (!has_explicit || explicit_bullet) {
            self.warn_once(msg::MINUS_BULLET_AUTO_PIPED_WARNING);
            return Ok(());
        }
        if has_explicit && !all_bullets {
            rows.retain(|r| !r.minus);
            self.warn_once(msg::DIFF_OLD_ROWS_IGNORED_WARNING);
            return Ok(());
        }
        fail_at(first_minus, msg::MINUS_ROW_REJECTED)
    }

    fn push_insert(&mut self, cursor: Cursor, text: String, line_num: u32, replacement: bool) {
        self.edits.push(Edit::Insert {
            cursor,
            text,
            line_num,
            replacement,
        });
    }

    fn push_delete_range(&mut self, start: u32, end: u32, line_num: u32) {
        for line in start..=end {
            self.edits.push(Edit::Delete { line, line_num });
        }
    }

    fn push_paste(&mut self, at: PasteTarget, register: Option<String>, line_num: u32) {
        self.edits.push(Edit::Paste {
            at,
            register,
            line_num,
        });
    }

    /// Two hunks may not delete the same line, except an exact repeat of a range (last wins).
    fn normalize_overlaps(&mut self) -> Result<(), String> {
        #[derive(Default)]
        struct Hunk {
            lines: BTreeSet<u32>,
            clipboard: bool,
        }
        let mut hunks: BTreeMap<u32, Hunk> = BTreeMap::new();
        for edit in &self.edits {
            match edit {
                Edit::Cut { line_num, .. } => hunks.entry(*line_num).or_default().clipboard = true,
                Edit::Paste {
                    at: PasteTarget::Span(start, end),
                    line_num,
                    ..
                } => {
                    let hunk = hunks.entry(*line_num).or_default();
                    hunk.clipboard = true;
                    hunk.lines.extend(*start..=*end);
                }
                Edit::Delete { line, line_num } => {
                    hunks.entry(*line_num).or_default().lines.insert(*line);
                }
                _ => {}
            }
        }
        let mut owner: HashMap<u32, u32> = HashMap::new();
        let mut dropped = HashSet::new();
        for (&line_num, hunk) in &hunks {
            if hunk.lines.is_empty() {
                continue;
            }
            let overlaps: BTreeSet<u32> = hunk
                .lines
                .iter()
                .filter_map(|line| owner.get(line).copied())
                .collect();
            let previous = (overlaps.len() == 1).then(|| *overlaps.first().unwrap_or(&0));
            let exact = previous
                .and_then(|prev| hunks.get(&prev))
                .is_some_and(|old| !old.clipboard && old.lines == hunk.lines);
            if !overlaps.is_empty() && !exact {
                let first = hunk
                    .lines
                    .iter()
                    .find(|line| owner.contains_key(line))
                    .copied()
                    .unwrap_or(0);
                let prior = previous.map_or_else(|| "an earlier line".into(), |l| l.to_string());
                return fail_at(
                    line_num,
                    &format!(
                        "anchor line {first} is already targeted by another hunk on line {prior}. \
                         Issue ONE hunk per range; payload is only the final desired content, never \
                         a before/after pair."
                    ),
                );
            }
            if let Some(prev) = previous.filter(|_| exact) {
                dropped.insert(prev);
                self.warn_once(msg::REPLACE_PAIR_COALESCED_WARNING);
            }
            for line in &hunk.lines {
                owner.insert(*line, line_num);
            }
        }
        if !dropped.is_empty() {
            self.edits
                .retain(|edit| !dropped.contains(&edit.line_num()));
        }
        Ok(())
    }
}

/// Parse the body of one section (the rows under a `[PATH#TAG]` header).
pub fn parse_patch(diff: &str) -> Result<Parsed, String> {
    let mut executor = Executor::default();
    let mut lines: Vec<&str> = diff.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    for (index, line) in lines.into_iter().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        executor.feed(classify_line(line), index as u32 + 1)?;
    }
    executor.finish()
}

// ---------------------------------------------------------------------------------------------
// Sections

/// One file's part of a patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub path: String,
    pub tag: Option<String>,
    pub diff: String,
    /// Another file's section sat between two sections of this file.
    interleaved: bool,
    placeholder: bool,
}

impl Section {
    pub fn parse(&self) -> Result<Parsed, String> {
        let mut parsed = parse_patch(&self.diff)?;
        if self.interleaved && parsed.has_clipboard_edit() {
            return Err(msg::CLIPBOARD_INTERLEAVED_SECTIONS.to_string());
        }
        if let Some(FileOp::Move { dest }) = &mut parsed.file_op {
            *dest = normalize_path(dest, None);
        }
        Ok(parsed)
    }
}

static PATH_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\*{0,3}\s*(?:(?:update|add|delete|move)[^A-Za-z0-9]*(?:file|to)?[^A-Za-z0-9]*:)?\s*\*{0,3}\s*",
    )
    .unwrap()
});

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Unquote, drop apply_patch noise (`*** Update File:`), and make absolute paths under `cwd`
/// relative to it.
fn normalize_path(raw: &str, cwd: Option<&Path>) -> String {
    let trimmed = raw.trim();
    let unquoted = strip_circumfix(trimmed, '"', '"')
        .or_else(|| strip_circumfix(trimmed, '\'', '\''))
        .filter(|_| trimmed.len() >= 2)
        .unwrap_or(trimmed);
    let cleaned = PATH_NOISE_RE.replace(unquoted, "").into_owned();
    let path = Path::new(&cleaned);
    let Some(cwd) = cwd.filter(|_| path.has_root()) else {
        return cleaned;
    };
    match lexical_normalize(path).strip_prefix(lexical_normalize(cwd)) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".into(),
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => cleaned,
    }
}

/// `[*** Begin Patch]` and friends: models sometimes bracket the envelope markers.
fn unbracket_envelope_markers(line: &str) -> &str {
    let mut rest = line;
    loop {
        let Some(inner) = rest.strip_prefix('[').map(str::trim_start) else {
            return rest;
        };
        let Some(marker) = [
            msg::BEGIN_PATCH_MARKER,
            msg::END_PATCH_MARKER,
            msg::ABORT_MARKER,
        ]
        .into_iter()
        .find(|marker| inner.starts_with(marker)) else {
            return rest;
        };
        let tail = inner[marker.len()..].trim_start();
        let tail = tail.strip_prefix(']').unwrap_or(tail).trim_start();
        if tail.is_empty() {
            return marker;
        }
        rest = tail;
    }
}

fn new_section(path: String, tag: Option<String>, placeholder: bool) -> Section {
    Section {
        path,
        tag,
        diff: String::new(),
        interleaved: false,
        placeholder,
    }
}

/// A header that is not exactly `[PATH#TAG]` but still names a path: lowercase or missing
/// tag, a placeholder such as `#TAG`, apply_patch noise.
fn recover_header(line: &str, cwd: Option<&Path>) -> Option<Section> {
    static TAG_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"#([0-9A-Fa-f]{4})\s*$").unwrap());
    static PLACEHOLDER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"#[^\s#./\\:\[\]]{0,16}\s*$").unwrap());
    let body = strip_circumfix(line, '[', ']')?.trim();
    let body = PATH_NOISE_RE.replace(body, "").into_owned();
    if body.is_empty() {
        return None;
    }
    let (path_text, tag, placeholder) = if let Some(c) = TAG_RE.captures(&body) {
        (
            &body[..c.get(0)?.start()],
            Some(c[1].to_ascii_uppercase()),
            false,
        )
    } else if let Some(m) = PLACEHOLDER_RE.find(&body) {
        (&body[..m.start()], None, true)
    } else {
        (body.trim_end(), None, false)
    };
    if (tag.is_none() && path_text.contains('#')) || header_path_has_orphan_bracket(path_text) {
        return None;
    }
    let path = normalize_path(path_text, cwd);
    (!path.is_empty()).then(|| new_section(path, tag, placeholder))
}

fn parse_header_line(line: &str, cwd: Option<&Path>) -> Result<Option<Section>, String> {
    let trimmed = unbracket_envelope_markers(line.trim_end());
    if !trimmed.starts_with('[') || is_read_truncation_notice(trimmed) {
        return Ok(None);
    }
    if let Token::Header { path, tag } = classify_line(trimmed) {
        let path = normalize_path(&path, cwd);
        if path.is_empty() {
            return Err("Input header \"[]\" is empty; provide a file path.".into());
        }
        return Ok(Some(new_section(path, tag, false)));
    }
    if let Some(recovered) = recover_header(trimmed, cwd) {
        return Ok(Some(recovered));
    }
    Err(format!(
        "Input header must be [PATH#TAG] with a {HASH_LENGTH}-hex content-hash tag; got {}.",
        json_quote(trimmed)
    ))
}

/// The path of the first header, for a patch that has headers but no ops.
pub fn first_header_path(input: &str, cwd: &Path) -> Option<String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    input
        .lines()
        .find_map(|line| Some(parse_header_line(line, Some(cwd)).ok()??.path))
}

fn merge_same_path_sections(sections: Vec<Section>) -> Result<Vec<Section>, String> {
    let mut result: Vec<Section> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut previous: Option<String> = None;
    for section in sections {
        let Some(&index) = positions.get(&section.path) else {
            positions.insert(section.path.clone(), result.len());
            previous = Some(section.path.clone());
            result.push(section);
            continue;
        };
        let existing = &mut result[index];
        if let (Some(first), Some(second)) = (&existing.tag, &section.tag)
            && first != second
        {
            return Err(format!(
                "Conflicting hashline snapshot tags for {}: #{first} and #{second}. Re-read the \
                 file and retry with one current header.",
                section.path
            ));
        }
        if existing.tag.is_none() {
            existing.tag = section.tag;
        }
        if section.placeholder || existing.placeholder {
            existing.placeholder = true;
            existing.tag = None;
        }
        if previous.as_deref() != Some(&section.path) {
            existing.interleaved = true;
        }
        existing.diff.push('\n');
        existing.diff.push_str(&section.diff);
        previous = Some(section.path);
    }
    Ok(result)
}

/// Split a patch into per-file sections; same-path sections merge into the first.
pub fn split_sections(input: &str, cwd: &Path) -> Result<Vec<Section>, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines: Vec<&str> = input
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let skip = lines
        .iter()
        .take_while(|line| {
            let clean = unbracket_envelope_markers(line);
            clean.trim().is_empty() || classify_line(clean) == Token::EnvelopeBegin
        })
        .count();
    lines.drain(..skip);
    let first = lines.first().copied().unwrap_or("");
    if parse_header_line(first, Some(cwd))?.is_none() {
        if UNIFIED_HUNK_RE.is_match(first.trim_end()) {
            return Err(
                "unified-diff hunk header (`@@ -N,M +N,M @@`) is not valid in hashline. File \
                 sections start with `[path#HASH]`; use `PUT N.=M:`, `CUT N.=M`, or `PUT \
                 <N:`/`PUT >N:` ops."
                    .into(),
            );
        }
        let preview: String = first.chars().take(120).collect();
        return Err(format!(
            "input must begin with \"[PATH#HASH]\" on the first non-blank line for anchored edits; \
             got: {}. Example: \"[src/foo.ts#{}]\" then edit ops.",
            json_quote(&preview),
            msg::HASH_EXAMPLE
        ));
    }
    let mut sections = Vec::new();
    let mut current: Option<Section> = None;
    let mut body: Vec<&str> = Vec::new();
    let mut flush = |current: &mut Option<Section>, body: &mut Vec<&str>| {
        if let Some(mut section) = current.take()
            && body.iter().any(|line| !line.trim().is_empty())
        {
            section.diff = body.join("\n");
            sections.push(section);
        }
        body.clear();
    };
    for line in lines {
        let clean = unbracket_envelope_markers(line.trim_end());
        match classify_line(clean) {
            Token::EnvelopeEnd | Token::Abort => break,
            Token::EnvelopeBegin => continue,
            _ => {}
        }
        if clean.starts_with('[')
            && let Some(header) = parse_header_line(clean, Some(cwd))?
        {
            flush(&mut current, &mut body);
            current = Some(header);
            continue;
        }
        body.push(line);
    }
    flush(&mut current, &mut body);
    merge_same_path_sections(sections)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(diff: &str) -> Parsed {
        parse_patch(diff).unwrap_or_else(|e| panic!("{diff:?}: {e}"))
    }

    fn err(diff: &str) -> String {
        parse_patch(diff).expect_err(diff)
    }

    fn insert(cursor: Cursor, text: &str, line_num: u32, replacement: bool) -> Edit {
        Edit::Insert {
            cursor,
            text: text.into(),
            line_num,
            replacement,
        }
    }

    #[test]
    fn replace_range_is_inserts_then_deletes() {
        let parsed = ok("PUT 3.=4:\n+a\n+  b\n");
        assert_eq!(
            parsed.edits,
            [
                insert(Cursor::Before(3), "a", 1, true),
                insert(Cursor::Before(3), "  b", 1, true),
                Edit::Delete {
                    line: 3,
                    line_num: 1
                },
                Edit::Delete {
                    line: 4,
                    line_num: 1
                },
            ]
        );
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.anchor_lines(), [3, 4]);
    }

    #[test]
    fn range_spellings() {
        for header in [
            "PUT 3.=4:",
            "PUT 3-4:",
            "PUT 3..4:",
            "PUT 3 .= 4 :",
            "PUT 3…4:",
        ] {
            assert_eq!(
                ok(&format!("{header}\n+x")).anchor_lines(),
                [3, 4],
                "{header}"
            );
        }
        assert_eq!(ok("PUT 7:\n+x").anchor_lines(), [7]);
        assert_eq!(ok("PUT 7.=7:\n+x").anchor_lines(), [7]);
    }

    #[test]
    fn gap_inserts() {
        assert_eq!(
            ok("PUT <5:\n+x").edits,
            [insert(Cursor::Before(5), "x", 1, false)]
        );
        assert_eq!(
            ok("PUT >5:\n+x").edits,
            [insert(Cursor::After(5), "x", 1, false)]
        );
        assert_eq!(
            ok("PUT <1:\n+x").edits,
            [insert(Cursor::Bof, "x", 1, false)]
        );
        assert_eq!(
            ok("PUT >$:\n+x").edits,
            [insert(Cursor::Eof, "x", 1, false)]
        );
        assert!(ok("PUT >$:\n+x").anchor_lines().is_empty());
    }

    #[test]
    fn body_rows_are_verbatim_and_blank_rows_need_following_body() {
        let parsed = ok("PUT >1:\n+\n+- item\n++ plus\n+\tindented\n\n");
        let texts: Vec<&str> = parsed
            .edits
            .iter()
            .map(|e| match e {
                Edit::Insert { text, .. } => text.as_str(),
                _ => "?",
            })
            .collect();
        assert_eq!(texts, ["", "- item", "+ plus", "\tindented"]);
        // A blank row between body rows is kept; trailing blanks are separators.
        let parsed = ok("PUT >1:\n+a\n\n+b\n\nPUT >9:\n+c");
        assert_eq!(parsed.edits.len(), 4);
        assert_eq!(parsed.edits[1], insert(Cursor::After(1), "", 1, false));
    }

    #[test]
    fn cut_and_register_paste() {
        let parsed = ok("CUT 2.=3 @blk\nPUT >9 @blk\nCUT 5\nPUT <1");
        assert_eq!(
            parsed.edits,
            [
                Edit::Cut {
                    start: 2,
                    end: 3,
                    register: Some("blk".into()),
                    line_num: 1
                },
                Edit::Delete {
                    line: 2,
                    line_num: 1
                },
                Edit::Delete {
                    line: 3,
                    line_num: 1
                },
                Edit::Paste {
                    at: PasteTarget::Gap(Cursor::After(9)),
                    register: Some("blk".into()),
                    line_num: 2
                },
                Edit::Cut {
                    start: 5,
                    end: 5,
                    register: None,
                    line_num: 3
                },
                Edit::Delete {
                    line: 5,
                    line_num: 3
                },
                Edit::Paste {
                    at: PasteTarget::Gap(Cursor::Bof),
                    register: None,
                    line_num: 4
                },
            ]
        );
        assert_eq!(
            ok("PUT 4.=6 @blk").edits,
            [Edit::Paste {
                at: PasteTarget::Span(4, 6),
                register: Some("blk".into()),
                line_num: 1
            }]
        );
        assert!(parsed.has_clipboard_edit());
    }

    #[test]
    fn file_ops() {
        assert_eq!(ok("REM").file_op, Some(FileOp::Rem));
        assert_eq!(
            ok("PUT 1.=1:\n+x\nMV \"dir/new name.rs\"").file_op,
            Some(FileOp::Move {
                dest: "dir/new name.rs".into()
            })
        );
        assert!(err("REM\nPUT 1.=1:\n+x").contains("cannot be combined"));
        assert!(err("PUT 1.=1:\n+x\nREM").contains("takes no body rows or line ops"));
        assert!(err("MV a\nMV b").contains("only one file-level op"));
        assert!(err("MV a\n+x").contains("does not take body rows"));
    }

    #[test]
    fn rejections_name_the_fix() {
        assert_eq!(
            err("PUT 5.=3:\n+x"),
            "line 1: Invalid absolute range: start 5, end 3. The value after `.=` is an absolute \
             source line, not a line count or replacement length. For one line use `PUT 5:`. For 3 \
             lines starting at 5, use `PUT 5.=7:`."
        );
        assert!(err("CUT 4.=1 @clip").contains("For one line use `CUT 4 @clip`"));
        assert!(err("CUT 2.=3\n+x").contains("`CUT` deletes (and captures)"));
        assert!(err("PUT >4 @r:\n").contains("never takes `:`"));
        assert!(err("PUT >4 @r\n+x").contains("A register `PUT` pastes"));
        assert!(err("PUT >4\n+x").contains("`PUT` without `:` is clipboard-backed"));
        assert!(err("PUT 4.=5").contains("span targets need a named register"));
        assert!(err("PUT >4:\n").contains("promises body rows and got none"));
        assert!(err("+x").contains("payload line has no preceding hunk header. Got \"+x\""));
        assert!(err("hello").contains("Use `PUT N.=M:`, `CUT N.=M`"));
        assert!(err("@@ -1,2 +1,2 @@").contains("unified-diff hunk header"));
        assert!(err("*** Update File: a.rs").contains("apply_patch sentinel"));
        assert!(err("12").contains("Use `PUT 12.=12:` to replace"));
        assert!(err("PUT 3.=4:\n-old").contains("`-` rows are not valid"));
        assert!(err("PUT 3*:\n+x").contains("Block locators"));
        assert!(err("CUT 3*").contains("Block locators"));
        assert!(err("PUT 0.=2:\n+x").contains("no preceding hunk header"));
        assert!(
            err("PUT 1.=3:\n+a\nPUT 2.=4:\n+b")
                .contains("anchor line 2 is already targeted by another hunk on line 1")
        );
    }

    #[test]
    fn recoveries_warn() {
        let parsed = ok("PUT 2.=2:\nbare row");
        assert_eq!(
            parsed.edits[0],
            insert(Cursor::Before(2), "bare row", 1, true)
        );
        assert_eq!(parsed.warnings, [msg::BARE_BODY_AUTO_PIPED_WARNING]);

        let parsed = ok("2.=3:\n+x");
        assert_eq!(parsed.anchor_lines(), [2, 3]);
        assert_eq!(parsed.warnings, [msg::BARE_RANGE_AUTO_PUT_WARNING]);

        let parsed = ok("7:new text\n8:more");
        assert_eq!(
            parsed.edits[0],
            insert(Cursor::Before(7), "new text", 1, true)
        );
        assert_eq!(parsed.anchor_lines(), [7, 8]);
        assert_eq!(parsed.warnings, [msg::SNAPSHOT_ROWS_AUTO_PUT_WARNING]);
        assert!(err("7:a\n7:b").contains("name line 7"));

        let parsed = ok("PUT 2.=3:");
        assert_eq!(parsed.edits.len(), 2);
        assert_eq!(parsed.warnings, [msg::EMPTY_PUT_AUTO_CUT_WARNING]);

        let parsed = ok("PUT 2.=2:\n-old\n+new");
        assert_eq!(parsed.edits[0], insert(Cursor::Before(2), "new", 1, true));
        assert_eq!(parsed.warnings, [msg::DIFF_OLD_ROWS_IGNORED_WARNING]);

        let parsed = ok("PUT >2:\n- one\n- two");
        assert_eq!(parsed.edits.len(), 2);
        assert_eq!(parsed.warnings, [msg::MINUS_BULLET_AUTO_PIPED_WARNING]);

        let parsed = ok("PUT 2.=3:\n2:alpha\n3:beta");
        assert_eq!(parsed.edits[0], insert(Cursor::Before(2), "alpha", 1, true));

        let parsed = ok("PUT 1.=2:\n+a\nPUT 1.=2:\n+b");
        assert_eq!(parsed.edits[0], insert(Cursor::Before(1), "b", 3, true));
        assert_eq!(parsed.warnings, [msg::REPLACE_PAIR_COALESCED_WARNING]);

        let parsed = ok("[12 more lines in file. Use a.rs:40 to continue]\n…\nPUT 1.=1:\n+x");
        assert_eq!(parsed.warnings, [msg::READ_METADATA_IGNORED_WARNING]);

        let parsed = ok("PUT >1:\n+PUT 2.=2:");
        assert!(parsed.warnings[0].contains("is itself a valid hunk header"));

        assert!(ok("# a note\nPUT 1.=1:\n+x").warnings.is_empty());
    }

    fn sections(input: &str) -> Vec<Section> {
        split_sections(input, Path::new("/work")).unwrap_or_else(|e| panic!("{input:?}: {e}"))
    }

    #[test]
    fn sections_split_on_headers_and_tolerate_the_envelope() {
        let s = sections(
            "*** Begin Patch\n[a.rs#1a2b]\nPUT 1.=1:\n+x\n[sub/b.md#3C4D]\nCUT 2\n*** End Patch\nignored",
        );
        assert_eq!(s.len(), 2);
        assert_eq!(
            (s[0].path.as_str(), s[0].tag.as_deref()),
            ("a.rs", Some("1A2B"))
        );
        assert_eq!(s[0].diff, "PUT 1.=1:\n+x");
        assert_eq!(
            (s[1].path.as_str(), s[1].diff.as_str()),
            ("sub/b.md", "CUT 2")
        );
    }

    #[test]
    fn header_forms() {
        assert_eq!(sections("[/work/src/a.rs#1A2B]\nREM")[0].path, "src/a.rs");
        assert_eq!(
            sections("[*** Update File: a.rs#1A2B]\nREM")[0].path,
            "a.rs"
        );
        let s = sections("[a.rs]\nREM");
        assert_eq!((s[0].path.as_str(), s[0].tag.as_deref()), ("a.rs", None));
        let s = sections("[a.rs#TAG]\nREM");
        assert_eq!((s[0].path.as_str(), s[0].tag.as_deref()), ("a.rs", None));
        assert_eq!(sections("\n\n[a[0].rs#1A2B]\nREM")[0].path, "a[0].rs");
        let e = split_sections("PUT 1.=1:\n+x", Path::new("/w")).unwrap_err();
        assert!(e.contains("input must begin with \"[PATH#HASH]\""), "{e}");
        let e = split_sections("@@ -1,2 +1,2 @@\n", Path::new("/w")).unwrap_err();
        assert!(e.contains("File sections start with `[path#HASH]`"), "{e}");
        assert!(sections("[a.rs#1A2B]\n\n").is_empty());
        assert_eq!(
            first_header_path("[a.rs#1A2B]\n", Path::new("/w")).as_deref(),
            Some("a.rs")
        );
    }

    #[test]
    fn same_path_sections_merge() {
        let s = sections("[a#1A2B]\nPUT 1.=1:\n+x\n[a#1A2B]\nPUT 5.=5:\n+y");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].parse().unwrap().anchor_lines(), [1, 5]);
        let e = split_sections("[a#1A2B]\nREM\n[a#3C4D]\nREM", Path::new("/w")).unwrap_err();
        assert!(e.contains("Conflicting hashline snapshot tags for a: #1A2B and #3C4D"));
        let s = sections("[a#1A2B]\nCUT 1 @r\n[b#3C4D]\nPUT >1 @r\n[a#1A2B]\nCUT 3 @q");
        assert_eq!(s.len(), 2);
        assert!(s[0].parse().unwrap_err().contains("interleaved"));
        assert!(s[1].parse().is_ok());
    }

    #[test]
    fn crlf_patch_input() {
        let s = sections("[a.rs#1A2B]\r\nPUT 1.=1:\r\n+x\r\n");
        assert_eq!(
            s[0].parse().unwrap().edits[0],
            insert(Cursor::Before(1), "x", 1, true)
        );
    }
}
