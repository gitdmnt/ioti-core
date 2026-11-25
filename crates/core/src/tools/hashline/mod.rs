//! The hashline edit engine, ported from omp (oh-my-pi 18.22.0, `crates/pi-edit`, hashline
//! mode). `read` shows a file as `[PATH#TAG]` plus `LINE:TEXT` rows and records the snapshot;
//! `edit` takes a patch of `PUT`/`CUT`/`REM`/`MV` ops addressed by those line numbers and
//! bound to the tag. A stale tag is rejected (or recovered when the anchored lines are
//! provably unchanged), and edits anchored on lines the model was never shown are refused.
//!
//! Not ported (see the `ponytail:` notes): syntax-block locators (`PUT N*`), the tree-sitter
//! backed body repairs, LSP diagnostics, notebooks and internal URLs.

mod apply;
mod diff;
mod messages;
mod parse;
mod store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use apply::{EditError, apply_with_recovery, mismatch};
use parse::{FileOp, Section};
use store::{Clipboard, payload_hash, seen_lines_from_body};

pub use store::{EditStore, MAX_TAGGED_FILE_BYTES, file_hash, for_thread};

/// omp `prompts/hashline.md`, minus the block (`N*`) operations.
pub const DESCRIPTION: &str = "Hashline patches existing files; new files: `write`. Each file: `[PATH#TAG]`, `TAG` required 4-hex snapshot from latest `read`/`grep`. Numbers: original `LINE:TEXT`, never hunk-shifted.

<ops>
`PUT N.=M:` replace inclusive N–M with `+` body (`N.=N` for one line).
`PUT <N:`/`PUT >N:` insert before/after N (`<1` head, `>$` tail).
`CUT N.=M` delete and capture, optionally as `@name`.
`PUT <N @name`/`PUT >N @name` paste at gap (omit name for anonymous CUT); `PUT N.=M @name` paste over range (name REQUIRED). Register pastes have NO body; named registers persist across calls.
`REM` delete file; `MV DEST` rename after prior edits (quote spaced paths).
</ops>

<rules>
- `:` ops only: body rows `+TEXT` verbatim incl. indent; lone `+` blank. Literal `- item`/`+ item` → `+- item`/`++ item`. NEVER `-`/bare context. Body length independent of range; delete with CUT, not empty PUT.
- Touch displayed changed lines only; `…` and out-of-window lines UNSEEN. Re-read first. Tight ranges: split nonadjacent changes; NEVER include keepers or start/end mid-expression/block. Pure addition uses gap PUT.
- NEVER restyle unrelated code. After EVERY edit tag/numbers change: use edit response or fresh `read`; stale tag/surprise → STOP, re-read.
</rules>

<example>
```
[greet.py#A1B2]
PUT 1.=2:
+@cache
+def greet(name):
+    print(name)
[PLAN.md#3C4D]
PUT >2:
+- task
```
Cross-file move: `CUT 1.=9 @fn` in source, then `PUT <1 @fn` in destination section.
</example>";

/// Lines longer than this are cut in `read` output (omp `DEFAULT_MAX_COLUMN`) and therefore
/// never count as seen; read them with `:raw` before editing.
pub const MAX_COLUMNS: usize = 512;
/// Rows kept at each end of a long added run in the edit reply.
const RESPONSE_ADDED_RUN_CONTEXT_LINES: usize = 20;

pub fn format_header(path: &str, tag: &str) -> String {
    format!("[{path}#{tag}]")
}

/// A text file as the edit engine sees it: LF only, no BOM, with what is needed to write it
/// back the way it was.
pub struct FileText {
    pub text: String,
    bom: bool,
    crlf: bool,
}

impl FileText {
    /// `Err(valid_up_to)` when `bytes` are not UTF-8.
    pub fn decode(bytes: &[u8]) -> Result<Self, usize> {
        std::str::from_utf8(bytes)
            .map(Self::new)
            .map_err(|e| e.valid_up_to())
    }

