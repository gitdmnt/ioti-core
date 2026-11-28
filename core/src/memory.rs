//! OWNER: CoreBots. Long-term memory (M10 v2). Every memory is permanent and has a visibility:
//! pinned (full text in the prompt), indexed (one title line in the prompt, body via search/get) or
//! search (not in the prompt). `expires_at` and structured triggers demote or flag a memory; nothing
//! here hard-deletes except `delete` (the user, the bot or forget).

use std::collections::HashSet;

use ioti_router::{Context, Message, Model, SystemBlock};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{self, Attribution};
use crate::scopes::{self, ScopeRef, Use};
use crate::tools::Turn;
use crate::{Core, now_ms, persona, stats, thread};

pub const VISIBILITIES: [&str; 3] = ["pinned", "indexed", "search"];
/// Indexed memories ranked for the prompt body and shown to the update pass.
pub const RELEVANT_LIMIT: usize = 30;
/// Pinned usage (share of its budget) above which consolidation is marked pending.
const CONSOLIDATE_AT: f64 = 0.8;
/// Index title length (chars) when a memory has no explicit title.
const TITLE_CHARS: usize = 80;

/// Trigger events per target kind.
pub const TRIGGER_EVENTS: [(&str, &[&str]); 2] = [
    ("task", &["done", "failed", "ended"]),
    ("memory", &["changed", "removed"]),
];
pub const TRIGGER_ACTIONS: [&str; 2] = ["expire", "review"];

/// The scope a memory belongs to (design-crate-split 5.3): a kind's name and one of its ids.
pub type Scope = ScopeRef;

/// Every scope whose memory `turn` reads and writes with the memory tools, in section order.
pub fn scopes(core: &Core, turn: &Turn<'_>) -> anyhow::Result<Vec<Scope>> {
    Ok(scopes::visible(core, turn, Use::Memory)?
        .into_iter()
        .map(|(s, _)| s)
        .collect())
}

/// The ids of `kind` that have memories, in order (design-crate-split 5.7.3).
pub fn scope_ids(core: &Core, kind: &str) -> anyhow::Result<Vec<i64>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT DISTINCT scope_id FROM memories WHERE scope_kind = ?1 ORDER BY scope_id",
        )?;
        let rows = st.query_map([kind], |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Deletes every memory of `scope` (`scopes::forget`), firing their `memory removed` triggers. Returns how many.
pub(crate) fn delete_scope(core: &Core, scope: Scope) -> anyhow::Result<usize> {
    let ids: Vec<i64> = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT m.id FROM memories m WHERE {}",
            scope.sql("m")
        ))?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    for id in &ids {
        delete(core, *id)?;
    }
    Ok(ids.len())
}

/// Deletes every memory about `speaker` (the person asked to be forgotten, or the owner removed them;
/// design-multi-speaker 4.7) and the speaker cards that showed them (the kind's `forget`). The threads keep the
/// person's messages. Returns how many memories went.
pub fn forget_speaker(core: &Core, speaker: i64) -> anyhow::Result<usize> {
    scopes::forget(core, crate::channel::speaker_scope(speaker))
}

/// The pinned budget of a scope (what consolidation brings it under): `pinned` for a kind whose memory is in the
/// prompt's memory section (`Section::prefix`, the bot's), the small `project` one for the others.
pub fn pinned_cap(core: &Core, b: &Budget, scope: Scope) -> usize {
    if scopes::section(core, scope.kind).prefix {
        b.pinned
    } else {
        b.project
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Memory {
    pub id: i64,
    pub scope: Scope,
    pub visibility: String,
    /// One line for the index; "" = derived from `text` (see `Memory::index_title`).
    pub title: String,
    pub text: String,
    /// user|self|update|task|consolidation|migration, optionally `kind:ref` (e.g. `task:7`).
    pub source: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Explicit only; when reached the memory is demoted to `search`.
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub hit_count: i64,
    /// Free-text condition under which this memory stops being true (judged by an LLM in P3).
    pub invalidate_note: String,
    /// A `review` trigger fired.
    pub stale: bool,
}

impl Memory {
    pub fn index_title(&self) -> String {
        if self.title.trim().is_empty() {
            derive_title(&self.text)
        } else {
            self.title.trim().to_string()
        }
    }
}

/// First line of `text`, cut to 80 chars.
pub fn derive_title(text: &str) -> String {
    let first = text.trim().lines().next().unwrap_or_default().trim();
    if first.chars().count() > TITLE_CHARS {
        format!("{}…", first.chars().take(TITLE_CHARS).collect::<String>())
    } else {
        first.to_string()
    }
}

const COLS: &str = "m.id, m.scope_kind, m.scope_id, m.visibility, m.title, m.text, m.source, m.created_at, \
                    m.updated_at, m.expires_at, m.last_used_at, m.hit_count, m.invalidate_note, m.stale";

fn row(r: &Row) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        scope: Scope::parse(&r.get::<_, String>(1)?, r.get(2)?),
        visibility: r.get(3)?,
        title: r.get(4)?,
        text: r.get(5)?,
        source: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        expires_at: r.get(9)?,
        last_used_at: r.get(10)?,
        hit_count: r.get(11)?,
        invalidate_note: r.get(12)?,
        stale: r.get(13)?,
    })
}

fn check_visibility(v: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        VISIBILITIES.contains(&v),
        "unknown memory visibility `{v}`; use one of: {}",
        VISIBILITIES.join(", ")
    );
    Ok(())
}

/// A structured trigger as written by a caller: `target` is `task:<id>` or `memory:<id>`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TriggerSpec {
    pub target: String,
    pub event: String,
    pub action: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Trigger {
    pub id: i64,
    pub memory_id: i64,
    pub target_kind: String,
    pub target_id: i64,
    pub event: String,
    pub action: String,
}

/// Parses and checks a trigger; the target must exist.
fn resolve_trigger(c: &Connection, t: &TriggerSpec) -> anyhow::Result<(String, i64)> {
    let (kind, id) = t
        .target
        .split_once(':')
        .and_then(|(k, id)| {
            Some((
                k.trim(),
                id.trim().trim_start_matches('#').parse::<i64>().ok()?,
            ))
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "trigger target `{}` must look like task:7 or memory:12",
                t.target
            )
        })?;
    let Some((_, events)) = TRIGGER_EVENTS.iter().find(|(k, _)| *k == kind) else {
        anyhow::bail!("trigger target kind `{kind}` must be task or memory");
    };
    anyhow::ensure!(
        events.contains(&t.event.as_str()),
        "trigger event `{}` is not valid for {kind}; use one of: {}",
        t.event,
        events.join(", ")
    );
    anyhow::ensure!(
        TRIGGER_ACTIONS.contains(&t.action.as_str()),
        "trigger action `{}` must be expire or review",
        t.action
    );
    let table = match kind {
        "task" => "tasks",
        _ => "memories",
    };
    let exists = c
        .query_row(
            &format!("SELECT 1 FROM {table} WHERE id = ?1"),
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    anyhow::ensure!(exists, "trigger target {kind} {id} does not exist");
    Ok((kind.to_string(), id))
}

fn insert_triggers(c: &Connection, memory_id: i64, triggers: &[TriggerSpec]) -> anyhow::Result<()> {
    for t in triggers {
        let (kind, target) = resolve_trigger(c, t)?;
        c.execute(
            "INSERT INTO memory_triggers(memory_id, target_kind, target_id, event, action) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![memory_id, kind, target, t.event, t.action],
        )?;
    }
    Ok(())
}

