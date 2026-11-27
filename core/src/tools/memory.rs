//! memory_search, memory_get, memory_add, memory_update, memory_remove.

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::memory::{self, Memory, NewMemory, Patch, Scope, TriggerSpec};
use crate::{Core, now_ms};

pub const SEARCH: &str = "memory_search";
pub const GET: &str = "memory_get";
pub const ADD: &str = "memory_add";
pub const UPDATE: &str = "memory_update";
pub const REMOVE: &str = "memory_remove";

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
    let stale = if m.stale { ", needs review" } else { "" };
    let title = if m.title.is_empty() {
        String::new()
    } else {
        format!("[{}] ", m.title)
    };
    format!(
        "- (#{}, {}{scope}{stale}) {title}{}",
        m.id, m.visibility, m.text
    )
}

/// Loads memory `id` if it belongs to one of the bot's scopes.
fn owned(core: &Core, bot_id: i64, id: i64) -> Result<Memory, ToolOutput> {
    let scopes = scopes(core, bot_id)
        .map_err(|e| ToolOutput::error(format!("Memory unavailable: {e:#}. Try again later.")))?;
    let m = memory::get(core, id).map_err(|_| {
        ToolOutput::error(format!(
            "Memory #{id} does not exist. Find ids with `memory_search`."
        ))
    })?;
    if Scope::of(&m).is_some_and(|s| scopes.contains(&s)) {
        Ok(m)
    } else {
        Err(ToolOutput::error(format!(
            "Memory #{id} is not yours. Find your memory ids with `memory_search`."
        )))
    }
}

fn touch(core: &Core, ids: &[i64]) {
    if let Err(e) = memory::touch(core, ids) {
        tracing::warn!("memory touch failed: {e:#}");
    }
}

pub struct Search {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    visibility: Option<String>,
    limit: Option<usize>,
}

fn search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "description": "Words to look for (full-text search over text and titles)." },
            "visibility": { "type": "string", "enum": memory::VISIBILITIES, "description": "Restrict to one visibility. Default: all." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Default 10." }
        },
        "required": ["query"]
    })
}

impl Tool for Search {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: SEARCH.into(),
            description: "Search your long-term memory (every visibility, including `search` memories that are not in \
                your prompt) and the memory of projects you lead. Returns `(#id, visibility) [title] text` lines."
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
                        a.visibility.as_deref(),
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
                    "No memories match. Try other words or drop the `visibility` filter.",
                );
            }
            found.truncate(limit);
            touch(&self.core, &found.iter().map(|m| m.id).collect::<Vec<_>>());
            ToolOutput::text(found.iter().map(line).collect::<Vec<_>>().join("\n"))
        })
    }
}

pub struct Get {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct GetArgs {
    id: i64,
}

fn get_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "id": { "type": "integer", "description": "The memory id (#id), e.g. from the memory index in your prompt." } },
        "required": ["id"]
    })
}

fn when(ms: Option<i64>) -> String {
    ms.and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "never".into())
}

impl Tool for Get {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: GET.into(),
            description: "Read one memory in full by id (body, title, visibility, expiry, triggers), e.g. an entry \
                of the memory index in your prompt."
                .into(),
            parameters: get_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: GetArgs = match parse(GET, args, &get_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let m = match owned(&self.core, self.bot_id, a.id) {
                Ok(m) => m,
                Err(e) => return e,
            };
            touch(&self.core, &[m.id]);
            let triggers = memory::triggers(&self.core, m.id).unwrap_or_default();
            let mut out = format!(
                "#{} ({}{})\ntitle: {}\nsource: {}\nupdated: {}\nexpires: {}\nused: {} times, last {}\n",
                m.id,
                m.visibility,
                if m.stale { ", needs review" } else { "" },
                m.index_title(),
                m.source,
                when(Some(m.updated_at)),
                when(m.expires_at),
                m.hit_count,
                when(m.last_used_at),
            );
            if !m.invalidate_note.is_empty() {
                out.push_str(&format!("invalid when: {}\n", m.invalidate_note));
            }
            for t in triggers {
                out.push_str(&format!(
                    "trigger: {}:{} {} -> {}\n",
                    t.target_kind, t.target_id, t.event, t.action
                ));
            }
            out.push('\n');
            out.push_str(&m.text);
            ToolOutput::text(out)
        })
    }
}

