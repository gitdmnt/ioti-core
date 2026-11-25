//! Model-facing texts of the hashline edit tool, verbatim from omp
//! (`pi-edit/src/modes/hashline/messages.rs`, `mismatch.rs`, `patcher.rs`) so the recovery
//! advice the model reads is the one omp tuned.

use std::collections::BTreeSet;
use std::fmt::Write;

pub const HASH_EXAMPLE: &str = "1A2B";
pub const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub const END_PATCH_MARKER: &str = "*** End Patch";
pub const ABORT_MARKER: &str = "*** Abort";
/// Unchanged lines shown around an anchor in a rejection.
const MISMATCH_CONTEXT: u32 = 2;

pub fn json_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

pub fn anchored_context_lines(anchor_lines: &[u32], line_count: usize) -> BTreeSet<u32> {
    let mut display = BTreeSet::new();
    for &line in anchor_lines {
        if line < 1 || line as usize > line_count {
            continue;
        }
        let lo = line.saturating_sub(MISMATCH_CONTEXT).max(1);
        let hi = (line + MISMATCH_CONTEXT).min(line_count as u32);
        display.extend(lo..=hi);
    }
    display
}

/// The anchored lines (`*N:text`) with two lines of context (` N:text`), `...` between groups.
pub fn format_anchored_context(anchor_lines: &[u32], file_lines: &[&str]) -> Vec<String> {
    let display = anchored_context_lines(anchor_lines, file_lines.len());
    let mut rows = Vec::new();
    let mut previous: Option<u32> = None;
    for &line in &display {
        if previous.is_some_and(|p| line > p + 1) {
            rows.push("...".to_string());
        }
        previous = Some(line);
        let marker = if anchor_lines.contains(&line) {
            "*"
        } else {
            " "
        };
        rows.push(format!(
            "{marker}{line}:{}",
            file_lines[(line - 1) as usize]
        ));
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeOp {
    Replace,
    Cut,
}

pub fn invalid_absolute_range_message(
    patch_line: u32,
    start: u32,
    end: u32,
    op: RangeOp,
    register: Option<&str>,
) -> String {
    let suffix = register.map(|r| format!(" @{r}")).unwrap_or_default();
    let form = |range: String| match op {
        RangeOp::Replace if register.is_some() => format!("PUT {range}{suffix}"),
        RangeOp::Replace => format!("PUT {range}:"),
        RangeOp::Cut => format!("CUT {range}{suffix}"),
    };
    let mut message = format!(
        "line {patch_line}: Invalid absolute range: start {start}, end {end}. The value after `.=` \
         is an absolute source line, not a line count or replacement length. For one line use `{}`.",
        form(start.to_string())
    );
    if let Some(counted_end) = start.checked_add(end).and_then(|s| s.checked_sub(1))
        && counted_end >= start
    {
        let _ = write!(
            message,
            " For {end} lines starting at {start}, use `{}`.",
            form(format!("{start}.={counted_end}"))
        );
    }
    message
}

pub const REPLACE_PAIR_COALESCED_WARNING: &str = "Multiple hunks targeted the same exact range; kept only the last. Issue one `PUT` or `CUT` hunk per range.";
pub const BARE_BODY_AUTO_PIPED_WARNING: &str =
    "Auto-prefixed bare body row(s) with `+`. Body rows must be `+TEXT` literal lines.";
pub const SNAPSHOT_ROWS_AUTO_PUT_WARNING: &str = "Recovered top-level `N:TEXT` snapshot row(s) as single-line `PUT N.=N:` replacements. Use explicit `PUT` headers for reliable edits.";
pub const BARE_RANGE_AUTO_PUT_WARNING: &str =
    "Recovered a bare `N.=M:` header as `PUT N.=M:`. Prefix replacement ranges with `PUT`.";
pub const READ_METADATA_IGNORED_WARNING: &str =
    "Ignored copied read-output elision row(s). Re-read elided ranges before editing them.";
pub const EMPTY_PUT_AUTO_CUT_WARNING: &str =
    "Interpreted an empty `PUT` body as deletion. Use `CUT N.=M` for bodyless deletes.";
pub const CUT_COLON_IGNORED_WARNING: &str =
    "Ignored a trailing `:` on bodyless `CUT`. Prefer `CUT N.=M` without a colon.";
pub const MINUS_BULLET_AUTO_PIPED_WARNING: &str = "Auto-prefixed bare `- ` bullet row(s) as literal content. `-` rows never remove lines — the range does that; always prefix literal body rows with `+`: `+- item`.";
pub const DIFF_OLD_ROWS_IGNORED_WARNING: &str = "Ignored unified-diff `-old` row(s); the range already removes old content, so only `+new` rows were kept.";
pub const MINUS_ROW_REJECTED: &str = "`-` rows are not valid; the range already names the lines being changed. For Markdown bullets or other literal `-` lines, prefix the literal row with `+`: `+- item`.";
pub const BLOCK_RESOLVER_UNAVAILABLE: &str = "Block locators (`N*` in `PUT N*:`, `PUT >N*`, `CUT N*`) are not available here (no block resolver configured). Use a concrete line range.";
pub const REM_TAKES_NO_BODY: &str = "`REM` deletes the whole file and takes no body rows or line ops. Issue it alone under the header.";
pub const MOVE_TAKES_NO_BODY: &str = "`MV DEST` does not take body rows. Put line edits above the `MV` row; the destination path follows `MV` on the same line.";
pub const CUT_TAKES_NO_BODY: &str = "`CUT` deletes (and captures) the named lines and takes no body rows. To write new content, use `PUT N.=M:` with `+TEXT` rows.";
pub const COLON_ON_REGISTER_PUT: &str = "`PUT … @name` pastes the register and never takes `:` — the colon promises body rows. Drop the colon (`PUT >40 @name`), or drop `@name` and write `+TEXT` body rows.";
pub const REGISTER_PUT_TAKES_NO_BODY: &str = "A register `PUT` pastes captured lines and takes no `+` body rows. To write literal text, drop the `@name` and use `PUT …:` with body rows.";
pub const COLONLESS_PUT_TAKES_NO_BODY: &str = "`PUT` without `:` is clipboard-backed and takes no body rows. Add `:` after the locator to write literal content (`PUT >40:` then `+TEXT` rows).";
pub const COLONLESS_SPAN_PUT: &str = "Colonless `PUT` is clipboard-backed, and span targets need a named register (`PUT 5.=9 @name`); the anonymous register pastes only at gaps (`PUT >40`). To write literal content, add `:` and `+TEXT` body rows.";
pub const EMPTY_PASTE: &str = "Nothing to paste: no unlabeled `CUT` precedes this `PUT` in this call, and the anonymous register never carries across calls. Put `CUT N.=M` above it, or use named registers (`CUT … @name` → `PUT … @name`) for cross-call moves.";
pub const CLIPBOARD_INTERLEAVED_SECTIONS: &str = "`CUT`/register-`PUT` ops cannot be used in a file whose sections are interleaved with another file's: same-path sections merge into the first occurrence, which would reorder the register sequence. Keep each file's ops under ONE `[path#TAG]` header.";
pub const EMPTY_INSERT: &str = "`PUT <N:` / `PUT >N:` promises body rows and got none. Write `+TEXT` rows, or drop the `:` to paste a register (`PUT >N` = anonymous, `PUT >N @name` = named).";
pub const RECOVERY_EXTERNAL_WARNING: &str = "Recovered from a stale file hash using a previous read snapshot (file changed externally between read and edit).";
pub const RECOVERY_SESSION_CHAIN_WARNING: &str = "Recovered from a stale file hash using an earlier in-session snapshot (a prior edit in this session advanced the hash).";
pub const RECOVERY_LINE_REMAP_WARNING: &str = "Recovered by remapping stale line anchors to unchanged current lines (file changed since the tagged read). Verify the diff matches your intent.";
pub const HEADTAIL_DRIFT_WARNING: &str = "Applied the `PUT <1:`/`PUT >$:` edit despite a stale snapshot tag (file changed since your read) — head/tail position is content-independent. Re-read if the drift was unexpected.";

pub fn repeated_snapshot_row_message(line: u32) -> String {
    format!(
        "two or more pasted `{line}:TEXT` read-output rows name line {line}. Such rows are recovered \
         as single-line `PUT {line}.={line}:` replacements, so repeating a number would keep only \
         the last row and drop the rest. Write the hunk explicitly: one `PUT {line}.=M:` header \
         covering exactly the lines that change, followed by `+TEXT` body rows holding their \
         complete final content."
    )
}

pub fn literal_op_row_warning(line: u32, text: &str) -> String {
    format!(
        "line {line}: body row `+{text}` is itself a valid hunk header, so it was inserted into the \
         file as literal text rather than executed. Ops are never `+`-prefixed — drop the `+` to \
         run it, and re-issue if this line landed in the file by mistake."
    )
}

fn available(base: String, known: &[&str]) -> String {
    if known.is_empty() {
        return base;
    }
    let list: Vec<String> = known.iter().map(|k| format!("`@{k}`")).collect();
    format!("{base} Available registers: {}.", list.join(", "))
}

pub fn empty_register_paste_warning(name: &str, known: &[&str]) -> String {
    available(
        format!(
            "`@{name}` was empty — no `CUT … @{name}` precedes this op in this call and no persisted \
             register has that name — so nothing was pasted."
        ),
        known,
    )
}

pub fn empty_register_span_paste_message(name: &str, known: &[&str]) -> String {
    available(
        format!(
            "`@{name}` is empty — no `CUT … @{name}` precedes this op in this call and no persisted \
             register has that name — so pasting it over a range would delete those lines and \
             write nothing back. Capture the register first (`CUT … @{name}`), or use `CUT` if \
             deleting the range is what you meant."
        ),
        known,
    )
}

pub fn ambiguous_anonymous_paste_message(pending: &[String]) -> String {
    format!(
        "{} unlabeled `CUT`s are pending ({}) — an unlabeled paste cannot tell which one you meant. \
         Label the moves (`CUT … @name` → `PUT … @name`), or keep at most one unlabeled `CUT` \
         before each unlabeled paste.",
        pending.len(),
        pending.join(", ")
    )
}

pub fn path_recovered_from_tag_message(authored: &str, resolved: &str, tag: &str) -> String {
    format!(
        "Path \"{authored}\" does not exist; matched its filename and snapshot tag #{tag} to \
         {resolved} (read earlier this session). Anchor future edits on [{resolved}#TAG]."
    )
}

/// `5-7, 10` for the given line numbers.
pub fn format_line_ranges(lines: &[u32]) -> String {
    let sorted: Vec<u32> = lines
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        while i + 1 < sorted.len() && sorted[i + 1] == sorted[i] + 1 {
            i += 1;
        }
        parts.push(if start == sorted[i] {
            start.to_string()
        } else {
            format!("{start}-{}", sorted[i])
        });
        i += 1;
    }
    parts.join(", ")
}

pub fn wide_unseen_lines_message(path: &str, unseen: &[u32]) -> String {
    let ranges = format_line_ranges(unseen);
    let selector = ranges.replace(", ", ",");
    format!(
        "This edit anchors to lines {ranges} of {path} that were not fully displayed. Read \
         `{path}:{selector}:raw` for their full content, then re-issue the edit."
    )
}

pub fn unverified_wide_lines_message(path: &str, wide: &[u32]) -> String {
    let ranges = format_line_ranges(wide);
    let selector = ranges.replace(", ", ",");
    format!(
        "This edit anchors to lines {ranges} of {path}, which exceed the display column cap, and no \
         retained read shows them in full. Read `{path}:{selector}:raw` for their full content, \
         then re-issue the edit."
    )
}

/// `revealed` are the unseen lines' actual content; `truncated` when only the first ones fit.
pub fn unseen_lines_message(
    path: &str,
    unseen: &[u32],
    tag: &str,
    revealed: &[(u32, String)],
    truncated: bool,
) -> String {
    let ranges = format_line_ranges(unseen);
    let selector = ranges.replace(", ", ",");
    let header = format!(
        "This edit anchors to lines {ranges} of {path} that [{path}#{tag}] never displayed (it \
         showed a partial range, a search hit, or a folded summary)."
    );
    if revealed.is_empty() {
        return format!(
            "{header} Re-read them in full first with a ranged read like `{path}:{selector}` — it \
             skips summarization and mints a fresh tag (a plain re-read just re-folds them) — \
             then re-issue the edit."
        );
    }
    let preview = revealed
        .iter()
        .map(|(line, text)| format!("  {line}:{text}"))
        .collect::<Vec<_>>()
        .join("\n");
    if truncated {
        return format!(
            "{header} Preview of the actual file content at the first {} unseen \
             line(s):\n{preview}\nThe range exceeds the inline preview cap — re-read the remainder \
             with `{path}:{selector}` before re-issuing the edit.",
            revealed.len()
        );
    }
    format!(
        "{header} Actual file content at those lines:\n{preview}\nVerify the content matches what \
         you intend to touch, then re-issue the edit with the same [path#tag] header — a straight \
         retry now succeeds without a re-read. If the content does NOT match, fix your line numbers."
    )
}

pub fn stale_unseen_lines_message(
    path: &str,
    unseen: &[u32],
    tag: &str,
    live_lines: &[u32],
    live_tag: &str,
    raw: bool,
) -> String {
    let ranges = format_line_ranges(unseen);
    let live_ranges = format_line_ranges(live_lines);
    let selector = live_ranges.replace(", ", ",");
    let raw = if raw { ":raw" } else { "" };
    let live_header = format!("[{path}#{live_tag}]");
    format!(
        "This edit anchors to lines {ranges} of {path} that [{path}#{tag}] never displayed in full. \
         The file has changed since that tag: those lines are now lines {live_ranges}, under \
         {live_header}. Read `{path}:{selector}{raw}` for their full content, then re-issue the \
         edit under {live_header} with current line numbers."
    )
}

pub struct MismatchDetails<'a> {
    pub path: &'a str,
    pub expected: &'a str,
    pub actual: &'a str,
    pub file_lines: &'a [&'a str],
    pub anchor_lines: &'a [u32],
    /// The tag names an older snapshot of this file from this conversation.
    pub hash_recognized: bool,
    /// Other files this conversation saw under the tag.
    pub tag_origin_paths: &'a [String],
}

