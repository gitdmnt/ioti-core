//! memory_search, memory_get, memory_add, memory_update, memory_remove.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Turn, parse};
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::memory::{self, Memory, NewMemory, Patch, Scope, TriggerSpec};
use crate::scopes::{self, Use};
use crate::{Core, now_ms};

pub const SEARCH: &str = "memory_search";
pub const GET: &str = "memory_get";
pub const ADD: &str = "memory_add";
pub const UPDATE: &str = "memory_update";
pub const REMOVE: &str = "memory_remove";

fn unavailable(e: anyhow::Error) -> ToolOutput {
    ToolOutput::error(format!("Memory unavailable: {e:#}. Try again later."))
}

/// The turn a memory tool was called in. Which memory a turn sees does not depend on its channel.
pub(super) fn turn(cx: &ToolCx) -> Turn<'static> {
    Turn {
        thread_id: cx.thread_id,
        channel: None,
        speakers: &[],
    }
}

/// `- (#id, visibility, kind id[, needs review]) [title] text`: the scope the memory belongs to.
fn line(m: &Memory) -> String {
    let scope = format!(", {} {}", m.scope.kind, m.scope.id);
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

/// Loads memory `id` if it belongs to one of the scopes the turn sees (`memory::scopes`).
fn owned(core: &Core, turn: &Turn<'_>, id: i64) -> Result<Memory, ToolOutput> {
    let scopes = memory::scopes(core, turn).map_err(unavailable)?;
    let m = memory::get(core, id).map_err(|_| {
        ToolOutput::error(format!(
            "Memory #{id} does not exist. Find ids with `memory_search`."
        ))
    })?;
    if scopes.contains(&m.scope) {
        Ok(m)
    } else {
        Err(ToolOutput::error(format!(
            "Memory #{id} is not yours. Find your memory ids with `memory_search`."
        )))
    }
}

/// A memory tool's definition for the main conversation or (`channel`) a channel's.
pub(super) trait Describe {
    fn describe(&self, channel: bool) -> ToolDef;
}

/// A memory tool as a channel's conversation lists it: the same tool, described for a channel (`Describe`): no
/// USER.md, and memory_add takes a `scope`. The call finds the channel from `ToolCx::thread_id`.
pub struct InChannel<T>(pub T);

impl<T: Tool + Describe> Tool for InChannel<T> {
    fn def(&self) -> ToolDef {
        self.0.describe(true)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        self.0.call(args, cx)
    }
}

fn touch(core: &Core, ids: &[i64]) {
    if let Err(e) = memory::touch(core, ids) {
        tracing::warn!("memory touch failed: {e:#}");
    }
}

pub struct Search {
    pub core: Arc<Core>,
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    visibility: Option<String>,
    scope: Option<ScopeArg>,
    limit: Option<usize>,
}

/// The `scope` property of the search tools: one scope (`kind` and `id`), or every id of the kind.
pub(super) fn scope_property() -> Value {
    json!({
        "type": "object",
        "description": "Search one scope only: its `kind` and, for one of its ids, `id`. Default: every scope you see.",
        "properties": {
            "kind": { "type": "string" },
            "id": { "type": "integer" }
        },
        "required": ["kind"]
    })
}

fn search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "description": "Words to look for (full-text search over text and titles)." },
            "visibility": { "type": "string", "enum": memory::VISIBILITIES, "description": "Restrict to one visibility. Default: all." },
            "scope": scope_property(),
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Default 10." }
        },
        "required": ["query"]
    })
}

impl Describe for Search {
    fn describe(&self, channel: bool) -> ToolDef {
        ToolDef {
            name: SEARCH.into(),
            description: if channel {
                "Search your long-term memory (every visibility, including `search` memories that are not in \
                your prompt), the memory of projects you lead and what you keep about people. Returns \
                `(#id, visibility, kind id) [title] text` lines."
            } else {
                "Search your long-term memory (every visibility, including `search` memories that are not in \
                your prompt) and the memory of projects you lead. Returns `(#id, visibility, kind id) [title] text` lines."
            }
            .into(),
            parameters: search_schema(),
        }
    }
}