/// Shared by memory_add and memory_update: the visibility, title, expiry, trigger and note fields.
fn change_properties() -> serde_json::Map<String, Value> {
    let Value::Object(m) = json!({
        "visibility": { "type": "string", "enum": memory::VISIBILITIES, "description":
            "pinned = full text always in your prompt (durable working knowledge needed in most conversations; small budget, keep few and short; facts about the user belong in USER.md instead); \
             indexed = only the title is in your prompt, read the body with memory_get (default); \
             search = found only with memory_search." },
        "title": { "type": "string", "description": "One short line shown in the memory index. Default: the first line of text." },
        "expires_in": { "type": "string", "description": "e.g. 30m, 12h, 7d, 2w; or `never` to clear. On expiry the memory moves to `search` (it is not deleted). Default: permanent." },
        "expires_at": { "type": "string", "description": "Same as expires_in, as YYYY-MM-DD or RFC 3339." },
        "triggers": {
            "type": "array",
            "description": "Machine-checked invalidation: when the target emits the event, `expire` moves this memory to `search` and `review` marks it as needing review. Events: task done|failed|ended, memory changed|removed.",
            "items": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "task:<id> or memory:<id>" },
                    "event": { "type": "string" },
                    "action": { "type": "string", "enum": memory::TRIGGER_ACTIONS }
                },
                "required": ["target", "event", "action"]
            }
        },
        "invalidate_note": { "type": "string", "description": "When this stops being true, in words (e.g. `once the v3 API ships`). Checked later." }
    }) else {
        unreachable!()
    };
    m
}

const FROZEN: &str = "Memory shown in your prompt is frozen until the conversation is next compacted, so changes \
    appear there later (search and memory_get see them immediately).";

/// expires_in / expires_at -> `Some(new expiry)`; `never` clears it.
fn expiry(
    expires_in: Option<&str>,
    expires_at: Option<&str>,
) -> anyhow::Result<Option<Option<i64>>> {
    if let Some(s) = expires_in {
        if matches!(s.trim(), "never" | "") {
            return Ok(Some(None));
        }
        return Ok(Some(Some(now_ms() + memory::parse_duration(s)?)));
    }
    expires_at
        .map(|s| memory::parse_time(s).map(Some))
        .transpose()
}

/// Records the memory op in the stats and turns the result into the tool's output.
fn finish(
    core: &Core,
    bot_id: i64,
    op: &str,
    visibility: &str,
    result: anyhow::Result<String>,
) -> ToolOutput {
    match result {
        Ok(msg) => {
            if let Err(e) =
                crate::stats::record_memory_op(core, Some(bot_id), op, Some(visibility), 1)
            {
                tracing::warn!("record_memory_op failed: {e:#}");
            }
            ToolOutput::text(msg)
        }
        Err(e) => ToolOutput::error(format!("{e:#}.")),
    }
}

pub struct Add {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct AddArgs {
    text: String,
    visibility: Option<String>,
    title: Option<String>,
    project_id: Option<i64>,
    expires_in: Option<String>,
    expires_at: Option<String>,
    #[serde(default)]
    triggers: Vec<TriggerSpec>,
    invalidate_note: Option<String>,
}

fn add_schema() -> Value {
    let mut p = change_properties();
    p.insert(
        "text".into(),
        json!({ "type": "string", "description": "One self-contained fact." }),
    );
    p.insert("project_id".into(), json!({ "type": "integer", "description": "Store in a project you lead instead of your own memory." }));
    json!({ "type": "object", "properties": p, "required": ["text"] })
}

impl Tool for Add {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: ADD.into(),
            description: format!(
                "Add one long-term memory. Memories are permanent unless you set an expiry or a trigger. {FROZEN}"
            ),
            parameters: add_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: AddArgs = match parse(ADD, args, &add_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let expires_at = match expiry(a.expires_in.as_deref(), a.expires_at.as_deref()) {
                Ok(e) => e,
                Err(e) => return ToolOutput::error(format!("{e:#}.")),
            };
            let scope = a.project_id.map_or(Scope::Bot(self.bot_id), Scope::Project);
            match scopes(core, self.bot_id) {
                Ok(s) if s.contains(&scope) => {}
                Ok(_) => {
                    return ToolOutput::error(
                        "You can only write to projects you lead. Omit `project_id` to store it in your own memory.",
                    );
                }
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Memory unavailable: {e:#}. Try again later."
                    ));
                }
            }
            let visibility = a.visibility.clone().unwrap_or("indexed".into());
            let m = NewMemory {
                text: a.text,
                visibility: a.visibility,
                title: a.title,
                source: "self".into(),
                expires_at: expires_at.flatten(),
                invalidate_note: a.invalidate_note,
                triggers: a.triggers,
            };
            let r = memory::add(core, scope, &m).map(|id| format!("Stored as #{id}."));
            finish(core, self.bot_id, "add", &visibility, r)
        })
    }
}