    pub fn new(raw: &str) -> Self {
        let (bom, body) = match raw.strip_prefix('\u{feff}') {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        // The first terminator decides (omp `detect_line_ending`).
        let crlf = body
            .find('\n')
            .is_some_and(|lf| lf > 0 && body.as_bytes()[lf - 1] == b'\r');
        let text = if body.contains('\r') {
            body.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            body.to_owned()
        };
        Self { text, bom, crlf }
    }

    /// `after` (LF) with this file's BOM and line endings.
    pub fn persist(&self, after: &str) -> String {
        let mut out = String::with_capacity(after.len() + 3);
        if self.bom {
            out.push('\u{feff}');
        }
        if self.crlf {
            out.push_str(&after.replace('\n', "\r\n"));
        } else {
            out.push_str(after);
        }
        out
    }
}

/// How `edit` reaches the file system: the tool's confinement to the working directory.
pub struct Fs<'a> {
    /// Canonical working directory; display paths are relative to it.
    pub cwd: &'a Path,
    /// Resolve an authored path to a canonical absolute one, or say why it is not allowed.
    pub resolve: &'a dyn Fn(&str) -> Result<PathBuf, String>,
}

impl Fs<'_> {
    fn display(&self, path: &Path) -> String {
        path.strip_prefix(self.cwd)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, EditError> {
        (self.resolve)(path).map_err(EditError::Other)
    }
}

