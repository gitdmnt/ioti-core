//! Applying a parsed section to a file (omp `pi-edit/src/modes/hashline/{apply,clipboard,
//! recovery,patcher}.rs`): register resolution, the line splice, the stale-tag checks with
//! their recovery, and the seen-lines guard.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::diff;
use super::messages::{self as msg, MismatchDetails};
use super::parse::{Cursor, Edit, Parsed, PasteTarget, has_clipboard_edit};
use super::store::{Clipboard, EditStore, Snapshot, file_hash};

/// At most this many unseen lines are revealed inline in a rejection.
const SEEN_LINE_REVEAL_CAP: usize = 40;
/// Unseen lines longer than this are not revealed inline; the model reads them `:raw`.
const SEEN_LINE_REVEAL_MAX_COLUMNS: usize = 512;
const SHIFT_RESCUE_EVIDENCE_MIN_CHARS: usize = 8;

#[derive(Debug)]
pub enum EditError {
    /// The edit touches lines the model was never shown; several of these merge into one reply.
    Unseen(String),
    /// The edit was understood but refused (stale tag, out of range, no change, missing file).
    Rejected(String),
    /// Malformed input or an I/O failure.
    Other(String),
}

impl EditError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unseen(m) | Self::Rejected(m) | Self::Other(m) => m,
        }
    }
}