pub fn format_mismatch_message(d: &MismatchDetails<'_>) -> String {
    let path = d.path;
    let context = format_anchored_context(d.anchor_lines, d.file_lines);
    let mut lines = if d.hash_recognized && d.expected.eq_ignore_ascii_case(d.actual) {
        vec![
            format!("Edit rejected for {path}: file changed between read and edit."),
            format!(
                "Section is bound to #{0}; the current file still hashes to #{0}, but its content \
                 is not the one that tag was issued for (the 4 hex digits matched by chance, or \
                 only trailing whitespace changed). If the rows below are the ones you mean, \
                 resend the edit under #{0}; otherwise re-read the file with `read` before \
                 retrying.",
                d.actual
            ),
        ]
    } else if d.hash_recognized {
        vec![
            format!("Edit rejected for {path}: file changed between read and edit."),
            format!(
                "Section is bound to #{}, but the current file hashes to #{}. If a prior edit in this \
                 session modified this file, copy the [path#newhash] header from that edit's \
                 response; otherwise re-read the file with `read` to refresh the tag before retrying.",
                d.expected, d.actual
            ),
        ]
    } else {
        let mut lines = vec![if d.expected.is_empty() {
            format!(
                "Edit rejected for {path}: the header needs this file's current tag, #{}.",
                d.actual
            )
        } else {
            format!(
                "Edit rejected for {path}: hash #{} is not from this session.",
                d.expected
            )
        }];
        for origin in d.tag_origin_paths {
            lines.push(format!(
                "Hash #{} was issued in this session for {origin}.",
                d.expected
            ));
        }
        lines.push(if !context.is_empty() && d.tag_origin_paths.is_empty() {
            format!(
                "The current file hashes to #{0}. If the rows below are the ones you mean, resend \
                 the edit under #{0}; otherwise re-read the file with `read` and copy its \
                 [path#tag] header verbatim.",
                d.actual
            )
        } else {
            format!(
                "The current file hashes to #{}. Re-read the file with `read` and copy its \
                 [path#tag] header verbatim.",
                d.actual
            )
        });
        lines
    };
    if !context.is_empty() {
        lines.push(String::new());
        lines.extend(context);
    }
    lines.join("\n")
}

pub fn format_header_only_message(path: &str, actual: &str) -> String {
    format!(
        "Edit rejected for {path}: no ops follow the header; put them under this file's current \
         tag, #{actual}."
    )
}

pub fn no_change_diagnostic(path: &str) -> String {
    format!(
        "Edits to {path} parsed and applied cleanly, but produced no change: your body row(s) are \
         byte-identical to the file at the targeted lines. The bug is somewhere else — re-read the \
         file before issuing another edit. Do NOT widen the payload or add lines; verify the \
         anchor first."
    )
}

pub fn no_change_loop_diagnostic(path: &str, count: u32) -> String {
    format!(
        "STOP. Edits to {path} have been a byte-identical no-op {count} times in a row — the patch \
         body matches the file at the targeted lines and the soft hint did not break the cycle. \
         Cease re-issuing this payload. Either the intended change is already on disk (move on), \
         or your anchor is wrong (re-read the file with `read` to observe the current line numbers \
         and tag, then author a different edit). This exact payload will keep being rejected until \
         it changes."
    )
}

pub fn file_not_found(path: &str) -> String {
    format!("File not found: {path}. Use the write tool to create new files.")
}
