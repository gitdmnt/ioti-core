//! grep, glob. Both walk with `ignore` (respects .gitignore, skips hidden files).

use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use globset::{Glob as GlobPattern, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{display, parse, resolve, resolve_readable};
use crate::agent::{Tool, ToolCx, ToolOutput};

const MAX_MATCHES: usize = 200;
const MAX_FILES: usize = 500;
const MAX_MATCH_LINE: usize = 300;

fn walk(root: &Path) -> impl Iterator<Item = PathBuf> {
    WalkBuilder::new(root)
        .require_git(false)
        .build()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
}

fn matcher(pattern: &str) -> Result<GlobMatcher, ToolOutput> {
    GlobPattern::new(pattern)
        .map(|g| g.compile_matcher())
        .map_err(|e| {
            ToolOutput::error(format!(
                "Invalid glob `{pattern}`: {e}. Use patterns like `**/*.rs` or `src/*.{{ts,tsx}}`."
            ))
        })
}

pub struct Grep;

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
}

fn grep_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": { "type": "string", "description": "Regular expression (Rust regex syntax), matched per line." },
            "path": { "type": "string", "description": "File or directory to search. Default: the working directory." },
            "glob": { "type": "string", "description": "Only search files whose relative path matches, e.g. `**/*.rs`." },
            "ignore_case": { "type": "boolean", "description": "Case-insensitive match. Default false." }
        },
        "required": ["pattern"]
    })
}

impl Tool for Grep {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "grep".into(),
            description: format!(
                "Search file contents with a regex. Returns `path:line: text` (at most {MAX_MATCHES} matches). \
                 Respects .gitignore and skips hidden and binary files."
            ),
            parameters: grep_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: GrepArgs = match parse("grep", args, &grep_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let root = match resolve_readable(cx, a.path.as_deref().unwrap_or(".")) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let re = match RegexBuilder::new(&a.pattern)
                .case_insensitive(a.ignore_case)
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Invalid regex: {e}. Escape special characters (e.g. `\\(`) or simplify the pattern."
                    ));
                }
            };
            let filter = match a.glob.as_deref().map(matcher).transpose() {
                Ok(f) => f,
                Err(e) => return e,
            };
            let cx2 = cx.clone();
            let pattern = a.pattern.clone();
            let job = tokio::task::spawn_blocking(move || {
                let mut out = Vec::new();
                for path in walk(&root) {
                    let rel = display(&cx2, &path);
                    if filter.as_ref().is_some_and(|f| !f.is_match(&rel)) {
                        continue;
                    }
                    let Ok(bytes) = std::fs::read(&path) else {
                        continue;
                    };
                    if bytes[..bytes.len().min(8192)].contains(&0) {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    for (i, line) in text.lines().enumerate() {
                        if re.is_match(line) {
                            let line: String = line.trim().chars().take(MAX_MATCH_LINE).collect();
                            out.push(format!("{rel}:{}: {line}", i + 1));
                            if out.len() >= MAX_MATCHES {
                                return out;
                            }
                        }
                    }
                }
                out
            });
            let found = match job.await {
                Ok(f) => f,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "grep failed: {e}. Try again with a narrower path."
                    ));
                }
            };
            if found.is_empty() {
                return ToolOutput::text(format!(
                    "No matches for /{pattern}/. Try a broader pattern, `ignore_case`, or a different path."
                ));
            }
            let mut text = found.join("\n");
            if found.len() >= MAX_MATCHES {
                text.push_str(&format!(
                    "\n[Stopped at {MAX_MATCHES} matches. Narrow the pattern, `path` or `glob`.]"
                ));
            }
            ToolOutput::text(text)
        })
    }
}

pub struct Glob;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

fn glob_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": { "type": "string", "description": "Glob matched against paths relative to the working directory, e.g. `**/*.rs`, `src/**/test_*.py`." },
            "path": { "type": "string", "description": "Directory to search. Default: the working directory." }
        },
        "required": ["pattern"]
    })
}

impl Tool for Glob {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "glob".into(),
            description: format!(
                "Find files by path pattern. Returns matching paths relative to the working directory, sorted (at most {MAX_FILES}). \
                 Respects .gitignore and skips hidden files."
            ),
            parameters: glob_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: GlobArgs = match parse("glob", args, &glob_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let root = match resolve(cx, a.path.as_deref().unwrap_or(".")) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let m = match matcher(&a.pattern) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let cx2 = cx.clone();
            let job = tokio::task::spawn_blocking(move || {
                let mut out: Vec<String> = walk(&root)
                    .map(|p| display(&cx2, &p))
                    .filter(|rel| m.is_match(rel))
                    .collect();
                out.sort();
                out
            });
            let mut found = match job.await {
                Ok(f) => f,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "glob failed: {e}. Try again with a narrower path."
                    ));
                }
            };
            if found.is_empty() {
                return ToolOutput::text(format!(
                    "No files match `{}`. Try `**/` in front, or a broader pattern.",
                    a.pattern
                ));
            }
            let total = found.len();
            found.truncate(MAX_FILES);
            let mut text = found.join("\n");
            if total > MAX_FILES {
                text.push_str(&format!(
                    "\n[{total} files matched; showing {MAX_FILES}. Narrow the pattern or `path`.]"
                ));
            }
            ToolOutput::text(text)
        })
    }
}