#[derive(Debug, Default)]
pub struct ApplyResult {
    pub text: String,
    pub first_changed_line: Option<u32>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Registers

fn describe_cut(start: u32, end: u32, register: Option<&str>) -> String {
    let span = if start == end {
        start.to_string()
    } else {
        format!("{start}.={end}")
    };
    match register {
        Some(register) => format!("CUT {span} @{register}"),
        None => format!("CUT {span}"),
    }
}

fn known_registers(clipboard: &Clipboard) -> Vec<&str> {
    let mut known: Vec<&str> = clipboard
        .named
        .iter()
        .flat_map(|named| named.keys().map(String::as_str))
        .collect();
    known.sort_unstable();
    known
}

fn read_register(
    register: Option<&str>,
    span: bool,
    clipboard: &mut Clipboard,
    line_num: u32,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>, EditError> {
    if let Some(register) = register {
        if let Some(lines) = clipboard.named.as_ref().and_then(|n| n.get(register)) {
            return Ok(lines.clone());
        }
        let known = known_registers(clipboard);
        if span {
            return Err(EditError::Other(format!(
                "line {line_num}: {}",
                msg::empty_register_span_paste_message(register, &known)
            )));
        }
        warnings.push(format!(
            "line {line_num}: {}",
            msg::empty_register_paste_warning(register, &known)
        ));
        return Ok(Vec::new());
    }
    let pending = clipboard.pending_anon_cuts.as_deref().unwrap_or_default();
    if pending.len() > 1 {
        return Err(EditError::Other(format!(
            "line {line_num}: {}",
            msg::ambiguous_anonymous_paste_message(pending)
        )));
    }
    let Some(lines) = clipboard.lines.clone() else {
        return Err(EditError::Other(format!(
            "line {line_num}: {}",
            msg::EMPTY_PASTE
        )));
    };
    clipboard.pending_anon_cuts = Some(Vec::new());
    Ok(lines)
}

/// Turn `Cut`/`Paste` into register writes and plain inserts/deletes, in patch order.
fn resolve_clipboard_edits(
    edits: &[Edit],
    file_lines: &[&str],
    clipboard: &mut Clipboard,
    warnings: &mut Vec<String>,
) -> Result<Vec<Edit>, EditError> {
    let mut resolved = Vec::with_capacity(edits.len());
    for edit in edits {
        match edit {
            Edit::Cut {
                start,
                end,
                register,
                line_num,
            } => {
                if *start == 0 || *end as usize > file_lines.len() {
                    return Err(EditError::Rejected(format!(
                        "line {line_num}: `{}` is out of range (file has {} lines).",
                        describe_cut(*start, *end, register.as_deref()),
                        file_lines.len()
                    )));
                }
                let captured: Vec<String> = file_lines[(*start - 1) as usize..*end as usize]
                    .iter()
                    .map(|line| line.to_string())
                    .collect();
                if let Some(register) = register {
                    clipboard
                        .named
                        .get_or_insert_default()
                        .insert(register.clone(), captured);
                } else {
                    clipboard.lines = Some(captured);
                    clipboard
                        .pending_anon_cuts
                        .get_or_insert_default()
                        .push(describe_cut(*start, *end, None));
                }
            }
            Edit::Paste {
                at,
                register,
                line_num,
            } => {
                let span = matches!(at, PasteTarget::Span(..));
                let lines =
                    read_register(register.as_deref(), span, clipboard, *line_num, warnings)?;
                match *at {
                    PasteTarget::Gap(cursor) => {
                        resolved.extend(lines.into_iter().map(|text| Edit::Insert {
                            cursor,
                            text,
                            line_num: *line_num,
                            replacement: false,
                        }));
                    }
                    PasteTarget::Span(start, end) => {
                        if start == 0 || end as usize > file_lines.len() {
                            let register = register
                                .as_ref()
                                .map(|r| format!(" @{r}"))
                                .unwrap_or_default();
                            return Err(EditError::Rejected(format!(
                                "line {line_num}: `PUT {start}.={end}{register}` is out of range \
                                 (file has {} lines).",
                                file_lines.len()
                            )));
                        }
                        resolved.extend(lines.into_iter().map(|text| Edit::Insert {
                            cursor: Cursor::Before(start),
                            text,
                            line_num: *line_num,
                            replacement: true,
                        }));
                        resolved.extend((start..=end).map(|line| Edit::Delete {
                            line,
                            line_num: *line_num,
                        }));
                    }
                }
            }
            other => resolved.push(other.clone()),
        }
    }
    Ok(resolved)
}

/// Check every paste has something to paste before any file is touched.
fn validate_clipboard_sequence(edits: &[Edit], clipboard: &Clipboard) -> Result<(), EditError> {
    let mut fork = clipboard.clone();
    for edit in edits {
        match edit {
            Edit::Cut {
                start,
                end,
                register,
                ..
            } => {
                if let Some(register) = register {
                    fork.named
                        .get_or_insert_default()
                        .insert(register.clone(), Vec::new());
                } else {
                    fork.lines = Some(Vec::new());
                    fork.pending_anon_cuts
                        .get_or_insert_default()
                        .push(describe_cut(*start, *end, None));
                }
            }
            Edit::Paste {
                at,
                register,
                line_num,
            } => {
                let span = matches!(at, PasteTarget::Span(..));
                read_register(
                    register.as_deref(),
                    span,
                    &mut fork,
                    *line_num,
                    &mut Vec::new(),
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The splice

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Before,
    Replacement,
    After,
    Delete,
}

/// Build the new text from the original lines and plain inserts/deletes. Everything is
/// addressed by original line numbers, so hunks do not shift each other.
fn materialize(original: &[&str], edits: &[Edit]) -> (String, Option<u32>) {
    let mut first = None;
    let mut bof: Vec<&str> = Vec::new();
    let mut eof: Vec<&str> = Vec::new();
    let mut anchored: Vec<(u32, Slot, &str)> = Vec::new();
    for edit in edits {
        match edit {
            Edit::Insert {
                cursor,
                text,
                replacement,
                ..
            } => match cursor {
                Cursor::Bof => bof.push(text.as_str()),
                Cursor::Eof => eof.push(text.as_str()),
                Cursor::After(line) => anchored.push((*line, Slot::After, text.as_str())),
                Cursor::Before(line) => {
                    let slot = if *replacement {
                        Slot::Replacement
                    } else {
                        Slot::Before
                    };
                    anchored.push((*line, slot, text.as_str()));
                }
            },
            Edit::Delete { line, .. } => anchored.push((*line, Slot::Delete, "")),
            Edit::Cut { .. } | Edit::Paste { .. } => {}
        }
    }
    anchored.sort_by_key(|&(line, ..)| line);
    let mut lines: Vec<&str> = Vec::with_capacity(original.len() + anchored.len());
    let mut copied = 0;
    for group in anchored.chunk_by(|a, b| a.0 == b.0) {
        let line = group[0].0;
        let index = (line - 1) as usize;
        let end = index.min(original.len());
        lines.extend_from_slice(&original[copied.min(end)..end]);
        let texts = |slot: Slot| group.iter().filter(move |e| e.1 == slot).map(|e| e.2);
        lines.extend(texts(Slot::Before));
        lines.extend(texts(Slot::Replacement));
        if !group.iter().any(|e| e.1 == Slot::Delete) {
            lines.push(original.get(index).copied().unwrap_or(""));
        }
        lines.extend(texts(Slot::After));
        copied = index + 1;
        first.get_or_insert(line);
    }
    if let Some(rest) = original.get(copied..) {
        lines.extend_from_slice(rest);
    }
    let empty = |lines: &[&str]| lines.len() == 1 && lines[0].is_empty();
    if !bof.is_empty() {
        if empty(&lines) {
            lines = bof;
        } else {
            lines.splice(0..0, bof);
        }
        first = Some(1);
    }
    if !eof.is_empty() {
        let at = if empty(&lines) {
            lines = eof;
            1
        } else {
            // Before the empty piece after a final newline, so the file keeps ending in one.
            let index = if lines.last().is_some_and(|l| l.is_empty()) {
                lines.len() - 1
            } else {
                lines.len()
            };
            lines.splice(index..index, eof);
            index + 1
        };
        first = Some(first.map_or(at as u32, |old: u32| old.min(at as u32)));
    }
    (lines.join("\n"), first)
}

/// Apply `edits` (original line numbers) to `text` (LF, no BOM).
// ponytail: omp also repairs body indentation, boundary echoes (a body restating the lines
// just outside its range) and landing positions with tree-sitter parse probes. None of that
// is ported: bodies are applied exactly as written.
pub fn apply_edits(
    text: &str,
    edits: &[Edit],
    clipboard: &mut Clipboard,
) -> Result<ApplyResult, EditError> {
    if edits.is_empty() {
        return Ok(ApplyResult {
            text: text.to_owned(),
            ..ApplyResult::default()
        });
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut warnings = Vec::new();
    let mut target = resolve_clipboard_edits(edits, &lines, clipboard, &mut warnings)?;
    // The empty piece after a final newline is not a line: deleting "it" is a no-op.
    if lines.len() > 1 && lines.last().is_some_and(|l| l.is_empty()) {
        let phantom = lines.len() as u32;
        target.retain(|e| !matches!(e, Edit::Delete { line, .. } if *line == phantom));
    }
    for edit in &target {
        let anchor = match edit {
            Edit::Delete { line, .. } => Some(*line),
            Edit::Insert {
                cursor: Cursor::Before(line) | Cursor::After(line),
                ..
            } => Some(*line),
            _ => None,
        };
        if let Some(line) = anchor
            && (line < 1 || line as usize > lines.len())
        {
            return Err(EditError::Rejected(format!(
                "Line {line} does not exist (file has {} lines)",
                lines.len()
            )));
        }
    }
    let (text, first_changed_line) = materialize(&lines, &target);
    Ok(ApplyResult {
        text,
        first_changed_line,
        warnings,
    })
}

// ---------------------------------------------------------------------------------------------
// Stale-tag recovery

/// Unchanged lines of `previous` mapped to their line number in `current`.
pub fn current_line_map(previous: &str, current: &str) -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let (mut previous_line, mut current_line) = (1u32, 1u32);
    for run in diff::line_runs_str(previous, current) {
        if run.added {
            current_line += run.count;
        } else if run.removed {
            previous_line += run.count;
        } else {
            for offset in 0..run.count {
                map.insert(previous_line + offset, current_line + offset);
            }
            previous_line += run.count;
            current_line += run.count;
        }
    }
    map
}

fn duplicated_values<'a>(lines: &[&'a str]) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    lines
        .iter()
        .copied()
        .filter(|line| !seen.insert(*line))
        .collect()
}

/// Every anchored line must survive unchanged, and a neighbor of its run must have moved with
/// it, so a remap never lands on a look-alike line elsewhere.
fn validate_context(
    previous: &str,
    current: &str,
    line_map: &HashMap<u32, u32>,
    edits: &[Edit],
) -> bool {
    let previous_lines: Vec<&str> = previous.split('\n').collect();
    let current_lines: Vec<&str> = current.split('\n').collect();
    let mut anchors: Vec<u32> = edits.iter().flat_map(Edit::anchors).collect();
    anchors.sort_unstable();
    anchors.dedup();
    let previous_duplicates = duplicated_values(&previous_lines);
    let current_duplicates = duplicated_values(&current_lines);
    for run in anchors.chunk_by(|a, b| *b == *a + 1) {
        let (start, end) = (run[0], run[run.len() - 1]);
        let before = (start > 1).then(|| start - 1);
        let after = ((end as usize) < previous_lines.len()).then(|| end + 1);
        for &line in run {
            let Some(&mapped) = line_map.get(&line) else {
                return false;
            };
            let value = |lines: &[&'_ str], n: u32| -> String {
                lines
                    .get((n - 1) as usize)
                    .copied()
                    .unwrap_or("")
                    .to_string()
            };
            let unique = !previous_duplicates.contains(value(&previous_lines, line).as_str())
                && !current_duplicates.contains(value(&current_lines, mapped).as_str());
            let offset = i64::from(mapped) - i64::from(line);
            let moved_with = |neighbor: Option<u32>| {
                neighbor.map(|n| {
                    line_map
                        .get(&n)
                        .is_some_and(|&v| i64::from(v) == i64::from(n) + offset)
                })
            };
            let (before_ok, after_ok) = (moved_with(before), moved_with(after));
            let ok = if unique {
                before_ok == Some(true) || after_ok == Some(true)
            } else {
                (before_ok.is_some() || after_ok.is_some())
                    && before_ok != Some(false)
                    && after_ok != Some(false)
            };
            if !ok {
                return false;
            }
        }
    }
    true
}

/// Re-anchor `edits` from `previous` onto `current`; all anchors must shift by one offset.
fn remap_edits(previous: &str, current: &str, edits: &[Edit]) -> Option<(Vec<Edit>, i64)> {
    let line_map = current_line_map(previous, current);
    if !validate_context(previous, current, &line_map, edits) {
        return None;
    }
    let mut offsets: Vec<i64> = Vec::new();
    let mut map = |line: u32| -> Option<u32> {
        let mapped = *line_map.get(&line)?;
        offsets.push(i64::from(mapped) - i64::from(line));
        Some(mapped)
    };
    let map_cursor = |cursor: Cursor, map: &mut dyn FnMut(u32) -> Option<u32>| {
        Some(match cursor {
            Cursor::Before(line) => Cursor::Before(map(line)?),
            Cursor::After(line) => Cursor::After(map(line)?),
            other => other,
        })
    };
    let mut remapped = Vec::with_capacity(edits.len());
    for edit in edits {
        remapped.push(match edit {
            Edit::Delete { line, line_num } => Edit::Delete {
                line: map(*line)?,
                line_num: *line_num,
            },
            Edit::Cut {
                start,
                end,
                register,
                line_num,
            } => {
                let mut mapped = Vec::new();
                for line in *start..=*end {
                    mapped.push(map(line)?);
                }
                Edit::Cut {
                    start: mapped[0],
                    end: mapped[mapped.len() - 1],
                    register: register.clone(),
                    line_num: *line_num,
                }
            }
            Edit::Paste {
                at,
                register,
                line_num,
            } => {
                let at = match *at {
                    PasteTarget::Span(start, end) => {
                        let mut mapped = Vec::new();
                        for line in start..=end {
                            mapped.push(map(line)?);
                        }
                        PasteTarget::Span(mapped[0], mapped[mapped.len() - 1])
                    }
                    PasteTarget::Gap(cursor) => PasteTarget::Gap(map_cursor(cursor, &mut map)?),
                };
                Edit::Paste {
                    at,
                    register: register.clone(),
                    line_num: *line_num,
                }
            }
            Edit::Insert {
                cursor,
                text,
                line_num,
                replacement,
            } => Edit::Insert {
                cursor: map_cursor(*cursor, &mut map)?,
                text: text.clone(),
                line_num: *line_num,
                replacement: *replacement,
            },
        });
    }
    let (&first, rest) = offsets.split_first()?;
    rest.iter()
        .all(|o| *o == first)
        .then_some((remapped, first))
}

/// The tag names an older snapshot of this file: when the anchored lines are unchanged since
/// then, re-anchor the edit onto the current text and apply it.
// ponytail: omp additionally refuses a shifted remap when tree-sitter says the enclosing
// scopes differ or when the body resembles the lines at the authored numbers more than the
// remapped ones (`context_preserved`, `aimed_at_authored_lines`). The unique-neighbor and
// single-offset checks above are kept; add those two if a remap ever lands wrong.
fn try_recover(
    snapshot: &Snapshot,
    current_text: &str,
    edits: &[Edit],
    clipboard: &mut Clipboard,
) -> Option<ApplyResult> {
    let (remapped, offset) = remap_edits(&snapshot.text, current_text, edits)?;
    let mut fork = clipboard.clone();
    let applied = apply_edits(current_text, &remapped, &mut fork).ok()?;
    if applied.text == current_text {
        return None;
    }
    if has_clipboard_edit(&remapped) {
        *clipboard = fork;
    }
    let mut warnings = vec![
        if offset != 0 {
            msg::RECOVERY_LINE_REMAP_WARNING
        } else if snapshot.is_head {
            msg::RECOVERY_EXTERNAL_WARNING
        } else {
            msg::RECOVERY_SESSION_CHAIN_WARNING
        }
        .to_owned(),
    ];
    warnings.extend(applied.warnings);
    Some(ApplyResult {
        text: applied.text,
        first_changed_line: applied.first_changed_line,
        warnings,
    })
}

// ---------------------------------------------------------------------------------------------
// Seen-lines guard

/// Record the lines a rejection displays as seen under the current text, so the retry the
/// rejection invites passes the guard. Returns the current tag.
fn record_reply_provenance(
    store: &EditStore,
    key: &Path,
    text: &str,
    displayed: impl FnOnce() -> Vec<u32>,
) -> String {
    let restricted = store
        .by_content(key, text)
        .is_none_or(|s| s.seen_lines.is_some_and(|seen| !seen.is_empty()));
    if !restricted {
        return store.record(key, text, None);
    }
    let mut lines = displayed();
    lines.push(0);
    store.record(key, text, Some(&lines))
}

/// The stale/unknown/missing tag rejection, with the anchored rows of the current file.
pub fn mismatch(
    display: &str,
    anchor_lines: &[u32],
    key: &Path,
    text: &str,
    expected: &str,
    store: &EditStore,
) -> EditError {
    let file_lines: Vec<&str> = text.split('\n').collect();
    let actual = record_reply_provenance(store, key, text, || {
        msg::anchored_context_lines(anchor_lines, file_lines.len())
            .into_iter()
            .collect()
    });
    let tag_origin_paths: Vec<String> = if expected.is_empty() {
        Vec::new()
    } else {
        store
            .paths_with_hash(expected)
            .into_iter()
            .filter(|path| path != key)
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    };
    EditError::Rejected(msg::format_mismatch_message(&MismatchDetails {
        path: display,
        expected,
        actual: &actual,
        file_lines: &file_lines,
        anchor_lines,
        hash_recognized: !expected.is_empty() && store.has_hash(key, expected),
        tag_origin_paths: &tag_origin_paths,
    }))
}

/// `(anchors, body)` of every `PUT N.=M:` replacement.
fn replace_groups(edits: &[Edit]) -> Vec<(Vec<u32>, Vec<&str>)> {
    let mut groups = Vec::new();
    let mut cursor = 0;
    while cursor < edits.len() {
        let mut body = Vec::new();
        while let Some(Edit::Insert {
            text,
            replacement: true,
            ..
        }) = edits.get(cursor)
        {
            body.push(text.as_str());
            cursor += 1;
        }
        let mut anchors = Vec::new();
        while let Some(Edit::Delete { line, .. }) = edits.get(cursor) {
            anchors.push(*line);
            cursor += 1;
        }
        if !body.is_empty() && !anchors.is_empty() {
            anchors.sort_unstable();
            groups.push((anchors, body));
        } else if body.is_empty() && anchors.is_empty() {
            cursor += 1;
        }
    }
    groups
}

/// For each line of `new_text`, the line of `old_text` it is an unchanged copy of.
fn shifted_images(old_text: &str, new_text: &str) -> Vec<Option<u32>> {
    let mut image = vec![None; new_text.split('\n').count()];
    for (old, new) in current_line_map(old_text, new_text) {
        if let Some(slot) = image.get_mut(new as usize - 1) {
            *slot = Some(old);
        }
    }
    image
}

/// Whether some retained version showed the model the line that is now `line` of `current`.
fn image_seen(versions: &[Snapshot], images: &[Option<Vec<Option<u32>>>], line: u32) -> bool {
    versions.iter().zip(images).any(|(version, image)| {
        let Some(seen) = version.seen_lines.as_ref() else {
            return false;
        };
        match image {
            None => seen.contains(&line),
            Some(image) => image
                .get(line as usize - 1)
                .copied()
                .flatten()
                .is_some_and(|source| seen.contains(&source)),
        }
    })
}

/// The trimmed content of `line` when it is long enough and unique in the file.
fn unique_evidence<'a>(current_lines: &[&'a str], line: u32) -> Option<&'a str> {
    let content = current_lines.get(line.checked_sub(1)? as usize)?.trim();
    if content.chars().count() < SHIFT_RESCUE_EVIDENCE_MIN_CHARS {
        return None;
    }
    (current_lines.iter().filter(|l| l.trim() == content).count() == 1).then_some(content)
}