pub fn triggers(core: &Core, memory_id: i64) -> anyhow::Result<Vec<Trigger>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, memory_id, target_kind, target_id, event, action FROM memory_triggers WHERE memory_id = ?1 ORDER BY id",
        )?;
        let rows = st.query_map([memory_id], |r| {
            Ok(Trigger {
                id: r.get(0)?,
                memory_id: r.get(1)?,
                target_kind: r.get(2)?,
                target_id: r.get(3)?,
                event: r.get(4)?,
                action: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Every trigger of a scope's memories (the memory view).
pub fn triggers_in(core: &Core, scope: Scope) -> anyhow::Result<Vec<Trigger>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT t.id, t.memory_id, t.target_kind, t.target_id, t.event, t.action
             FROM memory_triggers t JOIN memories m ON m.id = t.memory_id WHERE {} ORDER BY t.id",
            scope.sql("m")
        ))?;
        let rows = st.query_map([], |r| {
            Ok(Trigger {
                id: r.get(0)?,
                memory_id: r.get(1)?,
                target_kind: r.get(2)?,
                target_id: r.get(3)?,
                event: r.get(4)?,
                action: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Adds one trigger without otherwise touching the memory (unlike `update`, it keeps `stale`).
pub fn add_trigger(core: &Core, memory_id: i64, t: &TriggerSpec) -> anyhow::Result<()> {
    get(core, memory_id)?;
    core.db
        .with(|c| insert_triggers(c, memory_id, std::slice::from_ref(t)))
}

pub fn delete_trigger(core: &Core, id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute("DELETE FROM memory_triggers WHERE id = ?1", [id])?;
        Ok(())
    })
}

/// Fires the triggers waiting on `(kind, target_id)` for any of `events`: `expire` demotes the memory to
/// `search`, `review` marks it stale. Fired triggers are deleted. Returns the number fired.
/// ponytail: a demotion or stale flag does not itself emit `memory changed` (no cascades); only text edits and deletes do.
pub fn fire(core: &Core, kind: &str, target_id: i64, events: &[&str]) -> anyhow::Result<usize> {
    let now = now_ms();
    core.db.with(|c| {
        let tx = c.transaction()?;
        let mut fired = 0;
        for event in events {
            let rows: Vec<(i64, i64, String)> = {
                let mut st = tx.prepare(
                    "SELECT id, memory_id, action FROM memory_triggers WHERE target_kind = ?1 AND target_id = ?2 AND event = ?3",
                )?;
                st.query_map(params![kind, target_id, event], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?
            };
            for (id, memory_id, action) in rows {
                let sql = if action == "expire" {
                    "UPDATE memories SET visibility = 'search', updated_at = ?2 WHERE id = ?1"
                } else {
                    "UPDATE memories SET stale = 1, updated_at = ?2 WHERE id = ?1"
                };
                tx.execute(sql, params![memory_id, now])?;
                tx.execute("DELETE FROM memory_triggers WHERE id = ?1", [id])?;
                tracing::info!("memory #{memory_id}: {kind} {target_id} {event} -> {action}");
                fired += 1;
            }
        }
        tx.commit()?;
        Ok(fired)
    })
}

/// `fire`, logging instead of failing (state changes must not fail because of memory).
pub fn fire_logged(core: &Core, kind: &str, target_id: i64, events: &[&str]) {
    if let Err(e) = fire(core, kind, target_id, events) {
        tracing::warn!("memory triggers for {kind} {target_id}: {e:#}");
    }
}

/// A memory to add. `visibility` defaults to `indexed`, `source` to `self`.
#[derive(Clone, Debug, Default)]
pub struct NewMemory {
    pub text: String,
    pub visibility: Option<String>,
    pub title: Option<String>,
    pub source: String,
    pub expires_at: Option<i64>,
    pub invalidate_note: Option<String>,
    pub triggers: Vec<TriggerSpec>,
}

impl NewMemory {
    pub fn new(visibility: &str, text: &str, source: &str) -> Self {
        Self {
            text: text.into(),
            visibility: Some(visibility.into()),
            source: source.into(),
            ..Default::default()
        }
    }
}

/// Adds a memory. Never fails for budget reasons: passing 80% of the pinned budget marks consolidation pending.
pub fn add(core: &Core, scope: Scope, m: &NewMemory) -> anyhow::Result<i64> {
    let visibility = m.visibility.as_deref().unwrap_or("indexed");
    check_visibility(visibility)?;
    let text = m.text.trim();
    anyhow::ensure!(
        !text.is_empty(),
        "memory text is empty; provide the fact to store"
    );
    let now = now_ms();
    let source = if m.source.is_empty() {
        "self"
    } else {
        &m.source
    };
    let id = core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO memories(scope_kind, scope_id, visibility, title, text, source, created_at, updated_at, expires_at, invalidate_note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9)",
            params![
                scope.kind,
                scope.id,
                visibility,
                m.title.as_deref().unwrap_or("").trim(),
                text,
                source,
                now,
                m.expires_at,
                m.invalidate_note.as_deref().unwrap_or("").trim(),
            ],
        )?;
        let id = tx.last_insert_rowid();
        insert_triggers(&tx, id, &m.triggers)?;
        tx.commit()?;
        Ok(id)
    })?;
    check_budget(core, scope);
    Ok(id)
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Memory> {
    core.db.with(|c| {
        c.query_row(
            &format!("SELECT {COLS} FROM memories m WHERE m.id = ?1"),
            [id],
            row,
        )
        .map_err(|_| anyhow::anyhow!("memory {id} does not exist"))
    })
}

/// Field changes; `None` keeps the field. `triggers` are added to the existing ones.
#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub text: Option<String>,
    pub visibility: Option<String>,
    pub title: Option<String>,
    /// `Some(None)` clears the expiry.
    pub expires_at: Option<Option<i64>>,
    pub invalidate_note: Option<String>,
    pub stale: Option<bool>,
    pub triggers: Vec<TriggerSpec>,
}

impl Patch {
    pub fn text(text: &str) -> Self {
        Self {
            text: Some(text.into()),
            ..Default::default()
        }
    }

    pub fn visibility(visibility: &str) -> Self {
        Self {
            visibility: Some(visibility.into()),
            ..Default::default()
        }
    }
}

/// Applies `p`. A text change fires `memory changed` triggers and moves a derived title along;
/// re-promoting an expired memory clears its past expiry; any edit clears `stale` unless `p.stale` is set.
pub fn update(core: &Core, id: i64, p: &Patch) -> anyhow::Result<()> {
    let m = get(core, id)?;
    let now = now_ms();
    let text = match &p.text {
        Some(t) => {
            let t = t.trim();
            anyhow::ensure!(
                !t.is_empty(),
                "memory text is empty; delete the memory instead"
            );
            t.to_string()
        }
        None => m.text.clone(),
    };
    let text_changed = text != m.text;
    let visibility = p.visibility.clone().unwrap_or(m.visibility.clone());
    check_visibility(&visibility)?;
    let title = match &p.title {
        Some(t) => t.trim().to_string(),
        None if text_changed && m.title == derive_title(&m.text) => derive_title(&text),
        None => m.title.clone(),
    };
    let mut expires_at = p.expires_at.unwrap_or(m.expires_at);
    if p.expires_at.is_none() && visibility != "search" && expires_at.is_some_and(|e| e <= now) {
        expires_at = None;
    }
    let note = p
        .invalidate_note
        .as_deref()
        .map(str::trim)
        .unwrap_or(&m.invalidate_note)
        .to_string();
    let stale = p.stale.unwrap_or(false);
    core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE memories SET text = ?2, visibility = ?3, title = ?4, expires_at = ?5, invalidate_note = ?6, stale = ?7, updated_at = ?8 WHERE id = ?1",
            params![id, text, visibility, title, expires_at, note, stale, now],
        )?;
        insert_triggers(&tx, id, &p.triggers)?;
        tx.commit()?;
        Ok(())
    })?;
    if text_changed {
        fire_logged(core, "memory", id, &["changed"]);
    }
    check_budget(core, m.scope);
    Ok(())
}

/// Hard delete (user, bot or update pass). Fires the `memory removed` triggers of other memories.
pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute("DELETE FROM memories WHERE id = ?1", [id])?;
        Ok(())
    })?;
    fire_logged(core, "memory", id, &["removed"]);
    Ok(())
}