/// `None`: no such file. `Some(Err(valid_up_to))`: not UTF-8.
fn read_file(absolute: &Path, display: &str) -> Result<Option<Result<FileText, usize>>, EditError> {
    match std::fs::metadata(absolute) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(EditError::Other(format!("Cannot read `{display}`: {e}."))),
        Ok(meta) if !meta.is_file() => {
            return Err(EditError::Other(format!(
                "Cannot edit '{display}': it is not a regular file."
            )));
        }
        Ok(_) => {}
    }
    let bytes = std::fs::read(absolute)
        .map_err(|e| EditError::Other(format!("Cannot read `{display}`: {e}.")))?;
    Ok(Some(FileText::decode(&bytes)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Update,
    Delete,
    Noop,
}

/// One file's validated change, not yet written.
struct Staged {
    display: String,
    absolute: PathBuf,
    op: Op,
    move_to: Option<(String, PathBuf)>,
    before: String,
    after: String,
    persisted: Option<String>,
    diff: String,
    warnings: Vec<String>,
    clipboard_after: Clipboard,
    text_override: Option<String>,
}

fn stage_section(
    original: &Section,
    seen_line_guard: Option<usize>,
    fs: &Fs<'_>,
    store: &EditStore,
    clipboard: &mut Clipboard,
    staged_paths: &mut HashMap<PathBuf, String>,
) -> Result<Staged, EditError> {
    let parsed = original.parse().map_err(EditError::Other)?;
    let tag = original.tag.as_deref();
    let mut display = original.path.clone();
    let mut absolute = fs.resolve(&display)?;
    let mut warnings = parsed.warnings.clone();
    // A wrong directory with the right file name and tag: the tag says which file was meant.
    if !absolute.exists()
        && let Some(tag) = tag
    {
        let candidates: Vec<PathBuf> = store
            .paths_with_hash(tag)
            .into_iter()
            .filter(|p| p.file_name() == absolute.file_name() && *p != absolute)
            .collect();
        if let [only] = candidates.as_slice()
            && let Ok(resolved) = (fs.resolve)(&only.to_string_lossy())
        {
            let recovered = fs.display(&resolved);
            warnings.push(messages::path_recovered_from_tag_message(
                &display, &recovered, tag,
            ));
            display = recovered;
            absolute = resolved;
        }
    }
    let duplicate = |staged_paths: &mut HashMap<PathBuf, String>| match staged_paths
        .insert(absolute.clone(), original.path.clone())
    {
        Some(previous) => Err(EditError::Other(format!(
            "Multiple hashline sections resolve to the same file ({previous} and {}). Merge \
                 their ops under one header before applying.",
            original.path
        ))),
        None => Ok(()),
    };
    let is_rem = parsed.file_op == Some(FileOp::Rem);
    let read = match read_file(&absolute, &display)? {
        None => return Err(EditError::Rejected(messages::file_not_found(&display))),
        // A file that cannot be decoded can still be deleted.
        Some(Err(_)) if is_rem && tag.is_some() => {
            duplicate(staged_paths)?;
            return Ok(Staged {
                display,
                absolute,
                op: Op::Delete,
                move_to: None,
                before: String::new(),
                after: String::new(),
                persisted: None,
                diff: String::new(),
                warnings,
                clipboard_after: clipboard.clone(),
                text_override: None,
            });
        }
        Some(Err(valid_up_to)) => {
            return Err(EditError::Other(format!(
                "{display} is not valid UTF-8 at byte {valid_up_to}; refusing to edit"
            )));
        }
        Some(Ok(read)) => read,
    };
    let Some(tag) = tag else {
        return Err(mismatch(
            &display,
            &parsed.anchor_lines(),
            &absolute,
            &read.text,
            "",
            store,
        ));
    };
    duplicate(staged_paths)?;
    let move_to = match &parsed.file_op {
        Some(FileOp::Move { dest }) => {
            let destination = fs.resolve(dest)?;
            if destination == absolute {
                return Err(EditError::Other(format!(
                    "MV destination is the same as {display}."
                )));
            }
            if destination.exists() {
                return Err(EditError::Other(format!(
                    "MV destination {dest} already exists. Pick another path, or delete it first \
                     with `REM` under its own header."
                )));
            }
            Some((fs.display(&destination), destination))
        }
        _ => None,
    };
    let edits = if is_rem { &[][..] } else { &parsed.edits[..] };
    let applied = apply_with_recovery(
        &display,
        tag,
        &parsed,
        edits,
        &absolute,
        &read.text,
        clipboard,
        store,
        seen_line_guard,
    )?;
    warnings.extend(applied.warnings);
    let op = if is_rem {
        Op::Delete
    } else if applied.text == read.text && move_to.is_none() {
        Op::Noop
    } else {
        Op::Update
    };
    Ok(Staged {
        diff: diff::generate_diff(&read.text, &applied.text, 2),
        persisted: (op == Op::Update).then(|| read.persist(&applied.text)),
        display,
        absolute,
        op,
        move_to,
        before: read.text,
        after: applied.text,
        warnings,
        clipboard_after: clipboard.clone(),
        text_override: None,
    })
}

/// Validate every section against the files on disk. Nothing is written when any fails.
fn stage_patch(
    sections: &[Section],
    raw_input: &str,
    fs: &Fs<'_>,
    store: &EditStore,
) -> Result<Vec<Staged>, EditError> {
    let mut clipboard = store.start_clipboard_batch();
    let mut staged = Vec::with_capacity(sections.len());
    let mut staged_paths = HashMap::new();
    // Unseen-lines rejections of several files are reported together.
    let mut replies: Vec<String> = Vec::new();
    for section in sections {
        match stage_section(
            section,
            Some(MAX_COLUMNS),
            fs,
            store,
            &mut clipboard,
            &mut staged_paths,
        ) {
            Ok(item) => staged.push(item),
            Err(EditError::Unseen(message)) => replies.push(message),
            Err(error) if replies.is_empty() => return Err(error),
            Err(EditError::Rejected(message)) => {
                replies.push(format!("[{}]: {message}", section.path));
            }
            Err(EditError::Other(_)) => {}
        }
    }
    if !replies.is_empty() {
        return Err(EditError::Unseen(replies.join("\n\n")));
    }
    if let Some(item) = staged.iter_mut().find(|item| item.op == Op::Noop) {
        let (count, escalate) = store.record_noop(&item.absolute, payload_hash(raw_input));
        if escalate {
            return Err(EditError::Rejected(messages::no_change_loop_diagnostic(
                &item.display,
                count,
            )));
        }
        if sections.len() != 1 {
            return Err(EditError::Rejected(messages::no_change_diagnostic(
                &item.display,
            )));
        }
        item.text_override = Some(messages::no_change_diagnostic(&item.display));
    }
    Ok(staged)
}

/// What the model reads back for one file: the new header and the changed region in the new
/// numbering, which also become the seen lines of the new snapshot.
fn format_file_text(file: &Staged, header: &str) -> String {
    let body = if let Some(text) = &file.text_override {
        text.clone()
    } else if file.op == Op::Delete {
        format!("Deleted {}", file.display)
    } else {
        let mut lines = vec![header.to_owned()];
        if let Some((dest, _)) = &file.move_to {
            lines.push(format!("Moved to {dest}"));
        }
        let preview = diff::compact_preview(&file.diff, RESPONSE_ADDED_RUN_CONTEXT_LINES);
        if !preview.is_empty() {
            lines.push(preview);
        }
        lines.join("\n")
    };
    if file.warnings.is_empty() {
        body
    } else {
        format!("{body}\n\nWarnings:\n{}", file.warnings.join("\n"))
    }
}

fn write_staged(file: &Staged) -> std::io::Result<()> {
    match file.op {
        Op::Noop => Ok(()),
        Op::Delete => std::fs::remove_file(&file.absolute),
        Op::Update => {
            let target = file.move_to.as_ref().map_or(&file.absolute, |(_, p)| p);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, file.persisted.as_deref().unwrap_or_default())?;
            if file.move_to.is_some() {
                std::fs::remove_file(&file.absolute)?;
            }
            Ok(())
        }
    }
}