/// `body_line` contains `evidence` as whole tokens (not glued into a longer identifier).
fn line_carries(body_line: &str, evidence: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let starts_ident = evidence.starts_with(ident);
    let ends_ident = evidence.ends_with(ident);
    body_line.match_indices(evidence).any(|(at, _)| {
        let before = body_line[..at].chars().next_back();
        let after = body_line[at + evidence.len()..].chars().next();
        !(starts_ident && before.is_some_and(ident)) && !(ends_ident && after.is_some_and(ident))
    })
}

/// The replacement body restates the first and last targeted lines, in order: the model is
/// editing what is really there, even though it never saw these line numbers.
fn body_targets(body: &[&str], current_lines: &[&str], first: u32, last: u32) -> bool {
    let Some(head) = unique_evidence(current_lines, first) else {
        return false;
    };
    let Some(head_at) = body.iter().position(|line| line_carries(line, head)) else {
        return false;
    };
    if first == last {
        return true;
    }
    let Some(tail) = unique_evidence(current_lines, last) else {
        return false;
    };
    body.iter()
        .rposition(|line| line_carries(line, tail))
        .is_some_and(|tail_at| tail_at >= head_at)
}

/// Unseen anchors of replacements whose body proves the target and whose lines were shown
/// under another line number in an earlier version (an edit above shifted them).
fn rescue_shifted_anchors(
    edits: &[Edit],
    store: &EditStore,
    key: &Path,
    current_text: &str,
    unseen: &[u32],
) -> BTreeSet<u32> {
    let current_lines: Vec<&str> = current_text.split('\n').collect();
    let versions: Vec<Snapshot> = store
        .versions(key)
        .into_iter()
        .filter(|v| v.seen_lines.as_ref().is_some_and(|s| !s.is_empty()))
        .collect();
    let images: Vec<Option<Vec<Option<u32>>>> = versions
        .iter()
        .map(|v| (&*v.text != current_text).then(|| shifted_images(&v.text, current_text)))
        .collect();
    let mut rescued = BTreeSet::new();
    for (anchors, body) in replace_groups(edits) {
        let group_unseen: Vec<u32> = anchors
            .into_iter()
            .filter(|line| unseen.contains(line))
            .collect();
        let (Some(&first), Some(&last)) = (group_unseen.first(), group_unseen.last()) else {
            continue;
        };
        if body_targets(&body, &current_lines, first, last)
            && group_unseen
                .iter()
                .all(|line| image_seen(&versions, &images, *line))
        {
            rescued.extend(group_unseen);
        }
    }
    rescued
}