impl Tool for Search {
    fn def(&self) -> ToolDef {
        self.describe(false)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: SearchArgs = match parse(SEARCH, args, &search_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let limit = a.limit.unwrap_or(10).clamp(1, 50);
            let mut found = Vec::new();
            let result = memory::scopes(&self.core, &turn(cx)).and_then(|scopes| {
                for s in scopes.into_iter().filter(|s| wanted(&a.scope, *s)) {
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

pub(super) fn when(ms: Option<i64>) -> String {
    ms.and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "never".into())
}

impl Describe for Get {
    fn describe(&self, _channel: bool) -> ToolDef {
        ToolDef {
            name: GET.into(),
            description: "Read one memory in full by id (body, title, visibility, expiry, triggers), e.g. an entry \
                of the memory index in your prompt."
                .into(),
            parameters: get_schema(),
        }
    }
}

impl Tool for Get {
    fn def(&self) -> ToolDef {
        self.describe(false)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: GetArgs = match parse(GET, args, &get_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let m = match owned(&self.core, &turn(cx), a.id) {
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
/// `channel`: for a channel's conversation, which has no USER.md.
fn change_properties(channel: bool) -> serde_json::Map<String, Value> {
    let visibility = if channel {
        "pinned = full text always in your prompt (durable knowledge needed in most conversations; small budget, keep few and short); \
         indexed = only the title is in your prompt, read the body with memory_get (default); \
         search = found only with memory_search."
    } else {
        "pinned = full text always in your prompt (durable working knowledge needed in most conversations; small budget, keep few and short; facts about the user belong in USER.md instead); \
         indexed = only the title is in your prompt, read the body with memory_get (default); \
         search = found only with memory_search."
    };
    let Value::Object(m) = json!({
        "visibility": { "type": "string", "enum": memory::VISIBILITIES, "description": visibility },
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
    turn: &Turn<'_>,
    op: &str,
    visibility: &str,
    result: anyhow::Result<String>,
) -> ToolOutput {
    match result {
        Ok(msg) => {
            // The stats count it for the bot whose memory the turn writes by default.
            let bot = memory::own_bot(core, turn);
            if let Err(e) = crate::stats::record_memory_op(core, bot, op, Some(visibility), 1) {
                tracing::warn!("record_memory_op failed: {e:#}");
            }
            ToolOutput::text(msg)
        }
        Err(e) => ToolOutput::error(format!("{e:#}.")),
    }
}

pub struct Add {
    pub core: Arc<Core>,
    /// The kinds the turn may write to, in section order, with their headings (`ScopeKind::offered`).
    pub kinds: Vec<(&'static str, &'static str)>,
}

impl Add {
    /// memory_add for `turn`: its `scope` offers the kinds the turn may write to.
    pub fn new(core: &Arc<Core>, turn: &Turn<'_>) -> Self {
        let kinds = core
            .scopes
            .list()
            .into_iter()
            .filter(|k| {
                k.offered(core, turn).unwrap_or_else(|e| {
                    tracing::warn!("memory_add: scope kind {}: {e:#}", k.name());
                    false
                })
            })
            .map(|k| (k.name(), k.section().heading))
            .collect();
        Self {
            core: core.clone(),
            kinds,
        }
    }

    fn schema(&self, channel: bool) -> Value {
        let mut p = change_properties(channel);
        p.insert(
            "text".into(),
            json!({ "type": "string", "description": "One self-contained fact." }),
        );
        let names: Vec<&str> = self.kinds.iter().map(|(n, _)| *n).collect();
        let kinds: Vec<String> = self
            .kinds
            .iter()
            .map(|(n, h)| format!("`{n}` {h}"))
            .collect();
        p.insert(
            "scope".into(),
            json!({
                "type": "object",
                "description": format!(
                    "Where to store it: {}. Default: `{}`.",
                    kinds.join("; "),
                    names.first().copied().unwrap_or(scopes::ALL)
                ),
                "properties": {
                    "kind": { "type": "string", "enum": names },
                    "id": { "type": "integer", "description": "Which one of the kind; omit it when there is only one." }
                },
                "required": ["kind"]
            }),
        );
        json!({ "type": "object", "properties": p, "required": ["text"] })
    }
}

#[derive(Deserialize)]
struct AddArgs {
    text: String,
    visibility: Option<String>,
    title: Option<String>,
    scope: Option<ScopeArg>,
    expires_in: Option<String>,
    expires_at: Option<String>,
    #[serde(default)]
    triggers: Vec<TriggerSpec>,
    invalidate_note: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ScopeArg {
    pub kind: String,
    pub id: Option<i64>,
}

/// Whether `s` is the scope asked for (`scope` of a search tool): its kind, and its id when given; any when none.
pub(super) fn wanted(arg: &Option<ScopeArg>, s: Scope) -> bool {
    arg.as_ref()
        .is_none_or(|a| a.kind.trim() == s.kind && a.id.is_none_or(|id| id == s.id))
}

/// Whether `thread_id` is a channel's conversation (not the main one nor a task's).
fn in_channel(core: &Core, thread_id: i64) -> bool {
    crate::thread::has_channel(core, thread_id).unwrap_or(false)
}

/// Where memory_add writes (design-crate-split 5.3): without `scope`, the first scope of the turn in the prompt's
/// memory section (the bot's own memory); with it, an id of one of the kinds offered that the kind lets the turn
/// write to (`ScopeKind::writable`: a project the bot leads, anyone the speaker table knows).
fn add_scope(
    core: &Core,
    turn: &Turn<'_>,
    offered: &[(&'static str, &'static str)],
    a: &AddArgs,
) -> Result<Scope, ToolOutput> {
    let Some(arg) = &a.scope else {
        let own = memory::own_scope(core, turn).map_err(unavailable)?;
        return own.ok_or_else(|| {
            ToolOutput::error("No memory to store it in by default here. Give `scope`.")
        });
    };
    let kind = offered
        .iter()
        .find(|(n, _)| *n == arg.kind.trim())
        .and_then(|(n, _)| core.scopes.get(n));
    let Some(kind) = kind else {
        let names: Vec<&str> = offered.iter().map(|(n, _)| *n).collect();
        return Err(ToolOutput::error(format!(
            "Unknown scope kind `{}`; use one of: {}.",
            arg.kind,
            names.join(", ")
        )));
    };
    let id = match arg.id {
        Some(id) => id,
        None => {
            let seen = kind.visible(core, turn, Use::Memory).map_err(unavailable)?;
            match seen.as_slice() {
                [only] => only.id,
                _ => {
                    let ids: Vec<String> = seen
                        .iter()
                        .map(|v| format!("{} ({})", v.id, v.label))
                        .collect();
                    return Err(ToolOutput::error(format!(
                        "Give the `id` of the {} to store it in{}.",
                        kind.name(),
                        if ids.is_empty() {
                            String::new()
                        } else {
                            format!(": one of {}", ids.join(", "))
                        }
                    )));
                }
            }
        }
    };
    match kind.writable(core, turn, id) {
        Ok(true) => Ok(Scope::new(kind.name(), id)),
        Ok(false) => Err(ToolOutput::error(format!(
            "You cannot store memories in {} {id} ({}). Omit `scope` to store it in your own memory.",
            kind.name(),
            kind.section().heading
        ))),
        Err(e) => Err(unavailable(e)),
    }
}

impl Describe for Add {
    fn describe(&self, channel: bool) -> ToolDef {
        ToolDef {
            name: ADD.into(),
            description: format!(
                "Add one long-term memory. Memories are permanent unless you set an expiry or a trigger. {FROZEN}"
            ),
            parameters: self.schema(channel),
        }
    }
}

impl Tool for Add {
    fn def(&self) -> ToolDef {
        self.describe(false)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let channel = in_channel(&self.core, cx.thread_id);
            let a: AddArgs = match parse(ADD, args, &self.schema(channel)) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let expires_at = match expiry(a.expires_in.as_deref(), a.expires_at.as_deref()) {
                Ok(e) => e,
                Err(e) => return ToolOutput::error(format!("{e:#}.")),
            };
            let scope = match add_scope(core, &turn(cx), &self.kinds, &a) {
                Ok(s) => s,
                Err(e) => return e,
            };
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
            finish(core, &turn(cx), "add", &visibility, r)
        })
    }
}

pub struct Update {
    pub core: Arc<Core>,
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

fn update_schema(channel: bool) -> Value {
    let mut p = change_properties(channel);
    p.insert("id".into(), json!({ "type": "integer", "description": "The memory id (#id). Find ids with memory_search." }));
    p.insert("text".into(), json!({ "type": "string", "description": "The new text: one self-contained fact. Omit to keep it." }));
    json!({ "type": "object", "properties": p, "required": ["id"] })
}

impl Describe for Update {
    fn describe(&self, channel: bool) -> ToolDef {
        ToolDef {
            name: UPDATE.into(),
            description: format!(
                "Change one long-term memory by id; fields you omit stay as they are. {FROZEN}"
            ),
            parameters: update_schema(channel),
        }
    }
}

impl Tool for Update {
    fn def(&self) -> ToolDef {
        self.describe(false)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let channel = in_channel(&self.core, cx.thread_id);
            let a: UpdateArgs = match parse(UPDATE, args, &update_schema(channel)) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let expires_at = match expiry(a.expires_in.as_deref(), a.expires_at.as_deref()) {
                Ok(e) => e,
                Err(e) => return ToolOutput::error(format!("{e:#}.")),
            };
            let m = match owned(core, &turn(cx), a.id) {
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
            finish(core, &turn(cx), "replace", &visibility, r)
        })
    }
}

pub struct Remove {
    pub core: Arc<Core>,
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

impl Describe for Remove {
    fn describe(&self, _channel: bool) -> ToolDef {
        ToolDef {
            name: REMOVE.into(),
            description: format!("Delete one long-term memory by id. {FROZEN}"),
            parameters: remove_schema(),
        }
    }
}

impl Tool for Remove {
    fn def(&self) -> ToolDef {
        self.describe(false)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: RemoveArgs = match parse(REMOVE, args, &remove_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let core = &self.core;
            let m = match owned(core, &turn(cx), a.id) {
                Ok(m) => m,
                Err(e) => return e,
            };
            let r = memory::delete(core, a.id).map(|()| format!("Removed #{}.", a.id));
            finish(core, &turn(cx), "remove", &m.visibility, r)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil;
    use crate::agent::testutil::own;

    #[tokio::test]
    async fn add_get_and_search_bump_usage() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        testutil::owns(&core);
        let bot = testutil::conversation(&core);
        let cx = ToolCx {
            thread_id: bot,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        };
        let add = Add::new(
            &core,
            &Turn {
                thread_id: cx.thread_id,
                channel: None,
                speakers: &[],
            },
        );
        let update = Update { core: core.clone() };
        let remove = Remove { core: core.clone() };
        let out = add
            .call(
                json!({"text": "Release is on Friday", "title": "Release date", "expires_in": "7d"}),
                &cx,
            )
            .await;
        assert!(!out.is_error, "{out:?}");
        let m = memory::list(&core, own(bot), None).unwrap().remove(0);
        assert_eq!(
            (m.visibility.as_str(), m.title.as_str(), m.source.as_str()),
            ("indexed", "Release date", "self")
        );
        assert!(m.expires_at.unwrap() > now_ms());
        let bad = add
            .call(json!({"text": "x", "expires_in": "soon"}), &cx)
            .await;
        assert!(bad.is_error);

        let search = Search { core: core.clone() };
        let out = search.call(json!({"query": "friday"}), &cx).await;
        assert!(!out.is_error, "{out:?}");
        let get = Get { core: core.clone() };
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

    /// The main conversation finds what the bot keeps about speakers with memory_search, marked by speaker.
    #[tokio::test]
    async fn the_main_conversation_finds_speaker_memory() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        testutil::owns(&core);
        testutil::speakers(&core, &[7]);
        let t = testutil::conversation(&core);
        let add = |scope, text: &str| {
            memory::add(&core, scope, &NewMemory::new("indexed", text, "self")).unwrap()
        };
        add(own(t), "kestrel in the global memory");
        add(crate::channel::speaker_scope(7), "kestrel about arx");
        let cx = ToolCx {
            thread_id: t,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        };
        let search = Search { core: core.clone() };
        let out = search.call(json!({"query": "kestrel"}), &cx).await;
        let text: String = out
            .content
            .iter()
            .filter_map(|c| match c {
                ioti_router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.contains("(#2, indexed, speaker 7) kestrel about arx"),
            "{text}"
        );
    }

    /// `scope` narrows memory_search to a kind or an id, and every line names its scope.
    #[tokio::test]
    async fn search_takes_a_scope() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let t = testutil::conversation(&core);
        memory::add(
            &core,
            Scope::ALL,
            &NewMemory::new("indexed", "a kestrel", "self"),
        )
        .unwrap();
        let ask = |args| async {
            let out = Search { core: core.clone() }
                .call(
                    args,
                    &ToolCx {
                        thread_id: t,
                        cwd: std::env::temp_dir(),
                        cancel: Default::default(),
                        spill_dir: None,
                        model: None,
                        writable: Vec::new(),
                    },
                )
                .await;
            format!("{out:?}")
        };
        let out = ask(json!({"query": "kestrel"})).await;
        assert!(out.contains("indexed, all 0)"), "{out}");
        let out = ask(json!({"query": "kestrel", "scope": {"kind": "all", "id": 0}})).await;
        assert!(out.contains("a kestrel"), "{out}");
        let out = ask(json!({"query": "kestrel", "scope": {"kind": "bot"}})).await;
        assert!(!out.contains("a kestrel"), "{out}");
    }
}
