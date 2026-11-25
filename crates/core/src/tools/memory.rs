//! memory_search, memory_write.

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::memory::{self, Memory, Scope};

pub const SEARCH: &str = "memory_search";
pub const WRITE: &str = "memory_write";

/// The bot's own scope plus every project it leads.
fn scopes(core: &Core, bot_id: i64) -> anyhow::Result<Vec<Scope>> {
    let mut s = vec![Scope::Bot(bot_id)];
    s.extend(
        memory::led_projects(core, bot_id)?
            .into_iter()
            .map(|(id, _)| Scope::Project(id)),
    );
    Ok(s)
}

fn line(m: &Memory) -> String {
    let scope = m
        .project_id
        .map(|p| format!(", project {p}"))
        .unwrap_or_default();
    format!("- (#{}, {}{scope}) {}", m.id, m.layer, m.text)
}

pub struct Search {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    layer: Option<String>,
    limit: Option<usize>,
}

fn search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "description": "Words to look for (full-text search)." },
            "layer": { "type": "string", "enum": memory::LAYERS, "description": "Restrict to one layer. Default: all." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Default 10." }
        },
        "required": ["query"]
    })
}

impl Tool for Search {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: SEARCH.into(),
            description: "Search your long-term memory (all layers, including the archive that is not in your prompt) \
                and the memory of projects you lead. Returns `(#id, layer) text` lines."
                .into(),
            parameters: search_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: SearchArgs = match parse(SEARCH, args, &search_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let limit = a.limit.unwrap_or(10).clamp(1, 50);
            let mut found = Vec::new();
            let result = scopes(&self.core, self.bot_id).and_then(|scopes| {
                for s in scopes {
                    found.extend(memory::search(
                        &self.core,
                        s,
                        &a.query,
                        a.layer.as_deref(),
                        limit,
                    )?);
                }
                Ok(())
            });
            if let Err(e) = result {
                return ToolOutput::error(format!(
                    "Memory search failed: {e:#}. Retry with simpler words."
                ));
            }
            if found.is_empty() {
                return ToolOutput::text(
                    "No memories match. Try other words or drop the `layer` filter.",
                );
            }
            found.truncate(limit);
            ToolOutput::text(found.iter().map(line).collect::<Vec<_>>().join("\n"))
        })
    }
}

pub struct Write {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum WriteArgs {
    Add {
        layer: String,
        text: String,
        project_id: Option<i64>,
    },
    Replace {
        id: i64,
        text: String,
    },
    Remove {
        id: i64,
    },
}

fn write_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["add", "replace", "remove"] },
            "layer": { "type": "string", "enum": memory::LAYERS, "description": "add only. profile = durable facts (always in your prompt, capped); log = dated event; note = short-term (expires in 7 days); archive = search-only." },
            "text": { "type": "string", "description": "add/replace: one self-contained fact." },
            "id": { "type": "integer", "description": "replace/remove: the memory id (#id)." },
            "project_id": { "type": "integer", "description": "add only: store in a project you lead instead of your own memory." }
        },
        "required": ["action"]
    })
}

impl Tool for Write {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: WRITE.into(),
            description: "Add, replace or remove one long-term memory. Memory shown in your prompt is frozen until the \
                conversation is next compacted, so changes appear there later (search sees them immediately)."
                .into(),
            parameters: write_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: WriteArgs = match parse(WRITE, args, &write_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let scopes = match scopes(core, self.bot_id) {
                Ok(s) => s,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Memory unavailable: {e:#}. Try again later."
                    ));
                }
            };
            // Only memories in the bot's scopes may be changed.
            let owned = |id: i64| -> Result<Memory, ToolOutput> {
                let m = memory::get(core, id).map_err(|_| {
                    ToolOutput::error(format!(
                        "Memory #{id} does not exist. Find ids with `memory_search`."
                    ))
                })?;
                let scope = m
                    .bot_id
                    .map(Scope::Bot)
                    .or(m.project_id.map(Scope::Project));
                if scope.is_some_and(|s| scopes.contains(&s)) {
                    Ok(m)
                } else {
                    Err(ToolOutput::error(format!(
                        "Memory #{id} is not yours. Find your memory ids with `memory_search`."
                    )))
                }
            };
            let (op, layer, result) = match a {
                WriteArgs::Add {
                    layer,
                    text,
                    project_id,
                } => {
                    let scope = project_id.map_or(Scope::Bot(self.bot_id), Scope::Project);
                    if !scopes.contains(&scope) {
                        return ToolOutput::error(
                            "You can only write to projects you lead. Omit `project_id` to store it in your own memory.",
                        );
                    }
                    let r = memory::add(core, scope, &layer, &text, None)
                        .map(|id| format!("Stored as #{id}."));
                    ("add", layer, r)
                }
                WriteArgs::Replace { id, text } => match owned(id) {
                    Ok(m) => (
                        "replace",
                        m.layer,
                        memory::update(core, id, &text).map(|()| format!("Replaced #{id}.")),
                    ),
                    Err(e) => return e,
                },
                WriteArgs::Remove { id } => match owned(id) {
                    Ok(m) => (
                        "remove",
                        m.layer,
                        memory::delete(core, id).map(|()| format!("Removed #{id}.")),
                    ),
                    Err(e) => return e,
                },
            };
            match result {
                Ok(msg) => {
                    if let Err(e) =
                        crate::stats::record_memory_op(core, Some(self.bot_id), op, Some(&layer), 1)
                    {
                        tracing::warn!("record_memory_op failed: {e:#}");
                    }
                    ToolOutput::text(msg)
                }
                Err(e) => ToolOutput::error(format!("{e:#}.")),
            }
        })
    }
}