/// Anchored lines wider than the display cap, which `read` cuts and so never shows in full.
fn possibly_cut_anchors(anchor_lines: &[u32], text: &str, max_columns: usize) -> Vec<u32> {
    let lines: Vec<&str> = text.split('\n').collect();
    anchor_lines
        .iter()
        .copied()
        .filter(|&n| {
            lines
                .get((n as usize).wrapping_sub(1))
                .is_some_and(|l| l.len() > max_columns)
        })
        .collect()
}

/// Reject edits anchored on lines of `text` (the tagged snapshot) the model was never shown.
/// `current` is the live text when it differs from the snapshot (a stale tag being recovered).
#[allow(clippy::too_many_arguments)]
fn assert_seen_lines(
    display: &str,
    parsed: &Parsed,
    expected: &str,
    key: &Path,
    store: &EditStore,
    text: &str,
    current: Option<&str>,
    max_columns: usize,
) -> Result<(), EditError> {
    let guarded = parsed.anchor_lines();
    let Some(snapshot) = store.by_content(key, text) else {
        // Unknown content (tag from before a restart, or a file too large to snapshot): only
        // lines the display would have cut are refused.
        let wide = possibly_cut_anchors(&guarded, text, max_columns);
        if wide.is_empty() {
            return Ok(());
        }
        return Err(EditError::Unseen(msg::unverified_wide_lines_message(
            display, &wide,
        )));
    };
    let Some(seen) = snapshot.seen_lines.filter(|seen| !seen.is_empty()) else {
        return Ok(());
    };
    // Lines past the end are left to the bounds check, whose message says what is wrong.
    let line_count = snapshot.text.split('\n').count();
    let mut unseen: Vec<u32> = guarded
        .iter()
        .copied()
        .filter(|line| !seen.contains(line) && *line as usize <= line_count)
        .collect();
    if unseen.is_empty() {
        return Ok(());
    }
    let rescued = rescue_shifted_anchors(&parsed.edits, store, key, text, &unseen);
    unseen.retain(|line| !rescued.contains(line));
    if unseen.is_empty() {
        return Ok(());
    }
    let source: Vec<&str> = snapshot.text.split('\n').collect();
    let content = |line: u32| source.get((line as usize).wrapping_sub(1)).copied();
    let stale = |raw: bool| {
        let current = current?;
        let map = current_line_map(text, current);
        let Some(live) = unseen
            .iter()
            .map(|line| map.get(line).copied())
            .collect::<Option<Vec<u32>>>()
        else {
            return Some(mismatch(display, &guarded, key, current, expected, store));
        };
        let live_tag = record_reply_provenance(store, key, current, || {
            guarded
                .iter()
                .filter(|line| !unseen.contains(line))
                .filter_map(|line| map.get(line).copied())
                .collect()
        });
        Some(EditError::Unseen(msg::stale_unseen_lines_message(
            display, &unseen, expected, &live, &live_tag, raw,
        )))
    };
    if unseen
        .iter()
        .filter_map(|&line| content(line))
        .any(|value| value.chars().count() > SEEN_LINE_REVEAL_MAX_COLUMNS)
    {
        return Err(stale(true).unwrap_or_else(|| {
            EditError::Unseen(msg::wide_unseen_lines_message(display, &unseen))
        }));
    }
    let revealed: Vec<(u32, String)> = unseen
        .iter()
        .take(SEEN_LINE_REVEAL_CAP)
        .filter_map(|&line| Some((line, content(line)?.to_owned())))
        .collect();
    let truncated = unseen.len() > revealed.len();
    if truncated && let Some(error) = stale(false) {
        return Err(error);
    }
    if !truncated {
        // The rejection shows these lines, so the same edit passes on a straight retry.
        let lines: Vec<u32> = revealed.iter().map(|(line, _)| *line).collect();
        store.record_seen_lines(key, expected, &lines);
    }
    Err(EditError::Unseen(msg::unseen_lines_message(
        display, &unseen, expected, &revealed, truncated,
    )))
}