/// Bumps `hit_count` and `last_used_at` (search and get results an agent actually saw).
pub fn touch(core: &Core, ids: &[i64]) -> anyhow::Result<()> {
    let now = now_ms();
    core.db.with(|c| {
        let tx = c.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE memories SET hit_count = hit_count + 1, last_used_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// Memories of a scope, oldest first.
pub fn list(core: &Core, scope: Scope, visibility: Option<&str>) -> anyhow::Result<Vec<Memory>> {
    list_in(core, &[scope], visibility)
}

/// The WHERE condition on `memories m` for any of `scopes` (none: no row).
fn scopes_sql(scopes: &[Scope]) -> String {
    if scopes.is_empty() {
        return "0".into();
    }
    let any: Vec<String> = scopes.iter().map(|s| s.sql("m")).collect();
    format!("({})", any.join(" OR "))
}

/// Memories of any of `scopes`, oldest first.
fn list_in(core: &Core, scopes: &[Scope], visibility: Option<&str>) -> anyhow::Result<Vec<Memory>> {
    core.db.with(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT {COLS} FROM memories m WHERE {} AND (?1 IS NULL OR m.visibility = ?1) ORDER BY m.created_at, m.id",
            scopes_sql(scopes)
        ))?;
        let rows = stmt.query_map(params![visibility], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Full-text search over text, title and invalidate_note ([`FullText`]: any of the query's terms). Not counted
/// as use: callers that show results to an agent `touch` them.
pub fn search(
    core: &Core,
    scope: Scope,
    query: &str,
    visibility: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<Memory>> {
    Ok(search_scored(core, scope, query, visibility, limit)?
        .into_iter()
        .map(|(m, _)| m)
        .collect())
}

/// [`search`], each match with its relevance ([`FullText::score_sql`]), in the same order.
pub fn search_scored(
    core: &Core,
    scope: Scope,
    query: &str,
    visibility: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<(Memory, f64)>> {
    let ft = FullText::new(query);
    let found = if ft.is_empty() {
        Vec::new()
    } else {
        let q = ft.sql("memories_fts", "m.id", MEMORY_TEXT);
        core.db.with(|c| {
            // Rows and, per short term, rows holding it: the idf of the short terms' share of the score.
            let (rows, df) = match ft.df_sql("memories m", MEMORY_TEXT) {
                Some(sql) => c.query_row(&sql, [], |r| {
                    let df = (1..=ft.short.len())
                        .map(|i| Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0)))
                        .collect::<rusqlite::Result<_>>()?;
                    Ok((r.get(0)?, df))
                })?,
                None => (0, Vec::new()),
            };
            let mut stmt = c.prepare(&format!(
                "{} SELECT {COLS}, {} FROM memories m {}
                 WHERE {} AND {} AND (?1 IS NULL OR m.visibility = ?1)
                 ORDER BY {}, m.updated_at DESC, m.id DESC LIMIT ?2",
                q.with,
                ft.score_sql(MEMORY_TEXT, rows, &df),
                q.join,
                q.filter,
                scope.sql("m"),
                q.order
            ))?;
            let rows = stmt.query_map(params![visibility, limit as i64], |r| {
                Ok((row(r)?, r.get::<_, f64>(COLS.split(',').count())?))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?
    };
    let op = if found.is_empty() {
        "search_miss"
    } else {
        "search_hit"
    };
    // ponytail: every search also looks at the shared memory; its misses would count each search twice.
    if found.is_empty() && scope == Scope::ALL {
        return Ok(found);
    }
    if let Err(e) = stats::record_memory_op(core, crate::bots::scope_bot(scope), op, visibility, 1)
    {
        tracing::warn!("record_memory_op failed: {e:#}");
    }
    Ok(found)
}

/// The memory columns a [`FullText`] query reads (those `memories_fts` indexes).
const MEMORY_TEXT: &[&str] = &["m.text", "m.title", "m.invalidate_note"];

/// A full-text query over the trigram FTS5 indexes (`memories_fts`, `events_fts`): a row matches when it
/// holds any of the terms. Terms of 3 or more characters go to FTS5, which matches them as substrings and
/// ranks by bm25; shorter ones (`記憶`, `SK`), which no trigram holds, are checked on the text itself: ASCII
/// ones as whole words (`SK` not in `task`), others as substrings.
pub(crate) struct FullText {
    long: Vec<String>,
    short: Vec<String>,
}

/// SQL of a [`FullText`] query: `with` starts the statement, `join` follows the searched table, `filter`
/// goes in WHERE, `order` leads ORDER BY (FTS matches by bm25, then rows by how many short terms they hold).
pub(crate) struct FullTextSql {
    pub with: String,
    pub join: String,
    pub filter: String,
    pub order: String,
}

impl FullText {
    pub(crate) fn new(q: &str) -> Self {
        let mut terms: Vec<String> = Vec::new();
        for word in words(q) {
            for t in std::iter::once(word.to_string()).chain(word_pieces(word)) {
                let t = t.to_ascii_lowercase();
                if !terms.contains(&t) {
                    terms.push(t);
                }
            }
        }
        terms.truncate(64);
        let (long, short) = terms.into_iter().partition(|t| t.chars().count() >= 3);
        Self { long, short }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.long.is_empty() && self.short.is_empty()
    }

    /// Lowercased terms, for finding where a match is in a text.
    pub(crate) fn terms(&self) -> impl Iterator<Item = &str> {
        self.long.iter().chain(&self.short).map(String::as_str)
    }

    /// `table` is the FTS5 table, `rowid` the searched rows' id expression and `cols` the text columns
    /// short terms are looked for in. Terms are alphanumeric, so they are inlined as SQL literals.
    pub(crate) fn sql(&self, table: &str, rowid: &str, cols: &[&str]) -> FullTextSql {
        let hits = self
            .short
            .iter()
            .map(|t| {
                let any: Vec<String> = cols.iter().map(|c| short_match(c, t)).collect();
                format!("({})", any.join(" OR "))
            })
            .collect::<Vec<_>>()
            .join(" + ");
        if self.long.is_empty() {
            return FullTextSql {
                with: String::new(),
                join: String::new(),
                filter: if hits.is_empty() {
                    "0".into()
                } else {
                    format!("{hits} > 0")
                },
                order: if hits.is_empty() {
                    "1".into()
                } else {
                    format!("{hits} DESC")
                },
            };
        }
        let phrases: Vec<String> = self
            .long
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        let with = format!(
            "WITH ft AS MATERIALIZED (SELECT rowid AS id, bm25({table}) AS score FROM {table} WHERE {table} MATCH '{}')",
            phrases.join(" OR ").replace('\'', "''")
        );
        if hits.is_empty() {
            return FullTextSql {
                with,
                join: format!("JOIN ft ON ft.id = {rowid}"),
                filter: "1".into(),
                order: "ft.score".into(),
            };
        }
        FullTextSql {
            with,
            join: format!("LEFT JOIN ft ON ft.id = {rowid}"),
            filter: format!("(ft.id IS NOT NULL OR {hits} > 0)"),
            order: format!("ft.score IS NULL, ft.score, {hits} DESC"),
        }
    }

    /// SQL counting, over `from` (rows of the FTS table's content), the rows and, for each short term, the
    /// rows holding it in `cols`; `None` without short terms. Feeds [`FullText::score_sql`].
    pub(crate) fn df_sql(&self, from: &str, cols: &[&str]) -> Option<String> {
        if self.short.is_empty() {
            return None;
        }
        let sums: Vec<String> = self
            .short
            .iter()
            .map(|t| {
                let any: Vec<String> = cols.iter().map(|c| short_match(c, t)).collect();
                format!("sum({})", any.join(" OR "))
            })
            .collect();
        Some(format!("SELECT count(*), {} FROM {from}", sums.join(", ")))
    }

    /// SQL of a match's relevance, higher closer, for the statement [`FullText::sql`] builds: the bm25 FTS5
    /// gives its long terms with the sign turned (FTS5's is negative), plus for each short term it holds what
    /// FTS5's bm25 gives one occurrence of a term in a row of average length, the term's idf
    /// `ln((N - n + 0.5) / (n + 0.5))` (at least 1e-6), `n` of the `rows` rows holding it (`df`, from
    /// [`FullText::df_sql`]).
    pub(crate) fn score_sql(&self, cols: &[&str], rows: i64, df: &[i64]) -> String {
        let mut parts = Vec::new();
        if !self.long.is_empty() {
            parts.push("-COALESCE(ft.score, 0)".to_string());
        }
        for (t, n) in self.short.iter().zip(df) {
            let (rows, n) = (rows as f64, *n as f64);
            let idf = ((rows - n + 0.5) / (n + 0.5)).ln().max(1e-6);
            let any: Vec<String> = cols.iter().map(|c| short_match(c, t)).collect();
            parts.push(format!("({}) * {idf:.6}", any.join(" OR ")));
        }
        if parts.is_empty() {
            return "0.0".into();
        }
        format!("(0.0 + {})", parts.join(" + "))
    }
}

/// SQL: does `col` hold the short term `t` (ASCII as a whole word, else as a substring)?
fn short_match(col: &str, t: &str) -> String {
    let t = t.replace('\'', "''");
    if t.is_ascii() {
        format!("(' ' || lower({col}) || ' ') GLOB '*[^a-z0-9]{t}[^a-z0-9]*'")
    } else {
        format!("instr(lower({col}), '{t}') > 0")
    }
}

/// Script of a character, for cutting Japanese text into words.
#[derive(Clone, Copy, PartialEq)]
enum Script {
    Han,
    Katakana,
    Hiragana,
    Other,
}

fn script(c: char) -> Script {
    match c {
        '\u{3041}'..='\u{309F}' => Script::Hiragana,
        '\u{30A0}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF66}'..='\u{FF9F}' => {
            Script::Katakana
        }
        '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{3FFFF}'
        | '々'
        | '〆' => Script::Han,
        _ => Script::Other,
    }
}

/// Hiragana that stand alone as particles; any other single one between kanji is okurigana inside a word.
const PARTICLES: &str = "のをはがにでともへやか";

/// The words of a query: its runs of letters and digits, at most 32.
fn words(q: &str) -> impl Iterator<Item = &str> {
    q.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(32)
}

/// The content words of `q` ([`word_pieces`] of each of its words), lowercased, each once: what is left of a
/// message without its particles, endings and single characters (`作業して` → `作業`, `続けて` → none).
pub(crate) fn content_words(q: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in words(q).flat_map(word_pieces) {
        let t = t.to_ascii_lowercase();
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// The content words of a word without spaces (a Japanese sentence has none): runs of kanji, of katakana and
/// of other letters or digits, 2 characters or more. Hiragana runs (particles, endings) are dropped, except
/// that a lone non-particle one between kanji joins them (`埋め込み` → `埋め込`). A word of one such run is
/// its own content word (`記憶`, `OK`); one of hiragana only, or of a single character, has none.
fn word_pieces(word: &str) -> Vec<String> {
    let mut runs: Vec<(Script, String)> = Vec::new();
    for c in word.chars() {
        let s = script(c);
        match runs.last_mut() {
            Some((r, t)) if *r == s => t.push(c),
            _ => runs.push((s, c.to_string())),
        }
    }
    let mut joined: Vec<(Script, String)> = Vec::new();
    let mut i = 0;
    while i < runs.len() {
        let (s, t) = &runs[i];
        let okurigana = *s == Script::Hiragana
            && t.chars().count() == 1
            && !PARTICLES.contains(t.as_str())
            && matches!(joined.last(), Some((Script::Han, _)))
            && matches!(runs.get(i + 1), Some((Script::Han, _)));
        if okurigana {
            let last = &mut joined.last_mut().unwrap().1;
            last.push_str(t);
            last.push_str(&runs[i + 1].1);
            i += 2;
        } else {
            joined.push(runs[i].clone());
            i += 1;
        }
    }
    joined
        .into_iter()
        .filter(|(s, t)| *s != Script::Hiragana && t.chars().count() >= 2)
        .map(|(_, t)| t)
        .collect()
}

/// Memories of one visibility ranked for `query`: full-text matches first ([`FullText`]), then the most recent,
/// up to `limit`.
pub fn relevant(
    core: &Core,
    scope: Scope,
    visibility: &str,
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<Memory>> {
    relevant_in(core, &[scope], visibility, query, limit)
}

/// [`relevant`] over any of `scopes`.
fn relevant_in(
    core: &Core,
    scopes: &[Scope],
    visibility: &str,
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<Memory>> {
    let ft = FullText::new(query);
    let sc = scopes_sql(scopes);
    core.db.with(|c| {
        let mut out: Vec<Memory> = Vec::new();
        if !ft.is_empty() {
            let q = ft.sql("memories_fts", "m.id", MEMORY_TEXT);
            let mut stmt = c.prepare(&format!(
                "{} SELECT {COLS} FROM memories m {}
                 WHERE {} AND m.visibility = ?1 AND {sc}
                 ORDER BY {}, m.created_at DESC, m.id DESC LIMIT ?2",
                q.with, q.join, q.filter, q.order
            ))?;
            out = stmt
                .query_map(params![visibility, limit as i64], row)?
                .collect::<rusqlite::Result<_>>()?;
        }
        let mut stmt = c.prepare(&format!(
            "SELECT {COLS} FROM memories m WHERE m.visibility = ?1 AND {sc} ORDER BY m.created_at DESC, m.id DESC LIMIT ?2"
        ))?;
        for m in stmt.query_map(params![visibility, limit as i64], row)? {
            let m = m?;
            if out.len() < limit && !out.iter().any(|o| o.id == m.id) {
                out.push(m);
            }
        }
        Ok(out)
    })
}

/// Demotes memories whose `expires_at` has passed to `search` (they stay searchable). Returns how many.
pub fn demote_expired(core: &Core) -> anyhow::Result<usize> {
    core.db.with(|c| {
        Ok(c.execute(
            "UPDATE memories SET visibility = 'search', updated_at = ?1
             WHERE expires_at IS NOT NULL AND expires_at <= ?1 AND visibility != 'search'",
            [now_ms()],
        )?)
    })
}

// ---------- budget ----------

/// Prompt budget in estimated tokens (settings `memory_budget_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub total: usize,
    pub pinned: usize,
    pub index: usize,
    /// Bodies of the indexed memories most relevant to the latest user message.
    pub ranked: usize,
    /// What `project_list` shows of one project's memory (also the cap before its lead bot consolidates).
    pub project: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            total: 6_000,
            pinned: 3_000,
            index: 1_000,
            ranked: 1_500,
            project: 500,
        }
    }
}

pub const BUDGET_KEYS: [&str; 5] = [
    "memory_budget_total",
    "memory_budget_pinned",
    "memory_budget_index",
    "memory_budget_ranked",
    "memory_budget_project",
];

pub fn budget(core: &Core) -> Budget {
    let d = Budget::default();
    let get = |key: &str, default: usize| -> usize {
        core.db
            .setting::<usize>(key)
            .ok()
            .flatten()
            .unwrap_or(default)
    };
    Budget {
        total: get(BUDGET_KEYS[0], d.total),
        pinned: get(BUDGET_KEYS[1], d.pinned),
        index: get(BUDGET_KEYS[2], d.index),
        ranked: get(BUDGET_KEYS[3], d.ranked),
        project: get(BUDGET_KEYS[4], d.project),
    }
}

/// Estimated tokens: UTF-8 bytes / 4, as in `compaction::estimate` (close to one token per CJK char).
pub fn tokens(s: &str) -> usize {
    s.len().div_ceil(4)
}

/// Marks consolidation pending for the bot that consolidates the scope (`bots::consolidating_bot`) when its pinned
/// memory passes 80% of its budget. Logs instead of failing: writes never fail for budget reasons.
fn check_budget(core: &Core, scope: Scope) {
    let r = (|| -> anyhow::Result<()> {
        let b = budget(core);
        let cap = pinned_cap(core, &b, scope);
        let Some(bot) = crate::bots::consolidating_bot(core, scope)? else {
            return Ok(());
        };
        let used: usize = list(core, scope, Some("pinned"))?
            .iter()
            .map(|m| tokens(&line_full(m)))
            .sum();
        if used as f64 > cap as f64 * CONSOLIDATE_AT {
            core.db.with(|c| {
                c.execute(
                    "UPDATE bots SET memory_consolidate_pending = 1 WHERE id = ?1",
                    [bot],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    })();
    if let Err(e) = r {
        tracing::warn!("memory budget check: {e:#}");
    }
}

/// Set by writes past 80% of the pinned budget; consolidation (M10 P2) clears it.
pub fn consolidation_pending(core: &Core, bot_id: i64) -> anyhow::Result<bool> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT memory_consolidate_pending FROM bots WHERE id = ?1",
            [bot_id],
            |r| r.get(0),
        )?)
    })
}

// ---------- rendering ----------

fn stale_mark(m: &Memory) -> &'static str {
    if m.stale { " [needs review]" } else { "" }
}

fn line_full(m: &Memory) -> String {
    format!("- (#{}) {}{}\n", m.id, m.text, stale_mark(m))
}

fn line_dated(m: &Memory) -> String {
    format!(
        "- (#{}, {}) {}{}\n",
        m.id,
        date(m.created_at),
        m.text,
        stale_mark(m)
    )
}

fn line_index(m: &Memory) -> String {
    format!("- #{} {}{}\n", m.id, m.index_title(), stale_mark(m))
}

fn date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default()
}

/// Most valuable first: hit_count, then last use, then last update.
fn by_priority(items: &mut [Memory]) {
    items.sort_by(|a, b| {
        (b.hit_count, b.last_used_at, b.updated_at, b.id).cmp(&(
            a.hit_count,
            a.last_used_at,
            a.updated_at,
            a.id,
        ))
    });
}

/// Takes items in order while their lines fit in `budget`; the first that does not fit and everything
/// after it overflow (so overflow is always the lowest-priority tail). Returns (kept, overflow, used).
fn fit(
    items: Vec<Memory>,
    budget: usize,
    line: fn(&Memory) -> String,
) -> (Vec<Memory>, Vec<Memory>, usize) {
    let mut used = 0;
    let mut kept = Vec::new();
    let mut rest = items.into_iter();
    while let Some(m) = rest.next() {
        let t = tokens(&line(&m));
        if used + t > budget {
            let mut overflow = vec![m];
            overflow.extend(rest);
            return (kept, overflow, used);
        }
        used += t;
        kept.push(m);
    }
    (kept, Vec::new(), used)
}

fn chronological(mut items: Vec<Memory>, line: fn(&Memory) -> String) -> String {
    items.sort_by_key(|m| (m.created_at, m.id));
    items.iter().map(line).collect()
}

const INDEX_HEADER: &str =
    "# Memory index (titles only; read one with `memory_get`, or use `memory_search`)\n\n";

fn more_line(n: usize) -> String {
    format!("- ({n} more not shown; find them with `memory_search`)\n")
}

/// The memory section of the frozen prefix over `scopes` (those of the turn whose kind's `Section::prefix` is set,
/// `prefix_scopes`), within `b`: pinned bodies (the overflow becomes index lines, lowest priority first), the
/// indexed bodies most relevant to `query`, and the index (id + title) of the other indexed memories. Project
/// memory is not here: the bot reads it with `project_list`.
pub fn render(core: &Core, scopes: &[Scope], query: &str, b: &Budget) -> anyhow::Result<String> {
    Ok(render_measured(core, scopes, query, b)?.0)
}

/// The scopes `turn` sees whose memory is in the prompt's memory section, in section order.
pub fn prefix_scopes(core: &Core, turn: &Turn<'_>) -> anyhow::Result<Vec<Scope>> {
    Ok(scopes(core, turn)?
        .into_iter()
        .filter(|s| scopes::section(core, s.kind).prefix)
        .collect())
}

/// Where the turn's memory goes by default (`memory_add` without `scope`, the update pass): the first of
/// `prefix_scopes`, the bot's own memory in the ioti app. None when the turn sees none.
pub fn own_scope(core: &Core, turn: &Turn<'_>) -> anyhow::Result<Option<Scope>> {
    Ok(prefix_scopes(core, turn)?.first().copied())
}

/// The bot the stats count the turn's memory ops for (`memory_ops.bot_id`): that of its own scope, if a bot's.
pub(crate) fn stats_bot(core: &Core, turn: &Turn<'_>) -> Option<i64> {
    own_scope(core, turn)
        .ok()
        .flatten()
        .and_then(crate::bots::scope_bot)
}

/// One section of the memory prompt: estimated tokens rendered, its budget, and what showing every
/// memory of the section would take (`wanted > used` means some were cut to index lines or left out).
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Meter {
    pub used: usize,
    pub budget: usize,
    pub wanted: usize,
}

/// Budget use of a scope's memory prompt (the memory view's meter).
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Usage {
    pub total: Meter,
    pub pinned: Meter,
    /// Bodies of relevant indexed memories (ranked with an empty query, i.e. newest first).
    pub ranked: Meter,
    pub index: Meter,
    pub project: Meter,
    /// Pinned or indexed memories that neither render nor have an index line.
    pub hidden: usize,
}

fn sum(items: &[Memory], line: fn(&Memory) -> String) -> usize {
    items.iter().map(|m| tokens(&line(m))).sum()
}

/// A scope of the prompt's memory section (the bot's): the sections of `render` with an empty query, over it and
/// the shared memory every turn sees. Another (a project's): the lead bot's view of the project (`project`, as a
/// fully shown project) and a one-scope prompt (`pinned` and `index`).
pub fn usage(core: &Core, scope: Scope) -> anyhow::Result<Usage> {
    let b = budget(core);
    match scopes::section(core, scope.kind).prefix {
        true => {
            let mut with = vec![scope];
            if scope != Scope::ALL {
                with.push(Scope::ALL);
            }
            Ok(render_measured(core, &with, "", &b)?.1)
        }
        false => {
            demote_expired(core)?;
            let mut pinned = list(core, scope, Some("pinned"))?;
            let mut indexed = list(core, scope, Some("indexed"))?;
            by_priority(&mut pinned);
            by_priority(&mut indexed);
            let wanted_p = sum(&pinned, line_full);
            let (_, overflow, used_p) = fit(pinned.clone(), b.pinned, line_full);
            let mut candidates = overflow;
            candidates.extend(indexed.iter().cloned());
            let wanted_i = sum(&candidates, line_index);
            let (_, rest, used_i) = fit(candidates, b.index, line_index);
            let (_, overflow, lead_p) = fit(pinned, b.project, line_full);
            let mut lead = overflow;
            lead.extend(indexed);
            let wanted_lead = wanted_p + sum(&lead, line_index);
            let (_, _, lead_i) = fit(lead, b.project - lead_p, line_index);
            let used = used_p + used_i;
            Ok(Usage {
                total: Meter {
                    used,
                    budget: b.pinned + b.index,
                    wanted: wanted_p + wanted_i,
                },
                pinned: Meter {
                    used: used_p,
                    budget: b.pinned,
                    wanted: wanted_p,
                },
                index: Meter {
                    used: used_i,
                    budget: b.index,
                    wanted: wanted_i,
                },
                project: Meter {
                    used: lead_p + lead_i,
                    budget: b.project,
                    wanted: wanted_lead,
                },
                ranked: Meter::default(),
                hidden: rest.len(),
            })
        }
    }
}

fn render_measured(
    core: &Core,
    scopes: &[Scope],
    query: &str,
    b: &Budget,
) -> anyhow::Result<(String, Usage)> {
    demote_expired(core)?;
    let mut left = b.total;
    let mut out = String::new();
    let mut u = Usage::default();

    let mut pinned = list_in(core, scopes, Some("pinned"))?;
    by_priority(&mut pinned);
    u.pinned.wanted = sum(&pinned, line_full);
    u.pinned.budget = b.pinned;
    let (kept, overflow, used) = fit(pinned, b.pinned.min(left), line_full);
    u.pinned.used = used;
    left -= used;
    if !kept.is_empty() {
        out.push_str("# Pinned memory\n\n");
        out.push_str(&chronological(kept, line_full));
    }

    let ranked = relevant_in(core, scopes, "indexed", query, RELEVANT_LIMIT)?;
    u.ranked.wanted = sum(&ranked, line_dated);
    u.ranked.budget = b.ranked;
    let (shown, _, used) = fit(ranked, b.ranked.min(left), line_dated);
    u.ranked.used = used;
    left -= used;
    let shown_ids: HashSet<i64> = shown.iter().map(|m| m.id).collect();
    if !shown.is_empty() {
        out.push_str("\n# Relevant memory (indexed)\n\n");
        out.push_str(&chronological(shown, line_dated));
    }

    let mut indexed: Vec<Memory> = list_in(core, scopes, Some("indexed"))?
        .into_iter()
        .filter(|m| !shown_ids.contains(&m.id))
        .collect();
    by_priority(&mut indexed);
    let mut candidates = overflow;
    candidates.extend(indexed);
    u.index.wanted = sum(&candidates, line_index);
    u.index.budget = b.index;
    let (lines, rest, used) = fit(candidates, b.index.min(left), line_index);
    u.index.used = used;
    u.hidden = rest.len();
    if !lines.is_empty() || !rest.is_empty() {
        out.push('\n');
        out.push_str(INDEX_HEADER);
        out.push_str(&chronological(lines, line_index));
        if !rest.is_empty() {
            out.push_str(&more_line(rest.len()));
        }
    }

    let out = out.trim().to_string();
    u.total = Meter {
        used: tokens(&out),
        budget: b.total,
        wanted: u.pinned.wanted + u.ranked.wanted + u.index.wanted,
    };
    Ok((out, u))
}

/// One scope's pinned bodies plus the index of the rest (sub-agent prompts), within the pinned and index budgets.
pub fn render_for_prompt(core: &Core, scope: Scope) -> anyhow::Result<String> {
    demote_expired(core)?;
    let b = budget(core);
    let mut pinned = list(core, scope, Some("pinned"))?;
    by_priority(&mut pinned);
    let (kept, overflow, _) = fit(pinned, b.pinned, line_full);
    let mut indexed = list(core, scope, Some("indexed"))?;
    by_priority(&mut indexed);
    let mut candidates = overflow;
    candidates.extend(indexed);
    let (lines, rest, _) = fit(candidates, b.index, line_index);
    let mut out = String::new();
    if !kept.is_empty() {
        out.push_str("## Pinned\n\n");
        out.push_str(&chronological(kept, line_full));
    }
    if !lines.is_empty() || !rest.is_empty() {
        out.push_str(if out.is_empty() {
            "## Index\n\n"
        } else {
            "\n## Index\n\n"
        });
        out.push_str(&chronological(lines, line_index));
        if !rest.is_empty() {
            out.push_str(&more_line(rest.len()));
        }
    }
    Ok(out)
}

/// `- (#id, visibility, YYYY-MM-DD) [title] text` lines (update pass input).
fn render_items(items: &[Memory]) -> String {
    items
        .iter()
        .map(|m| {
            let title = if m.title.is_empty() {
                String::new()
            } else {
                format!("[{}] ", m.title)
            };
            format!(
                "- (#{}, {}, {}) {title}{}{}\n",
                m.id,
                m.visibility,
                date(m.created_at),
                m.text,
                stale_mark(m)
            )
        })
        .collect()
}

/// `30m`, `12h`, `7d`, `2w` -> milliseconds.
pub fn parse_duration(s: &str) -> anyhow::Result<i64> {
    let s = s.trim();
    let bad = || anyhow::anyhow!("duration `{s}` must look like 30m, 12h, 7d or 2w");
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: i64 = n.parse().map_err(|_| bad())?;
    let unit_ms = match unit.trim() {
        "m" | "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return Err(bad()),
    };
    Ok(n * unit_ms)
}

/// `YYYY-MM-DD` (local midnight) or RFC 3339 -> epoch ms.
pub fn parse_time(s: &str) -> anyhow::Result<i64> {
    let s = s.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(t.timestamp_millis());
    }
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| anyhow::anyhow!("time `{s}` must be YYYY-MM-DD or RFC 3339"))?;
    d.and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
        .map(|t| t.timestamp_millis())
        .ok_or_else(|| anyhow::anyhow!("time `{s}` does not exist in the local time zone"))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateReport {
    pub added: usize,
    /// replace and set ops.
    pub replaced: usize,
    pub removed: usize,
    /// Ops dropped: unseen ids, bad visibilities, USER.md edits that stayed over its cap.
    pub rejected: usize,
    /// USER.md was rewritten or appended to.
    pub user_md: bool,
}

#[derive(Deserialize)]
struct Ops {
    #[serde(default)]
    ops: Vec<Op>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Add {
        #[serde(default)]
        visibility: Option<String>,
        #[serde(default)]
        title: Option<String>,
        text: String,
        #[serde(default)]
        expires_in: Option<String>,
    },
    /// In a channel: a memory about `speaker` (`s3`), one of the turn's speakers.
    SpeakerAdd {
        speaker: Value,
        #[serde(default)]
        visibility: Option<String>,
        #[serde(default)]
        title: Option<String>,
        text: String,
        #[serde(default)]
        expires_in: Option<String>,
    },
    Replace {
        id: i64,
        text: String,
        #[serde(default)]
        title: Option<String>,
    },
    Set {
        id: i64,
        #[serde(default)]
        visibility: Option<String>,
        #[serde(default)]
        title: Option<String>,
    },
    Remove {
        id: i64,
    },
    UserAdd {
        text: String,
    },
    UserRewrite {
        text: String,
    },
}

const UPDATE_PROMPT: &str = "You maintain the long-term memory of a persistent assistant and USER.md, the profile of \
the user that all of the user's assistants share. \
Read USER.md, the current memory items and the latest turn, then reply with ONLY a JSON object:\n\
{\"ops\": [{\"op\": \"add\", \"visibility\": \"pinned|indexed|search\", \"title\": \"...\", \"text\": \"...\"}, \
{\"op\": \"replace\", \"id\": 12, \"text\": \"...\"}, {\"op\": \"set\", \"id\": 9, \"visibility\": \"indexed\", \"title\": \"...\"}, \
{\"op\": \"remove\", \"id\": 7}, {\"op\": \"user_add\", \"text\": \"- ...\"}, {\"op\": \"user_rewrite\", \"text\": \"...\"}]}\n\
Two stores with separate roles: USER.md is who the user is (name, preferences, how they communicate and work); \
memories are events and working knowledge (projects, decisions, procedures, facts about the work). \
A new durable fact about the user goes ONLY into USER.md, never into a memory: user_add appends short Markdown bullet \
lines in USER.md's language; user_rewrite replaces the whole file (to correct or drop a statement, or to tidy it when \
it nears its size limit). Do not repeat what USER.md already says.\n\
Memories are permanent. Visibility decides what the assistant sees without searching: \
pinned = full text always in the prompt (durable working knowledge needed in most conversations; the space is small, keep these few and short); \
indexed = only a one-line title is in the prompt, the body is fetched on demand (events, decisions, project details); \
search = found only by searching (rarely needed detail). \
Give indexed memories a short, specific title. Add `\"expires_in\": \"7d\"` only for context that stops mattering soon.\n\
Items marked [needs review] may be outdated: replace, demote (set visibility) or remove them when the turn shows how.\n\
Rules: only replace/set/remove ids listed below; prefer replace over add when a fact changed; \
skip small talk and anything already stored; reply {\"ops\": []} when nothing is worth remembering.";

/// The update pass of a channel's turn (design-multi-speaker 4.4): no USER.md, three kinds of memory.
const UPDATE_CHANNEL_PROMPT: &str = "You maintain the long-term memory of a persistent assistant that talks in a place \
where several people speak. In the latest turn each message is wrapped in <msg from=\"name\" speaker=\"s3\" ...>: \
`speaker` is a short id that stays the same for the same person while names change. \
Read the current memory items and the latest turn, then reply with ONLY a JSON object:\n\
{\"ops\": [{\"op\": \"add\", \"visibility\": \"pinned|indexed|search\", \"title\": \"...\", \"text\": \"...\"}, \
{\"op\": \"speaker_add\", \"speaker\": \"s3\", \"visibility\": \"pinned|indexed|search\", \"title\": \"...\", \"text\": \"...\"}, \
{\"op\": \"replace\", \"id\": 12, \"text\": \"...\"}, {\"op\": \"set\", \"id\": 9, \"visibility\": \"indexed\", \"title\": \"...\"}, \
{\"op\": \"remove\", \"id\": 7}]}\n\
Two kinds of memory: add stores what the assistant knows in every conversation; speaker_add stores something about \
one person, by the speaker id of their messages (what to call them, what they like or dislike, a promise made to \
them), shown when that person speaks. Name a person in an add by their name, not by the id.\n\
Memories are permanent. Visibility decides what the assistant sees without searching: \
pinned = full text always in the prompt (durable knowledge needed in most conversations; the space is small, keep these few and short); \
indexed = only a one-line title is in the prompt, the body is fetched on demand; \
search = found only by searching (rarely needed detail). \
Give indexed memories a short, specific title. Add `\"expires_in\": \"7d\"` only for context that stops mattering soon.\n\
Items marked [needs review] may be outdated: replace, demote (set visibility) or remove them when the turn shows how.\n\
Rules: only replace/set/remove ids listed below; prefer replace over add when a fact changed; \
skip small talk and anything already stored; reply {\"ops\": []} when nothing is worth remembering.";

/// Post-turn update pass of the main conversation: see [`update_pass_in`].
pub async fn update_pass(
    core: &Core,
    bot_id: i64,
    model: &Model,
    effort: Option<ioti_router::Effort>,
    turn: &[Message],
) -> anyhow::Result<UpdateReport> {
    update_pass_in(core, bot_id, false, model, effort, turn).await
}

/// One memory section the update pass shows: its heading (a channel's sections only), its pinned memories and
/// the indexed ones relevant to the turn.
struct Section {
    label: String,
    pinned: Vec<Memory>,
    related: Vec<Memory>,
}

/// The `s3` a channel's prompts show for a speaker, with the name the speaker kind gives it (`scopes::label`).
pub(crate) fn speaker_label(core: &Core, speaker: i64) -> String {
    match crate::scopes::label(core, crate::channel::speaker_scope(speaker)) {
        Some(name) if !name.trim().is_empty() => format!("s{speaker} ({})", name.trim()),
        _ => format!("s{speaker}"),
    }
}

/// `s3` or `3` (a string or a number) -> 3.
fn parse_speaker(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().trim_start_matches('s').parse().ok(),
        _ => None,
    }
}

/// Post-turn update pass: one LLM call shown the pinned memories, the indexed ones relevant to the turn and the
/// stale ones (with ids) plus the turn. Replace, set and remove ops may only target the ids that were shown.
/// In the main conversation it sees the bot's own memory and USER.md, and user_add/user_rewrite ops edit
/// USER.md (`persona::apply_user_ops`, size capped). After the turn of a conversation with a channel (`in_channel`; design-multi-speaker 4.4)
/// the people talking are not the owner, so it never sees or writes USER.md (user_add/user_rewrite are
/// rejected); it sees the global memory and what the bot keeps about each speaker of the turn (the marks of
/// its messages), `add` writes the global memory and `speaker_add` what the bot keeps about a speaker.
pub async fn update_pass_in(
    core: &Core,
    bot_id: i64,
    in_channel: bool,
    model: &Model,
    effort: Option<ioti_router::Effort>,
    turn: &[Message],
) -> anyhow::Result<UpdateReport> {
    let scopes: Vec<(Scope, String)> = match in_channel {
        false => vec![(crate::bots::scope(bot_id), String::new())],
        true => {
            let mut speakers: Vec<i64> = Vec::new();
            for m in turn.iter().filter(|m| matches!(m, Message::User { .. })) {
                for s in crate::channel::speakers_in(&thread::visible_text(m)) {
                    if !speakers.contains(&s) {
                        speakers.push(s);
                    }
                }
            }
            let mut s = vec![(
                crate::bots::scope(bot_id),
                "Global memories (every conversation)".to_string(),
            )];
            s.extend(speakers.into_iter().map(|speaker| {
                (
                    crate::channel::speaker_scope(speaker),
                    format!("About {}", speaker_label(core, speaker)),
                )
            }));
            s
        }
    };
    let query: Vec<String> = turn
        .iter()
        .filter(|m| matches!(m, Message::User { .. }))
        .map(thread::visible_text)
        .collect();
    let query = query.join(" ");
    let mut sections = Vec::new();
    let mut stale = Vec::new();
    for (scope, label) in scopes {
        let pinned = list(core, scope, Some("pinned"))?;
        let mut related = relevant(core, scope, "indexed", &query, RELEVANT_LIMIT)?;
        related.sort_by_key(|m| (m.created_at, m.id));
        stale.extend(list(core, scope, None)?.into_iter().filter(|m| {
            m.stale && m.visibility != "pinned" && !related.iter().any(|r| r.id == m.id)
        }));
        sections.push(Section {
            label,
            pinned,
            related,
        });
    }
    let shown: HashSet<i64> = sections
        .iter()
        .flat_map(|s| s.pinned.iter().chain(&s.related))
        .chain(&stale)
        .map(|m| m.id)
        .collect();
    let items = |items: &[Memory]| -> String {
        if items.is_empty() {
            "(empty)\n".into()
        } else {
            render_items(items)
        }
    };

    let mut prompt = String::new();
    if in_channel {
        for s in &sections {
            prompt.push_str(&format!(
                "# {}\n\n## Pinned\n\n{}\n## Related indexed\n\n{}\n",
                s.label,
                items(&s.pinned),
                items(&s.related)
            ));
        }
        if !stale.is_empty() {
            prompt.push_str(&format!("# Memories needing review\n\n{}\n", items(&stale)));
        }
    } else {
        let user_md = persona::read_user(core);
        prompt = format!(
            "# USER.md ({} of {} characters)\n\n{}\n\n",
            persona::chars(&user_md),
            persona::user_max(core),
            if user_md.trim().is_empty() {
                "(empty)"
            } else {
                user_md.trim()
            }
        );
        for (title, list) in [
            ("# Pinned memories", &sections[0].pinned),
            ("# Related indexed memories", &sections[0].related),
            ("# Memories needing review", &stale),
        ] {
            if title.contains("review") && list.is_empty() {
                continue;
            }
            prompt.push_str(title);
            prompt.push_str("\n\n");
            prompt.push_str(&items(list));
            prompt.push('\n');
        }
    }
    prompt.push_str("# Latest turn\n\n");
    prompt.push_str(&transcript(turn, 20_000));

    let ctx = Context {
        system: vec![SystemBlock {
            text: if in_channel {
                UPDATE_CHANNEL_PROMPT
            } else {
                UPDATE_PROMPT
            }
            .into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![ioti_router::Content::Text { text: prompt }],
            timestamp: now_ms(),
        }],
        tools: vec![],
    };
    let opts = crate::roles::background_opts(2_000, effort);
    let attribution = Attribution {
        thread_kind: "memory".into(),
        scope: Some(crate::bots::scope(bot_id)),
    };
    let reply = agent::complete(
        core,
        core.llm.as_ref(),
        None,
        model,
        &ctx,
        &opts,
        &attribution,
    )
    .await?;
    let ops = parse_ops(&thread::visible_text(&reply))?;

    let mut report = UpdateReport::default();
    let vis_of = |id: i64| get(core, id).ok().map(|m| m.visibility);
    // Where an add goes: the bot's own memory; a speaker_add (a channel's turn only) what it keeps about a speaker.
    let target = |speaker: Option<&Value>| -> anyhow::Result<Scope> {
        let Some(v) = speaker else {
            return Ok(crate::bots::scope(bot_id));
        };
        anyhow::ensure!(in_channel, "speaker_add is for a place's turn");
        // One the speaker kind knows (it has a label).
        let speaker = parse_speaker(v)
            .filter(|&s| crate::scopes::label(core, crate::channel::speaker_scope(s)).is_some())
            .ok_or_else(|| anyhow::anyhow!("speaker `{v}` is no known speaker id like s3"))?;
        Ok(crate::channel::speaker_scope(speaker))
    };
    let mut user_ops = Vec::new();
    for op in ops {
        let (name, visibility, result) = match op {
            Op::UserAdd { .. } | Op::UserRewrite { .. } if in_channel => (
                "rejected",
                None,
                Err(anyhow::anyhow!("USER.md is not written from a place")),
            ),
            Op::UserAdd { text } => {
                user_ops.push(persona::UserOp::Add(text));
                continue;
            }
            Op::UserRewrite { text } => {
                user_ops.push(persona::UserOp::Rewrite(text));
                continue;
            }
            Op::Add {
                visibility,
                title,
                text,
                expires_in,
            } => (
                "add",
                visibility.clone().or(Some("indexed".into())),
                target(None).and_then(|scope| {
                    add_from_update(core, scope, visibility, title, text, expires_in)
                }),
            ),
            Op::SpeakerAdd {
                speaker,
                visibility,
                title,
                text,
                expires_in,
            } => (
                "add",
                visibility.clone().or(Some("indexed".into())),
                target(Some(&speaker)).and_then(|scope| {
                    add_from_update(core, scope, visibility, title, text, expires_in)
                }),
            ),
            Op::Replace { id, text, title } if shown.contains(&id) => (
                "replace",
                vis_of(id),
                update(
                    core,
                    id,
                    &Patch {
                        text: Some(text),
                        title,
                        ..Default::default()
                    },
                ),
            ),
            Op::Set {
                id,
                visibility,
                title,
            } if shown.contains(&id) => (
                "replace",
                visibility.clone().or_else(|| vis_of(id)),
                update(
                    core,
                    id,
                    &Patch {
                        visibility,
                        title,
                        ..Default::default()
                    },
                ),
            ),
            Op::Remove { id } if shown.contains(&id) => ("remove", vis_of(id), delete(core, id)),
            _ => (
                "rejected",
                None,
                Err(anyhow::anyhow!("op targets an id that was not shown")),
            ),
        };
        match result {
            Ok(()) => {
                match name {
                    "add" => report.added += 1,
                    "replace" => report.replaced += 1,
                    _ => report.removed += 1,
                }
                if let Err(e) =
                    stats::record_memory_op(core, Some(bot_id), name, visibility.as_deref(), 1)
                {
                    tracing::warn!("record_memory_op failed: {e:#}");
                }
            }
            Err(e) => {
                tracing::debug!("memory update op dropped: {e:#}");
                report.rejected += 1;
            }
        }
    }
    if in_channel {
        return Ok(report);
    }
    let n = user_ops.len();
    let change = persona::apply_user_ops(core, bot_id, model, effort, &user_ops).await?;
    report.rejected += change.rejected;
    report.user_md = change.changed;
    if change.changed
        && let Err(e) = stats::record_memory_op(
            core,
            Some(bot_id),
            "user_md",
            None,
            (n - change.rejected) as i64,
        )
    {
        tracing::warn!("record_memory_op failed: {e:#}");
    }
    Ok(report)
}

/// An add op of the update pass (`source` update).
fn add_from_update(
    core: &Core,
    scope: Scope,
    visibility: Option<String>,
    title: Option<String>,
    text: String,
    expires_in: Option<String>,
) -> anyhow::Result<()> {
    let ttl = expires_in.as_deref().map(parse_duration).transpose()?;
    add(
        core,
        scope,
        &NewMemory {
            text,
            visibility,
            title,
            source: "update".into(),
            expires_at: ttl.map(|t| now_ms() + t),
            ..Default::default()
        },
    )
    .map(drop)
}

fn parse_ops(reply: &str) -> anyhow::Result<Vec<Op>> {
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        anyhow::bail!("memory update reply has no JSON object");
    };
    anyhow::ensure!(start < end, "memory update reply has no JSON object");
    let ops: Ops = serde_json::from_str(&reply[start..=end])?;
    Ok(ops.ops)
}

/// Compact text rendering of messages for one-off prompts, keeping the last `max_chars`.
pub fn transcript(messages: &[Message], max_chars: usize) -> String {
    let mut out = String::new();
    for m in messages {
        let (who, body) = match m {
            Message::User { .. } => ("User", thread::visible_text(m)),
            Message::Assistant { content, .. } => {
                let mut s = thread::visible_text(m);
                for c in content {
                    if let ioti_router::Content::ToolCall {
                        name, arguments, ..
                    } = c
                    {
                        s.push_str(&format!(
                            "\n[called {name} {}]",
                            clip(&arguments.to_string(), 200)
                        ));
                    }
                }
                ("Assistant", s)
            }
            Message::ToolResult { tool_name, .. } => (
                "Tool",
                format!("{tool_name}: {}", clip(&thread::visible_text(m), 500)),
            ),
        };
        out.push_str(&format!("{who}: {}\n\n", body.trim()));
    }
    let n = out.chars().count();
    if n > max_chars {
        out.chars().skip(n - max_chars).collect()
    } else {
        out
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil;
    use crate::bots::{self, BotInput};

    /// The memory section of `bot_id`'s default conversation (`prefix::render_memory`).
    fn render_bot(core: &Core, bot_id: i64, query: &str, b: &Budget) -> anyhow::Result<String> {
        Ok(render_bot_measured(core, bot_id, query, b)?.0)
    }

    fn render_bot_measured(
        core: &Core,
        bot_id: i64,
        query: &str,
        b: &Budget,
    ) -> anyhow::Result<(String, Usage)> {
        render_measured(core, &[crate::bots::scope(bot_id), Scope::ALL], query, b)
    }

    fn bot(core: &Core) -> i64 {
        bots::create(
            core,
            &BotInput {
                name: "B".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id
    }

    fn put(core: &Core, scope: Scope, visibility: &str, text: &str) -> i64 {
        add(core, scope, &NewMemory::new(visibility, text, "user")).unwrap()
    }

    fn ids(items: &[Memory]) -> Vec<i64> {
        items.iter().map(|m| m.id).collect()
    }

    /// The global memory works on core's schema alone (design-crate-split 6.2): writes, the trigram index, a trigger on
    /// another memory and the deletion.
    #[test]
    fn the_global_memory_needs_only_cores_tables() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let a = put(
            &core,
            Scope::ALL,
            "indexed",
            "埋め込みの検索は trigram で引く",
        );
        let b = put(&core, Scope::ALL, "pinned", "the second note");
        assert_eq!(
            ids(&search(&core, Scope::ALL, "埋め込み", None, 10).unwrap()),
            vec![a]
        );
        add_trigger(
            &core,
            b,
            &TriggerSpec {
                target: format!("memory:{a}"),
                event: "removed".into(),
                action: "expire".into(),
            },
        )
        .unwrap();
        delete(&core, a).unwrap();
        assert_eq!(get(&core, b).unwrap().visibility, "search");
        assert!(
            search(&core, Scope::ALL, "埋め込み", None, 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(ids(&list(&core, Scope::ALL, None).unwrap()), vec![b]);
    }

    #[test]
    fn fts_search_scopes_and_touch() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let (a, b) = (bot(&core), bot(&core));
        put(&core, crate::bots::scope(a), "pinned", "Likes green tea");
        let kyoto = put(
            &core,
            crate::bots::scope(a),
            "indexed",
            "Visited Kyoto in spring",
        );
        put(&core, crate::bots::scope(a), "search", "東京に住んでいる");
        put(
            &core,
            crate::bots::scope(b),
            "indexed",
            "Kyoto trip planned",
        );

        let hits = search(&core, crate::bots::scope(a), "kyoto trip", None, 10).unwrap();
        assert_eq!(ids(&hits), vec![kyoto]);
        assert!(
            search(&core, crate::bots::scope(a), "kyoto", Some("pinned"), 10)
                .unwrap()
                .is_empty()
        );
        // Two characters, fewer than a trigram: matched on the text.
        assert_eq!(
            search(&core, crate::bots::scope(a), "東京", None, 10)
                .unwrap()
                .len(),
            1
        );
        // Titles and invalidate notes are indexed too.
        let titled = add(
            &core,
            crate::bots::scope(a),
            &NewMemory {
                title: Some("Zebra project kickoff".into()),
                invalidate_note: Some("until the giraffe ships".into()),
                ..NewMemory::new("indexed", "met the team", "self")
            },
        )
        .unwrap();
        assert_eq!(
            ids(&search(&core, crate::bots::scope(a), "zebra", None, 10).unwrap()),
            [titled]
        );
        assert_eq!(
            ids(&search(&core, crate::bots::scope(a), "giraffe", None, 10).unwrap()),
            [titled]
        );

        // touch bumps hit_count and last_used_at.
        assert_eq!(get(&core, kyoto).unwrap().hit_count, 0);
        touch(&core, &[kyoto]).unwrap();
        touch(&core, &[kyoto]).unwrap();
        let m = get(&core, kyoto).unwrap();
        assert_eq!(m.hit_count, 2);
        assert!(m.last_used_at.is_some());

        // FTS follows updates and deletes.
        update(&core, kyoto, &Patch::text("Visited Osaka")).unwrap();
        assert!(
            search(&core, crate::bots::scope(a), "kyoto", None, 10)
                .unwrap()
                .is_empty()
        );
        delete(&core, kyoto).unwrap();
        assert!(
            search(&core, crate::bots::scope(a), "osaka", None, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            add(
                &core,
                crate::bots::scope(b),
                &NewMemory::new("bogus", "x", "user")
            )
            .is_err()
        );
    }

    /// Trigram FTS for Japanese words, the text itself for terms shorter than a trigram (ASCII as whole words),
    /// and the content words of a Japanese sentence (the prompt's Relevant memory searches the user's message).
    #[test]
    fn japanese_and_short_terms() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let (a, b) = (bot(&core), bot(&core));
        let emb = put(
            &core,
            crate::bots::scope(a),
            "indexed",
            "埋め込みモデルを選んだ",
        );
        let heat = add(
            &core,
            crate::bots::scope(a),
            &NewMemory {
                title: Some("ヒートマップの色".into()),
                ..NewMemory::new("indexed", "統計画面の上に置く", "self")
            },
        )
        .unwrap();
        let mem = put(
            &core,
            crate::bots::scope(a),
            "indexed",
            "記憶の検索が当たらない",
        );
        let sk = put(
            &core,
            crate::bots::scope(a),
            "indexed",
            "SK-P1 の設計を決めた",
        );
        put(
            &core,
            crate::bots::scope(a),
            "indexed",
            "the task runner asks twice",
        );
        put(&core, crate::bots::scope(b), "indexed", "埋め込みと記憶");
        let found = |q: &str| ids(&search(&core, crate::bots::scope(a), q, None, 10).unwrap());
        assert_eq!(found("埋め込み"), [emb]);
        assert_eq!(found("ヒートマップ"), [heat]);
        assert_eq!(found("記憶"), [mem]);
        assert_eq!(found("SK"), [sk], "a whole word: not in task or asks");
        assert_eq!(found("sk p1"), [sk]);
        // Any of the words, long and short alike.
        let mut any = found("ヒートマップ 記憶");
        any.sort();
        assert_eq!(any, [heat, mem]);
        assert!(found("見つからない語").is_empty());

        let ranked = relevant(
            &core,
            crate::bots::scope(a),
            "indexed",
            "埋め込みの件と記憶の検索はどうなった",
            2,
        )
        .unwrap();
        assert_eq!(ids(&ranked), [emb, mem]);
        // Terms: the word itself, then its kanji, katakana and letter runs.
        let t = FullText::new("SKの埋め込みとヒートマップ表示, 記憶");
        assert_eq!(
            t.terms().collect::<Vec<_>>(),
            [
                "skの埋め込みとヒートマップ表示",
                "埋め込",
                "ヒートマップ",
                "sk",
                "表示",
                "記憶"
            ]
        );
    }

    /// Relevance: a word most memories hold weighs next to nothing, a rare one much, more of the words more;
    /// a short term counts its idf. The order stays `search`'s.
    #[test]
    fn scores_weigh_rare_words_and_short_terms() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let a = bot(&core);
        let common = put(&core, crate::bots::scope(a), "search", "common note");
        for i in 0..20 {
            put(
                &core,
                crate::bots::scope(a),
                "search",
                &format!("common note {i}"),
            );
        }
        let both = put(
            &core,
            crate::bots::scope(a),
            "search",
            "common zephyr kestrel",
        );
        let one = put(&core, crate::bots::scope(a), "search", "common zephyr");
        let short = put(&core, crate::bots::scope(a), "search", "記憶 の話");
        let q = "common zephyr kestrel 記憶";
        let scored = search_scored(&core, crate::bots::scope(a), q, None, 50).unwrap();
        let score = |id: i64| scored.iter().find(|(m, _)| m.id == id).unwrap().1;
        assert!(score(both) > score(one), "{scored:?}");
        assert!(score(one) > 1.0 && score(common) < 1e-3, "{scored:?}");
        let rows: f64 = core
            .db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM memories", [], |r| r.get::<_, i64>(0))?))
            .unwrap() as f64;
        let idf = ((rows - 1.0 + 0.5) / 1.5).ln();
        assert!(
            (score(short) - idf).abs() < 1e-3,
            "{} vs {idf}",
            score(short)
        );
        let order: Vec<i64> = scored.iter().map(|(m, _)| m.id).collect();
        assert_eq!(
            ids(&search(&core, crate::bots::scope(a), q, None, 50).unwrap()),
            order
        );

        // A message's content words: its particles, endings and single characters go.
        assert_eq!(content_words("作業して"), ["作業"]);
        assert_eq!(content_words("OK"), ["ok"]);
        assert!(content_words("続けて").is_empty());
        assert_eq!(
            content_words("なんかモデル切り替えると落ちるわ"),
            ["モデル", "切り替"]
        );
        assert_eq!(content_words("記憶 SKの埋め込み"), ["記憶", "sk", "埋め込"]);
    }

    #[test]
    fn expiry_demotes_instead_of_deleting() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let a = bot(&core);
        let old = add(
            &core,
            crate::bots::scope(a),
            &NewMemory {
                expires_at: Some(now_ms() - 1),
                ..NewMemory::new("pinned", "working on the zebra report", "self")
            },
        )
        .unwrap();
        let fresh = add(
            &core,
            crate::bots::scope(a),
            &NewMemory {
                expires_at: Some(now_ms() + parse_duration("7d").unwrap()),
                ..NewMemory::new("pinned", "fresh", "self")
            },
        )
        .unwrap();
        assert_eq!(demote_expired(&core).unwrap(), 1);
        assert_eq!(get(&core, old).unwrap().visibility, "search");
        assert_eq!(get(&core, fresh).unwrap().visibility, "pinned");
        // Still searchable, and not rendered.
        assert_eq!(
            ids(&search(&core, crate::bots::scope(a), "zebra", None, 10).unwrap()),
            [old]
        );
        let text = render_bot(&core, a, "", &Budget::default()).unwrap();
        assert!(!text.contains("zebra") && text.contains("fresh"), "{text}");
        // Re-promoting clears the past expiry so it is not demoted again.
        update(&core, old, &Patch::visibility("pinned")).unwrap();
        assert_eq!(get(&core, old).unwrap().expires_at, None);
        assert_eq!(demote_expired(&core).unwrap(), 0);
        assert_eq!(parse_duration("12h").unwrap(), 12 * 3_600_000);
        assert!(parse_duration("soon").is_err());
    }

    #[test]
    fn triggers_expire_and_review() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let a = bot(&core);
        let base = put(&core, crate::bots::scope(a), "pinned", "API is v2");
        let spec = |target: String, event: &str, action: &str| TriggerSpec {
            target,
            event: event.into(),
            action: action.into(),
        };
        let dependent = add(
            &core,
            crate::bots::scope(a),
            &NewMemory {
                triggers: vec![spec(format!("memory:{base}"), "changed", "review")],
                ..NewMemory::new("pinned", "client uses API v2 paths", "self")
            },
        )
        .unwrap();
        let gone = add(
            &core,
            crate::bots::scope(a),
            &NewMemory {
                triggers: vec![spec(format!("memory:{base}"), "removed", "expire")],
                ..NewMemory::new("indexed", "API v2 migration notes", "self")
            },
        )
        .unwrap();
        // Bad specs are rejected with a hint.
        for bad in [
            spec("memory:99999".into(), "changed", "review"),
            spec(format!("memory:{base}"), "done", "review"),
            spec(format!("memory:{base}"), "changed", "delete"),
            spec("thing".into(), "changed", "review"),
        ] {
            assert!(
                add(
                    &core,
                    crate::bots::scope(a),
                    &NewMemory {
                        triggers: vec![bad],
                        ..NewMemory::new("pinned", "x", "self")
                    }
                )
                .is_err()
            );
        }
        // Non-text edits do not fire.
        update(&core, base, &Patch::visibility("pinned")).unwrap();
        assert!(!get(&core, dependent).unwrap().stale);
        update(&core, base, &Patch::text("API is v3")).unwrap();
        let m = get(&core, dependent).unwrap();
        assert!(m.stale && m.visibility == "pinned");
        assert!(triggers(&core, dependent).unwrap().is_empty(), "fired once");
        let text = render_bot(&core, a, "", &Budget::default()).unwrap();
        assert!(
            text.contains("client uses API v2 paths [needs review]"),
            "{text}"
        );
        // Editing a stale memory clears the flag.
        update(&core, dependent, &Patch::text("client uses API v3 paths")).unwrap();
        assert!(!get(&core, dependent).unwrap().stale);

        assert_eq!(triggers(&core, gone).unwrap().len(), 1);
        delete(&core, base).unwrap();
        assert_eq!(get(&core, gone).unwrap().visibility, "search");
    }

    #[test]
    fn project_memory_stays_out_of_the_bot_prefix() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let a = bot(&core);
        put(&core, crate::bots::scope(a), "pinned", "bot fact");
        let pid = core
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO projects(name, path, default_branch, bot_id, created_at) VALUES ('p', '/tmp/p', 'main', ?1, 0)",
                    [a],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();
        put(
            &core,
            crate::projects::scope(pid),
            "pinned",
            "project secret fact",
        );
        let (text, u) = render_bot_measured(&core, a, "", &Budget::default()).unwrap();
        assert!(
            text.contains("bot fact") && !text.contains("project secret"),
            "{text}"
        );
        assert_eq!(u.total.used, tokens(&text));
        assert_eq!(u.project, Meter::default());
    }

    #[test]
    fn budget_overflow_renders_index_lines() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let a = bot(&core);
        // Each line is about 30 tokens; a 100-token pinned budget fits three.
        let items: Vec<i64> = (0..5)
            .map(|i| {
                put(
                    &core,
                    crate::bots::scope(a),
                    "pinned",
                    &format!("pinned fact number {i} {}", "x".repeat(90)),
                )
            })
            .collect();
        // Under the default budget nothing is pending; writes past 100% of a small one still succeed
        // and mark consolidation pending.
        assert!(!consolidation_pending(&core, a).unwrap());
        let b = Budget {
            pinned: 100,
            ..Budget::default()
        };
        core.db
            .set_setting("memory_budget_pinned", &b.pinned)
            .unwrap();
        assert_eq!(budget(&core), b);
        put(&core, crate::bots::scope(a), "indexed", "an indexed event");
        assert!(consolidation_pending(&core, a).unwrap());

        // Usage makes items 3 and 4 the most valuable, then the most recently updated (0). Items 2 and 1
        // are the lowest priority and overflow into the index.
        update(
            &core,
            items[0],
            &Patch::text(&format!("pinned fact number 0 {}", "y".repeat(90))),
        )
        .unwrap();
        // Fixed timestamps: the ranking falls back to `updated_at`, and writes within the same
        // millisecond would otherwise tie and fall through to the id.
        core.db
            .with(|c| {
                c.execute(
                    "UPDATE memories SET updated_at = 1000 WHERE id != ?1",
                    [items[0]],
                )?;
                c.execute(
                    "UPDATE memories SET updated_at = 2000 WHERE id = ?1",
                    [items[0]],
                )?;
                Ok(())
            })
            .unwrap();
        touch(&core, &[items[3], items[4]]).unwrap();
        let text = render_bot(&core, a, "", &b).unwrap();
        let (pinned_part, index_part) = text.split_once("# Memory index").unwrap();
        for i in [0, 3, 4] {
            assert!(
                pinned_part.contains(&format!("(#{}) pinned fact number {i}", items[i])),
                "{text}"
            );
        }
        for i in [1, 2] {
            assert!(
                index_part.contains(&format!("- #{} pinned fact number {i}", items[i])),
                "{text}"
            );
            assert!(!pinned_part.contains(&format!("(#{})", items[i])), "{text}");
        }
        // Indexed items appear as relevant bodies within the ranked budget.
        assert!(text.contains("an indexed event"), "{text}");

        // A tiny index budget summarizes the rest.
        let tiny = Budget {
            pinned: 0,
            index: 20,
            ranked: 0,
            ..b
        };
        let text = render_bot(&core, a, "", &tiny).unwrap();
        assert!(text.contains("more not shown"), "{text}");
        assert!(tokens(&text) < 60, "{text}");
    }

    #[tokio::test]
    async fn update_pass_only_touches_shown_ids() {
        // Fresh DB ids are deterministic: pinned #1, indexed #2..=#36; only the newest 30 indexed (#7..) are shown.
        let (pinned, unseen, shown) = (1, 2, 36);
        let ops = [
            format!(r#"{{"op":"remove","id":{unseen}}}"#),
            format!(r#"{{"op":"replace","id":{},"text":"changed"}}"#, unseen + 1),
            r#"{"op":"replace","id":99999,"text":"x"}"#.into(),
            format!(r#"{{"op":"remove","id":{pinned}}}"#),
            format!(r#"{{"op":"replace","id":{shown},"text":"event updated"}}"#),
            format!(
                r#"{{"op":"set","id":{},"visibility":"search","title":"t"}}"#,
                shown - 1
            ),
            r#"{"op":"add","visibility":"pinned","text":"Prefers Rust"}"#.into(),
            r#"{"op":"add","title":"Trip","text":"Going to Kyoto","expires_in":"3d"}"#.into(),
            r#"{"op":"add","visibility":"bogus","text":"x"}"#.into(),
        ];
        let reply = format!(r#"Sure: {{"ops":[{}]}}"#, ops.join(","));
        let (core, llm, _dir) = testutil::core(vec![ScriptedLlm::text(&reply)], 200_000);
        let b = bot(&core);
        assert_eq!(
            put(&core, crate::bots::scope(b), "pinned", "Name is Naoto"),
            pinned
        );
        for i in 0..RELEVANT_LIMIT + 5 {
            put(
                &core,
                crate::bots::scope(b),
                "indexed",
                &format!("event {i}"),
            );
        }

        let turn = vec![Message::User {
            content: vec![ioti_router::Content::Text { text: "hi".into() }],
            timestamp: 0,
        }];
        let report = update_pass(&core, b, &testutil::model(200_000), None, &turn)
            .await
            .unwrap();
        assert_eq!(
            report,
            UpdateReport {
                added: 2,
                replaced: 2,
                removed: 1,
                rejected: 4,
                user_md: false,
            }
        );
        assert!(get(&core, unseen).is_ok(), "unseen id must survive");
        assert_eq!(get(&core, unseen + 1).unwrap().text, "event 1");
        assert!(get(&core, pinned).is_err());
        assert_eq!(get(&core, shown).unwrap().text, "event updated");
        let set = get(&core, shown - 1).unwrap();
        assert_eq!(
            (set.visibility.as_str(), set.title.as_str()),
            ("search", "t")
        );
        let p = list(&core, crate::bots::scope(b), Some("pinned")).unwrap();
        assert_eq!(
            (p[0].text.as_str(), p[0].source.as_str()),
            ("Prefers Rust", "update")
        );
        let trip = search(&core, crate::bots::scope(b), "kyoto", None, 1).unwrap();
        assert_eq!(
            (trip[0].visibility.as_str(), trip[0].title.as_str()),
            ("indexed", "Trip")
        );
        assert!(trip[0].expires_at.is_some());
        let prompt = thread::visible_text(&llm.seen.lock().unwrap()[0].messages[0]);
        assert!(
            prompt.contains(&format!("(#{pinned}, pinned,"))
                && !prompt.contains(&format!("(#{unseen},")),
            "{prompt}"
        );
    }

    #[test]
    fn usage_meters_and_trigger_admin() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let a = bot(&core);
        let p1 = put(&core, crate::bots::scope(a), "pinned", "Likes green tea");
        put(&core, crate::bots::scope(a), "indexed", "Visited Kyoto");
        put(&core, crate::bots::scope(a), "search", "Not in the prompt");
        let u = usage(&core, crate::bots::scope(a)).unwrap();
        let b = Budget::default();
        assert_eq!(
            (u.pinned.budget, u.index.budget, u.total.budget),
            (b.pinned, b.index, b.total)
        );
        assert_eq!(u.pinned.used, tokens(&line_full(&get(&core, p1).unwrap())));
        assert_eq!(u.pinned.used, u.pinned.wanted);
        // The indexed one renders as a relevant body (empty query = newest), not as an index line.
        assert!(u.ranked.used > 0 && u.index.used == 0, "{u:?}");
        assert!(u.total.used >= u.pinned.used + u.ranked.used && u.hidden == 0);

        let t = TriggerSpec {
            target: format!("memory:{p1}"),
            event: "changed".into(),
            action: "review".into(),
        };
        let other = put(&core, crate::bots::scope(a), "pinned", "Depends on tea");
        add_trigger(&core, other, &t).unwrap();
        assert!(
            add_trigger(
                &core,
                other,
                &TriggerSpec {
                    event: "done".into(),
                    ..t.clone()
                }
            )
            .is_err()
        );
        let ts = triggers_in(&core, crate::bots::scope(a)).unwrap();
        assert_eq!(ts.len(), 1);
        assert_eq!((ts[0].memory_id, ts[0].target_id), (other, p1));
        delete_trigger(&core, ts[0].id).unwrap();
        assert!(
            triggers_in(&core, crate::bots::scope(a))
                .unwrap()
                .is_empty()
        );
    }

    /// User facts go to USER.md (not memories); the pass sees USER.md with its size, and over the cap the
    /// result is tidied by a second call.
    #[tokio::test]
    async fn update_pass_writes_user_facts_to_user_md() {
        let first = r#"{"ops":[{"op":"user_add","text":"- Prefers short Japanese replies"},
            {"op":"add","visibility":"indexed","title":"Release","text":"v2 shipped"}]}"#;
        let second = format!(
            r#"{{"ops":[{{"op":"user_add","text":"- {}"}}]}}"#,
            "z".repeat(80)
        );
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text(first),
                ScriptedLlm::text(&second),
                ScriptedLlm::text("- Prefers short Japanese replies\n- Likes z"),
            ],
            200_000,
        );
        let b = bot(&core);
        persona::write_user(&core, "- Name: Naoto\n").await.unwrap();
        let turn = vec![Message::User {
            content: vec![ioti_router::Content::Text {
                text: "短く答えて".into(),
            }],
            timestamp: 0,
        }];
        let m = testutil::model(200_000);
        let report = update_pass(&core, b, &m, None, &turn).await.unwrap();
        assert_eq!((report.added, report.user_md), (1, true));
        assert_eq!(
            persona::read_user(&core),
            "- Name: Naoto\n- Prefers short Japanese replies\n"
        );
        let prompt = thread::visible_text(llm.seen.lock().unwrap()[0].messages.last().unwrap());
        assert!(
            prompt.contains("# USER.md (14 of 3000 characters)\n\n- Name: Naoto"),
            "{prompt}"
        );
        assert_eq!(
            list(&core, crate::bots::scope(b), Some("pinned")).unwrap(),
            vec![]
        );

        core.db.set_setting(persona::USER_MAX_KEY, &60).unwrap();
        let report = update_pass(&core, b, &m, None, &turn).await.unwrap();
        assert!(report.user_md);
        assert_eq!(
            persona::read_user(&core),
            "- Prefers short Japanese replies\n- Likes z\n"
        );
        assert_eq!(llm.seen.lock().unwrap().len(), 3, "update, update, tidy");
    }

    /// A channel of bot `b` and speakers 7 and 9 (design-multi-speaker 4).
    fn channel_and_speakers(core: &Core, b: i64) -> crate::thread::Conversation {
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO speakers(id, platform, external_id, name, created_at, last_seen_at)
                     VALUES (7, 'discord', '70', 'arx', 0, 0), (9, 'discord', '90', 'mio', 0, 0);",
                )?;
                Ok(())
            })
            .unwrap();
        testutil::channel(core, b, "c1")
    }

    /// The bot's scope leaves out the speaker memories, so the main conversation's prefix and lists stay as they
    /// were; each memory knows its scope.
    #[test]
    fn speaker_memories_stay_out_of_the_global_memory() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let b = bot(&core);
        channel_and_speakers(&core, b);
        let global = put(
            &core,
            crate::bots::scope(b),
            "pinned",
            "the kestrel global fact",
        );
        let about = crate::channel::speaker_scope(7);
        let arx = put(&core, about, "pinned", "the kestrel likes arx");
        assert_eq!(
            ids(&list(&core, crate::bots::scope(b), None).unwrap()),
            [global]
        );
        assert_eq!(
            ids(&search(&core, crate::bots::scope(b), "kestrel", None, 10).unwrap()),
            [global]
        );
        assert_eq!(ids(&list(&core, about, None).unwrap()), [arx]);
        assert_eq!(get(&core, arx).unwrap().scope, about);
        let prefix = render_bot(&core, b, "", &budget(&core)).unwrap();
        assert!(prefix.contains("global fact") && !prefix.contains("arx"));
        // A memory's JSON names its scope.
        let json = serde_json::to_value(get(&core, global).unwrap()).unwrap();
        assert_eq!(json["scope"], serde_json::json!({"kind": "bot", "id": b}));
        assert_eq!(
            serde_json::to_value(about).unwrap(),
            serde_json::json!({"kind": "speaker", "id": 7})
        );
        // The memory tools reach them all: the bot's own, the shared one and the speaker's.
        let turn = Turn {
            thread_id: bots::get(&core, b).unwrap().thread_id,
            channel: None,
            speakers: &[],
        };
        assert_eq!(
            scopes(&core, &turn).unwrap(),
            [crate::bots::scope(b), Scope::ALL, about]
        );
    }

    /// A channel's update pass never reads or writes USER.md: user_add and user_rewrite are rejected. It shows the
    /// global memory and that of the turn's speakers (s7), and writes the global memory and a speaker's; an
    /// unknown speaker id is rejected.
    #[tokio::test]
    async fn a_channel_update_pass_leaves_user_md_alone() {
        let ops = r##"{"ops":[
            {"op":"user_add","text":"- arx likes tea"},
            {"op":"user_rewrite","text":"- arx"},
            {"op":"add","text":"the server meets on Fridays"},
            {"op":"add","text":"#general is for dream diaries"},
            {"op":"speaker_add","speaker":"s7","visibility":"pinned","text":"call them arx-chan"},
            {"op":"speaker_add","speaker":"s9","text":"mio is away"},
            {"op":"speaker_add","speaker":"s42","text":"nobody"}]}"##;
        let (core, llm, _dir) = testutil::core(vec![ScriptedLlm::text(ops)], 200_000);
        let b = bot(&core);
        channel_and_speakers(&core, b);
        persona::write_user(&core, "- Name: Naoto\n").await.unwrap();
        let turn = vec![Message::User {
            content: vec![ioti_router::Content::Text {
                text: crate::channel::mark("arx", 7, 0, true, "I like tea, call me arx-chan"),
            }],
            timestamp: 0,
        }];
        let m = testutil::model(200_000);
        let report = update_pass_in(&core, b, true, &m, None, &turn)
            .await
            .unwrap();
        assert_eq!(
            (report.added, report.rejected, report.user_md),
            (4, 3, false)
        );
        assert_eq!(persona::read_user(&core), "- Name: Naoto\n");
        let request = llm.seen.lock().unwrap()[0].clone();
        let prompt = thread::visible_text(request.messages.last().unwrap());
        assert!(
            !prompt.contains("USER.md") && !prompt.contains("Naoto"),
            "{prompt}"
        );
        assert!(
            prompt.contains("# About s7 (arx)") && !prompt.contains("s9"),
            "{prompt}"
        );
        assert!(!request.system[0].text.contains("USER.md"));
        let texts = |scope| -> Vec<String> {
            list(&core, scope, None)
                .unwrap()
                .into_iter()
                .map(|m| m.text)
                .collect()
        };
        assert_eq!(
            texts(crate::bots::scope(b)),
            [
                "the server meets on Fridays",
                "#general is for dream diaries"
            ]
        );
        assert_eq!(
            texts(crate::channel::speaker_scope(7)),
            ["call them arx-chan"]
        );
        assert_eq!(texts(crate::channel::speaker_scope(9)), ["mio is away"]);
    }

    /// `forget_speaker` deletes what is kept about the speaker and the cards that showed it, and
    /// nothing else.
    #[test]
    fn forget_speaker_deletes_their_memories_and_cards() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let b = bot(&core);
        let p = channel_and_speakers(&core, b);
        put(
            &core,
            crate::channel::speaker_scope(7),
            "pinned",
            "call them arx-chan",
        );
        put(
            &core,
            crate::channel::speaker_scope(7),
            "indexed",
            "arx plays go",
        );
        let mio = put(
            &core,
            crate::channel::speaker_scope(9),
            "pinned",
            "mio is away",
        );
        let global = put(
            &core,
            crate::bots::scope(b),
            "pinned",
            "the server meets on Fridays",
        );
        for s in [7, 9] {
            let card = crate::recall::speaker_card(&core, s).unwrap().unwrap();
            thread::append_input(&core, p.thread_id, &card, "note").unwrap();
        }
        assert_eq!(forget_speaker(&core, 7).unwrap(), 2);
        let all = |sql: &str| -> i64 {
            core.db
                .with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
                .unwrap()
        };
        assert_eq!(
            all("SELECT count(*) FROM memories WHERE scope_kind = 'speaker' AND scope_id = 7"),
            0
        );
        assert!(get(&core, mio).is_ok() && get(&core, global).is_ok());
        let (_, live) = thread::load_live(&core, p.thread_id).unwrap();
        assert_eq!(crate::recall::card_speakers(&live), [9].into());
    }
}
