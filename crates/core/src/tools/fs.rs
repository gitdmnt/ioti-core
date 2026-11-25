//! read, write, edit.

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{display, parse, resolve, resolve_readable};
use crate::agent::{Tool, ToolCx, ToolOutput};

const DEFAULT_LIMIT: usize = 2_000;
const MAX_LINE: usize = 2_000;

pub struct Read;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

fn read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "File or directory path, relative to the working directory." },
            "offset": { "type": "integer", "minimum": 1, "description": "First line to show (1-based). Default 1." },
            "limit": { "type": "integer", "minimum": 1, "description": "Maximum lines to show. Default 2000." }
        },
        "required": ["path"]
    })
}

impl Tool for Read {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "read".into(),
            description: "Read a text file with line numbers (`<n>\\t<line>`), or list a directory. \
                Use `offset`/`limit` to page through large files; lines longer than 2000 chars are cut. \
                Read a file before editing it so `edit` gets the exact text."
                .into(),
            parameters: read_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ReadArgs = match parse("read", args, &read_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let path = match resolve_readable(cx, &a.path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            if path.is_dir() {
                let mut entries: Vec<String> = match std::fs::read_dir(&path) {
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
                    Err(e) => return ToolOutput::error(format!("Cannot list `{}`: {e}.", a.path)),
                };
                entries.sort();
                return ToolOutput::text(if entries.is_empty() {
                    "(empty directory)".into()
                } else {
                    entries.join("\n")
                });
            }
            let bytes = match tokio::fs::read(&path).await {
                Ok(b) => b,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Cannot read `{}`: {e}. Check the path with `glob` (e.g. pattern \"**/{}\").",
                        a.path,
                        path.file_name()
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_default()
                    ));
                }
            };
            if bytes[..bytes.len().min(8192)].contains(&0) {
                return ToolOutput::error(format!(
                    "`{}` is a binary file; inspect it with `bash` (e.g. `file`, `xxd | head`).",
                    a.path
                ));
            }
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            let start = a.offset.unwrap_or(1).max(1);
            if start > lines.len().max(1) {
                return ToolOutput::error(format!(
                    "offset {start} is past the end of `{}` ({} lines). Use a smaller offset.",
                    a.path,
                    lines.len()
                ));
            }
            let end = (start - 1 + a.limit.unwrap_or(DEFAULT_LIMIT)).min(lines.len());
            let mut out = String::new();
            for (i, line) in lines[start - 1..end].iter().enumerate() {
                let line = if line.chars().count() > MAX_LINE {
                    format!(
                        "{}… [line cut]",
                        line.chars().take(MAX_LINE).collect::<String>()
                    )
                } else {
                    line.to_string()
                };
                out.push_str(&format!("{}\t{line}\n", start + i));
            }
            if end < lines.len() {
                out.push_str(&format!(
                    "[Showing lines {start}-{end} of {}. Call read with offset={} to continue.]",
                    lines.len(),
                    end + 1
                ));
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
            description: "Create a file or overwrite it entirely with `content`. For changes to an existing file prefer `edit`.".into(),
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
            match tokio::fs::write(&path, &a.content).await {
                Ok(()) => ToolOutput::text(format!(
                    "Wrote {} bytes to {}.",
                    a.content.len(),
                    display(cx, &path)
                )),
                Err(e) => ToolOutput::error(format!("Cannot write `{}`: {e}.", a.path)),
            }
        })
    }
}

pub struct Edit;

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    old_string: String,
    new_string: String,
}

fn edit_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "File path, relative to the working directory." },
            "old_string": { "type": "string", "description": "Exact text to replace (whitespace included). Must occur exactly once in the file." },
            "new_string": { "type": "string", "description": "Replacement text." }
        },
        "required": ["path", "old_string", "new_string"]
    })
}

impl Tool for Edit {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "edit".into(),
            description: "Replace one exact occurrence of `old_string` with `new_string` in a file. \
                `old_string` must match the file byte for byte (copy it from `read` output without the line-number prefix) \
                and must be unique: include enough surrounding lines to make it so. To create a file use `write`."
                .into(),
            parameters: edit_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: EditArgs = match parse("edit", args, &edit_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let path = match resolve(cx, &a.path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            if a.old_string.is_empty() {
                return ToolOutput::error(
                    "`old_string` is empty. To create or overwrite a file use `write`; otherwise pass the exact text to replace.",
                );
            }
            if a.old_string == a.new_string {
                return ToolOutput::error(
                    "`old_string` and `new_string` are identical; nothing to change. Pass the new text in `new_string`.",
                );
            }
            let text = match tokio::fs::read_to_string(&path).await {
                Ok(t) => t,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Cannot read `{}`: {e}. Check the path, or use `write` to create the file.",
                        a.path
                    ));
                }
            };
            match text.matches(&a.old_string).count() {
                0 => ToolOutput::error(format!(
                    "`old_string` was not found in `{}`. Re-read the file with `read` and copy the exact text \
                     (indentation and line breaks included, without the line-number prefix).",
                    a.path
                )),
                1 => {
                    let updated = text.replacen(&a.old_string, &a.new_string, 1);
                    match tokio::fs::write(&path, updated).await {
                        Ok(()) => ToolOutput::text(format!("Edited {}.", display(cx, &path))),
                        Err(e) => ToolOutput::error(format!("Cannot write `{}`: {e}.", a.path)),
                    }
                }
                n => ToolOutput::error(format!(
                    "`old_string` occurs {n} times in `{}`; it must be unique. Include more surrounding lines in `old_string` \
                     so it matches exactly one place, then call `edit` again (once per occurrence to change several).",
                    a.path
                )),
            }
        })
    }
}