fn has_anchor_scoped_edit(edits: &[Edit]) -> bool {
    edits.iter().any(|edit| !edit.anchors().is_empty())
}

/// Apply one section to the live text `normalized` of its file. `seen_line_guard` carries the
/// display column cap when the seen-lines guard is on.
#[allow(clippy::too_many_arguments)]
pub fn apply_with_recovery(
    display: &str,
    tag: &str,
    parsed: &Parsed,
    edits: &[Edit],
    key: &Path,
    normalized: &str,
    clipboard: &mut Clipboard,
    store: &EditStore,
    seen_line_guard: Option<usize>,
) -> Result<ApplyResult, EditError> {
    let reject = || mismatch(display, &parsed.anchor_lines(), key, normalized, tag, store);
    validate_clipboard_sequence(edits, clipboard)?;
    // The 4 hex digits can match by chance: when this store issued the tag, the content it
    // was issued for must be the current one, or the tag is stale.
    if file_hash(normalized).eq_ignore_ascii_case(tag)
        && store.tag_names_content(key, tag, normalized) != Some(false)
    {
        if let Some(max_columns) = seen_line_guard {
            assert_seen_lines(
                display,
                parsed,
                tag,
                key,
                store,
                normalized,
                None,
                max_columns,
            )?;
        }
        return apply_edits(normalized, edits, clipboard);
    }
    if edits.is_empty() {
        return Err(reject());
    }
    if !has_anchor_scoped_edit(edits) {
        let mut result = apply_edits(normalized, edits, clipboard)?;
        result
            .warnings
            .insert(0, msg::HEADTAIL_DRIFT_WARNING.to_owned());
        return Ok(result);
    }
    let Some(snapshot) = store.by_hash(key, tag) else {
        return Err(reject());
    };
    let Some(recovered) = try_recover(&snapshot, normalized, edits, clipboard) else {
        return Err(reject());
    };
    if let Some(max_columns) = seen_line_guard {
        assert_seen_lines(
            display,
            parsed,
            tag,
            key,
            store,
            &snapshot.text,
            Some(normalized),
            max_columns,
        )?;
    }
    Ok(recovered)
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_patch;
    use super::*;

    fn apply(text: &str, patch: &str) -> String {
        let parsed = parse_patch(patch).unwrap();
        apply_edits(text, &parsed.edits, &mut Clipboard::default())
            .unwrap_or_else(|e| panic!("{patch}: {}", e.message()))
            .text
    }

    #[test]
    fn splice_uses_original_line_numbers_for_every_hunk() {
        let text = "a\nb\nc\nd\ne\n";
        assert_eq!(apply(text, "PUT 2.=3:\n+B\n+B2\n+C"), "a\nB\nB2\nC\nd\ne\n");
        assert_eq!(
            apply(text, "PUT 4.=4:\n+D\nPUT <2:\n+x\nPUT >1:\n+y\nCUT 5"),
            "a\ny\nx\nb\nc\nD\n"
        );
        assert_eq!(
            apply(text, "PUT <1:\n+top\nPUT >$:\n+end"),
            "top\na\nb\nc\nd\ne\nend\n"
        );
        assert_eq!(apply("a\nb", "PUT >$:\n+end"), "a\nb\nend");
        assert_eq!(apply("", "PUT >$:\n+only"), "only");
        assert_eq!(apply("", "PUT <1:\n+only"), "only");
        assert_eq!(apply(text, "CUT 1.=5"), "");
    }

    #[test]
    fn first_changed_line_and_bounds() {
        let parsed = parse_patch("PUT 3.=3:\n+C").unwrap();
        let out = apply_edits("a\nb\nc", &parsed.edits, &mut Clipboard::default()).unwrap();
        assert_eq!(out.first_changed_line, Some(3));
        let parsed = parse_patch("PUT 9.=9:\n+x").unwrap();
        let err = apply_edits("a\nb\nc", &parsed.edits, &mut Clipboard::default()).unwrap_err();
        assert_eq!(err.message(), "Line 9 does not exist (file has 3 lines)");
    }

    #[test]
    fn registers_move_lines() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(apply(text, "CUT 1.=2\nPUT >4"), "c\nd\na\nb\n");
        assert_eq!(apply(text, "CUT 4 @x\nPUT 1.=2 @x"), "d\nc\n");
        assert_eq!(
            apply(text, "CUT 2 @x\nPUT <1 @x\nPUT >$ @x"),
            "b\na\nc\nd\nb\n"
        );

        let fail = |patch: &str| {
            let parsed = parse_patch(patch).unwrap();
            let mut clipboard = Clipboard::default();
            validate_clipboard_sequence(&parsed.edits, &clipboard)
                .and_then(|()| apply_edits(text, &parsed.edits, &mut clipboard))
                .unwrap_err()
                .message()
                .to_owned()
        };
        assert!(fail("PUT >1").contains("Nothing to paste"));
        assert!(
            fail("CUT 1\nCUT 2\nPUT >4").contains("2 unlabeled `CUT`s are pending (CUT 1, CUT 2)")
        );
        assert!(fail("PUT 1.=2 @nope").contains("`@nope` is empty"));
        assert!(fail("CUT 9").contains("`CUT 9` is out of range (file has 5 lines)"));

        let parsed = parse_patch("PUT >1 @nope").unwrap();
        let out = apply_edits(text, &parsed.edits, &mut Clipboard::default()).unwrap();
        assert_eq!(out.text, text);
        assert!(out.warnings[0].contains("`@nope` was empty"));
    }

    #[test]
    fn remap_follows_a_shift_and_refuses_changed_or_ambiguous_anchors() {
        let previous = "one\ntwo\nthree\nfour\nfive";
        let shifted = "zero\none\ntwo\nthree\nfour\nfive";
        let edits = parse_patch("PUT 3.=3:\n+THREE").unwrap().edits;
        let (remapped, offset) = remap_edits(previous, shifted, &edits).unwrap();
        assert_eq!(offset, 1);
        assert_eq!(
            remapped[1],
            Edit::Delete {
                line: 4,
                line_num: 1
            }
        );
        // The anchored line itself changed.
        assert!(remap_edits(previous, "one\ntwo\nTHREE!\nfour\nfive", &edits).is_none());
        // Anchors that moved by different offsets.
        let two = parse_patch("PUT 1.=1:\n+ONE\nPUT 5.=5:\n+FIVE")
            .unwrap()
            .edits;
        assert!(remap_edits(previous, "one\ntwo\nnew\nthree\nfour\nfive", &two).is_none());
        // Unchanged elsewhere: offset 0.
        let (_, offset) = remap_edits(previous, "one\ntwo\nthree\nfour\nFIVE", &edits).unwrap();
        assert_eq!(offset, 0);
    }

    #[test]
    fn body_targets_needs_substantial_unique_token_bounded_content() {
        let file = [
            "let v0060 = 60;",
            "}",
            "foo(bar);",
            "dup_line();",
            "dup_line();",
        ];
        assert!(body_targets(
            &["let v0060 = 60; // replay edit"],
            &file,
            1,
            1
        ));
        assert!(!body_targets(&["let v0058 = 58; // edit"], &file, 1, 1));
        assert!(!body_targets(
            &["let v0060 = 600;"],
            &["let v0060 = 60"],
            1,
            1
        ));
        assert!(!body_targets(&["}", "x();"], &file, 2, 2));
        assert!(!body_targets(&["dup_line(); // edit"], &file, 4, 4));
        let file = [
            "let v0001 = 1;",
            "let v0002 = 2;",
            "let v0003 = 3;",
            "let v0004 = 4;",
        ];
        assert!(body_targets(
            &["let v0001 = 1;", "let v0004 = 4; // edit"],
            &file,
            1,
            4
        ));
        assert!(!body_targets(
            &["let v0004 = 4;", "let v0001 = 1;"],
            &file,
            1,
            4
        ));
    }
}