/// Run one `edit` call: parse `input`, validate every section, then write the files. `Ok` is
/// the reply for the model; `Err` is a rejection that says how to recover.
pub fn edit(input: &str, fs: &Fs<'_>, store: &EditStore) -> Result<String, String> {
    let sections = parse::split_sections(input, fs.cwd)?;
    if sections.is_empty() {
        let Some(path) = parse::first_header_path(input, fs.cwd) else {
            return Err("No hashline sections found in input.".into());
        };
        let absolute = (fs.resolve)(&path)?;
        return Err(match read_file(&absolute, &path) {
            Ok(Some(Ok(read))) => {
                messages::format_header_only_message(&path, &file_hash(&read.text))
            }
            Ok(Some(Err(valid_up_to))) => {
                format!("{path} is not valid UTF-8 at byte {valid_up_to}; refusing to edit")
            }
            Ok(None) => messages::file_not_found(&path),
            Err(error) => error.message().to_owned(),
        });
    }
    let staged = stage_patch(&sections, input, fs, store).map_err(|e| e.message().to_owned())?;
    let mut replies = Vec::with_capacity(staged.len());
    let mut applied: Vec<&str> = Vec::new();
    for file in &staged {
        if let Err(e) = write_staged(file) {
            let done = if applied.is_empty() {
                String::new()
            } else {
                format!(" Already applied in this call: {}.", applied.join(", "))
            };
            return Err(format!("Cannot write `{}`: {e}.{done}", file.display));
        }
        let key = file.move_to.as_ref().map_or(&file.absolute, |(_, p)| p);
        let tag = match file.op {
            Op::Delete => {
                store.invalidate(&file.absolute);
                String::new()
            }
            Op::Noop => store.record(key, &file.after, None),
            Op::Update => {
                if file.move_to.is_some() {
                    store.relocate(&file.absolute, key);
                }
                store.reset_noop(&file.absolute);
                store.record_edit(key, &file.before, &file.after)
            }
        };
        store.commit_clipboard(&file.clipboard_after);
        let header_path = file.move_to.as_ref().map_or(&file.display, |(d, _)| d);
        let text = format_file_text(file, &format_header(header_path, &tag));
        if file.op == Op::Update {
            let seen = seen_lines_from_body(&text);
            if !seen.is_empty() {
                store.record_seen_lines(key, &tag, &seen);
            }
        }
        applied.push(&file.display);
        replies.push(text);
    }
    Ok(replies.join("\n\n"))
}

#[cfg(test)]
mod tests;