pub struct Update {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct UpdateArgs {
    id: i64,
    text: Option<String>,
    visibility: Option<String>,
    title: Option<String>,
    expires_in: Option<String>,
    expires_at: Option<String>,
    #[serde(default)]
    triggers: Vec<TriggerSpec>,
    invalidate_note: Option<String>,
}

fn update_schema() -> Value {
    let mut p = change_properties();
    p.insert("id".into(), json!({ "type": "integer", "description": "The memory id (#id). Find ids with memory_search." }));
    p.insert("text".into(), json!({ "type": "string", "description": "The new text: one self-contained fact. Omit to keep it." }));
    json!({ "type": "object", "properties": p, "required": ["id"] })
}

impl Tool for Update {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: UPDATE.into(),
            description: format!(
                "Change one long-term memory by id; fields you omit stay as they are. {FROZEN}"
            ),
            parameters: update_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: UpdateArgs = match parse(UPDATE, args, &update_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let expires_at = match expiry(a.expires_in.as_deref(), a.expires_at.as_deref()) {
                Ok(e) => e,
                Err(e) => return ToolOutput::error(format!("{e:#}.")),
            };
            let m = match owned(core, self.bot_id, a.id) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let visibility = a.visibility.clone().unwrap_or(m.visibility);
            let p = Patch {
                text: a.text,
                visibility: a.visibility,
                title: a.title,
                expires_at,
                invalidate_note: a.invalidate_note,
                stale: None,
                triggers: a.triggers,
            };
            let r = memory::update(core, a.id, &p).map(|()| format!("Updated #{}.", a.id));
            finish(core, self.bot_id, "replace", &visibility, r)
        })
    }
}

pub struct Remove {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct RemoveArgs {
    id: i64,
}

fn remove_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "id": { "type": "integer", "description": "The memory id (#id). Find ids with memory_search." } },
        "required": ["id"]
    })
}

impl Tool for Remove {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: REMOVE.into(),
            description: format!("Delete one long-term memory by id. {FROZEN}"),
            parameters: remove_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: RemoveArgs = match parse(REMOVE, args, &remove_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let m = match owned(core, self.bot_id, a.id) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let r = memory::delete(core, a.id).map(|()| format!("Removed #{}.", a.id));
            finish(core, self.bot_id, "remove", &m.visibility, r)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil;
    use crate::bots::{self, BotInput};

    #[tokio::test]
    async fn add_get_and_search_bump_usage() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = bots::create(
            &core,
            &BotInput {
                name: "B".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id;
        let cx = ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            web: None,
        };
        let add = Add {
            core: core.clone(),
            bot_id: bot,
        };
        let update = Update {
            core: core.clone(),
            bot_id: bot,
        };
        let remove = Remove {
            core: core.clone(),
            bot_id: bot,
        };
        let out = add
            .call(
                json!({"text": "Release is on Friday", "title": "Release date", "expires_in": "7d"}),
                &cx,
            )
            .await;
        assert!(!out.is_error, "{out:?}");
        let m = memory::list(&core, Scope::Bot(bot), None)
            .unwrap()
            .remove(0);
        assert_eq!(
            (m.visibility.as_str(), m.title.as_str(), m.source.as_str()),
            ("indexed", "Release date", "self")
        );
        assert!(m.expires_at.unwrap() > now_ms());
        let bad = add
            .call(json!({"text": "x", "expires_in": "soon"}), &cx)
            .await;
        assert!(bad.is_error);

        let search = Search {
            core: core.clone(),
            bot_id: bot,
        };
        let out = search.call(json!({"query": "friday"}), &cx).await;
        assert!(!out.is_error, "{out:?}");
        let get = Get {
            core: core.clone(),
            bot_id: bot,
        };
        let out = get.call(json!({"id": m.id}), &cx).await;
        assert!(!out.is_error, "{out:?}");
        let m = memory::get(&core, m.id).unwrap();
        assert_eq!(m.hit_count, 2);
        assert!(m.last_used_at.is_some());

        let out = update
            .call(
                json!({"id": m.id, "visibility": "pinned", "expires_in": "never"}),
                &cx,
            )
            .await;
        assert!(!out.is_error, "{out:?}");
        let m = memory::get(&core, m.id).unwrap();
        assert_eq!((m.visibility.as_str(), m.expires_at), ("pinned", None));

        let out = remove.call(json!({"id": m.id}), &cx).await;
        assert!(!out.is_error, "{out:?}");
        assert!(memory::get(&core, m.id).is_err());
        let out = remove.call(json!({"id": m.id}), &cx).await;
        assert!(out.is_error);
    }
}
