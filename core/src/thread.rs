//! OWNER: Core. Threads and their append-only event log (+ events_fts).
//!
//! A thread is a conversation or a work thread (design-thread-unification 2). A conversation is a bot's default
//! one (`bots.thread_id`) or has a channel (`Channel`: where outside it talks, `ensure_channel`); a work thread
//! (a task's, a forget job's, a skill review's) is pointed at by the row that uses it. A thread's tools are its
//! `("thread", id)` row of `tool_lists` (`tools`, `set_tools`); without one nothing is taken away.

use ioti_router::{Content, Message};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Core, CoreEvent, now_ms};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventRow {
    pub id: i64,
    pub epoch: i64,
    pub created_at: i64,
    /// Who sent a user-role message: human|discord|bot (orchestrator → task)|system (routines, reports)|note
    /// (a harness note, `append_note`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Who wrote a user-role message (`events.speaker_id`, the number the entrance gave); absent for the owner (app,
    /// or the owner's DM) and for non-user rows. The name is the speaker table's (design-crate-split 5.7.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<i64>,
    #[serde(flatten)]
    pub item: EventItem,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum EventItem {
    Message { message: Message },
    Summary { text: String },
}

/// A work thread of `bot_id` (a task's, a forget job's, a skill review's): no channel, no tool list. Without a bot it
/// does not name `threads.bot_id`, the ioti app's column (a database of core's schema only has none).
pub fn create(core: &Core, bot_id: Option<i64>) -> anyhow::Result<i64> {
    core.db.with(|c| {
        match bot_id {
            Some(b) => c.execute(
                "INSERT INTO threads(bot_id, created_at) VALUES (?1, ?2)",
                params![b, now_ms()],
            )?,
            None => c.execute("INSERT INTO threads(created_at) VALUES (?1)", [now_ms()])?,
        };
        Ok(c.last_insert_rowid())
    })
}

/// Where a conversation talks outside (design-thread-unification 3.3). Core writes it and hands it back to the
/// entrance as it is: `address` is the entrance's own, unique per connection (Discord: `<connection>/<channel id>`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// discord
    pub platform: String,
    pub address: String,
    /// The channel's name in the prefix, as it shows there (`#general`, `a direct message`).
    pub label: String,
}

/// The channel of `thread_id` (design-thread-unification 3.3); None: only the owner writes there. An error for no
/// thread.
pub fn channel(core: &Core, thread_id: i64) -> anyhow::Result<Option<Channel>> {
    core.db.with(|c| {
        let row: Option<(Option<String>, Option<String>, String)> = c
            .query_row(
                "SELECT platform, address, label FROM threads WHERE id = ?1",
                [thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (platform, address, label) =
            row.ok_or_else(|| anyhow::anyhow!("thread {thread_id} does not exist"))?;
        Ok(platform.zip(address).map(|(platform, address)| Channel {
            platform,
            address,
            label,
        }))
    })
}

/// Whether `thread_id` is a conversation with a channel.
pub fn has_channel(core: &Core, thread_id: i64) -> anyhow::Result<bool> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) > 0 FROM threads WHERE id = ?1 AND address IS NOT NULL",
            [thread_id],
            |r| r.get(0),
        )?)
    })
}

/// The thread on `channel.platform` at `channel.address`, if any.
pub fn find_channel(core: &Core, channel: &Channel) -> anyhow::Result<Option<i64>> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT id FROM threads WHERE platform = ?1 AND address = ?2",
            params![channel.platform, channel.address],
            |r| r.get(0),
        )
        .optional()?)
    })
}

/// The thread on `channel.platform` at `channel.address`, made when new with `initial` for its tool list
/// (design-thread-unification 3.4.4; the entrance decides it). An existing one keeps its list and takes the new
/// label. Returns its thread.
pub fn ensure_channel(core: &Core, channel: &Channel, initial: &[String]) -> anyhow::Result<i64> {
    let list = crate::tools::lists::list_json(initial)?;
    core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let found: Option<i64> = tx
            .query_row(
                "SELECT id FROM threads WHERE platform = ?1 AND address = ?2",
                params![channel.platform, channel.address],
                |r| r.get(0),
            )
            .optional()?;
        let id = match found {
            Some(id) => {
                tx.execute(
                    "UPDATE threads SET label = ?1 WHERE id = ?2",
                    params![channel.label, id],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO threads(platform, address, label, created_at) VALUES (?1, ?2, ?3, ?4)",
                    params![channel.platform, channel.address, channel.label, now_ms()],
                )?;
                let id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO tool_lists(scope_kind, scope_id, tools) VALUES ('thread', ?1, ?2)",
                    params![id, list],
                )?;
                id
            }
        };
        tx.commit()?;
        Ok(id)
    })
}

/// The tool names the thread allows (`tool_lists`, design-thread-unification 3.4.2); None: no limit.
pub fn tools(core: &Core, thread_id: i64) -> anyhow::Result<Option<Vec<String>>> {
    crate::tools::lists::get(
        core,
        crate::scopes::ScopeRef::new(crate::scopes::THREAD, thread_id),
    )
}

/// Writes the thread's tool list (None: no limit); `tools::lists::set` for the thread's scope.
pub fn set_tools(core: &Core, thread_id: i64, names: Option<&[String]>) -> anyhow::Result<()> {
    crate::tools::lists::set(
        core,
        crate::scopes::ScopeRef::new(crate::scopes::THREAD, thread_id),
        names,
    )
}

/// Deletes the tool lists of the threads `ids_sql` selects (`?1` bound to `arg`), before the threads go: a new
/// thread may take a deleted one's id, and must not inherit its list (3.4.1).
pub fn delete_tools(
    c: &Connection,
    ids_sql: &str,
    arg: impl rusqlite::ToSql,
) -> rusqlite::Result<usize> {
    c.execute(
        &format!("DELETE FROM tool_lists WHERE scope_kind = 'thread' AND scope_id IN ({ids_sql})"),
        [arg],
    )
}

/// Appends a message at the thread's current epoch, indexes its text in events_fts, emits ThreadChanged.
pub fn append_message(core: &Core, thread_id: i64, msg: &Message) -> anyhow::Result<i64> {
    append(core, thread_id, msg, None)
}

/// `append_message` for a user-role input, recording its origin: human|bot|system.
pub fn append_input(
    core: &Core,
    thread_id: i64,
    msg: &Message,
    origin: &str,
) -> anyhow::Result<i64> {
    append_input_as(core, thread_id, msg, origin, None)
}

/// `append_input` recording who wrote it (the speaker's number); `None` is the owner.
pub fn append_input_as(
    core: &Core,
    thread_id: i64,
    msg: &Message,
    origin: &str,
    speaker: Option<i64>,
) -> anyhow::Result<i64> {
    append(core, thread_id, msg, Some((origin, speaker)))
}

/// How a harness note starts: `<harness-note kind="..." ...>`.
pub const NOTE_TAG: &str = "<harness-note";

/// Whether `msg` is a harness note: a user-role item the harness puts into a bot's thread without starting a
/// turn (a report card, the answer the harness passed on). Notes are context for later turns, never something
/// to reply to: `load_live` moves a note out of the middle of a tool exchange to before the next message, and
/// a thread that ends in notes does not need the model (`bots::needs_model`). Told by the text, so a note
/// stays one after a compaction re-appends it without its origin.
pub fn is_note(msg: &Message) -> bool {
    matches!(msg, Message::User { content, .. }
        if matches!(content.first(), Some(Content::Text { text }) if text.starts_with(NOTE_TAG)))
}

/// Appends a harness note (origin `note`). `attrs` go into the opening tag, e.g. `kind="report" entry="3"`.
pub fn append_note(core: &Core, thread_id: i64, attrs: &str, text: &str) -> anyhow::Result<i64> {
    append(core, thread_id, &note(attrs, text), Some(("note", None)))
}

/// The message `append_note` stores, for a caller that also hands it to the running turn.
pub fn note(attrs: &str, text: &str) -> Message {
    Message::User {
        content: vec![Content::Text {
            text: format!("{NOTE_TAG} {attrs}>\n{}\n</harness-note>", text.trim()),
        }],
        timestamp: now_ms(),
    }
}

fn append(
    core: &Core,
    thread_id: i64,
    msg: &Message,
    input: Option<(&str, Option<i64>)>,
) -> anyhow::Result<i64> {
    let body = serde_json::to_string(msg)?;
    let text = plain_text(msg);
    let id = core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let epoch = epoch_of(&tx, thread_id)?;
        let id = insert_event(&tx, thread_id, epoch, "message", &body, &text, input)?;
        tx.commit()?;
        Ok(id)
    })?;
    core.emit(CoreEvent::ThreadChanged { thread_id });
    Ok(id)
}

/// Where the user last wrote in the thread and when: the newest user input a person wrote, in the app (`human`)
/// or on an entrance (its name, `discord`). Orchestrator messages, system inputs (routines, reports) and notes do
/// not count.
pub fn last_user_input(core: &Core, thread_id: i64) -> anyhow::Result<Option<(String, i64)>> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT origin, created_at FROM events WHERE thread_id = ?1 AND origin NOT IN ('bot', 'system', 'note') ORDER BY id DESC LIMIT 1",
            [thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
    })
}

/// The latest summary (if any) and the messages after it: what the next request replays.
/// Assistant messages without content (failed requests) are skipped: providers reject them. A harness note
/// written while a turn ran can sit inside a tool exchange; it is held back until the next message that is
/// not a tool result (and left out while the thread ends in one), so every call stays next to its result.
pub fn load_live(core: &Core, thread_id: i64) -> anyhow::Result<(Option<String>, Vec<Message>)> {
    core.db.with(|c| {
        let summary: Option<(i64, String)> = c
            .query_row(
                "SELECT id, body FROM events WHERE thread_id = ?1 AND kind = 'summary' ORDER BY id DESC LIMIT 1",
                [thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let after = summary.as_ref().map_or(0, |s| s.0);
        let mut stmt = c.prepare("SELECT body FROM events WHERE thread_id = ?1 AND kind = 'message' AND id > ?2 ORDER BY id")?;
        let mut messages = Vec::new();
        let mut held = Vec::new();
        for body in stmt.query_map(params![thread_id, after], |r| r.get::<_, String>(0))? {
            let msg: Message = serde_json::from_str(&body?)?;
            if matches!(&msg, Message::Assistant { content, .. } if content.is_empty()) {
                continue;
            }
            if is_note(&msg) {
                held.push(msg);
                continue;
            }
            if !matches!(msg, Message::ToolResult { .. }) {
                messages.append(&mut held);
            }
            messages.push(msg);
        }
        let in_exchange = match messages.last() {
            Some(Message::ToolResult { .. }) => true,
            Some(Message::Assistant { content, .. }) => content
                .iter()
                .any(|c| matches!(c, Content::ToolCall { .. })),
            _ => false,
        };
        if !in_exchange {
            messages.append(&mut held);
        }
        let summary = summary.map(|(_, body)| summary_text(&body)).transpose()?;
        Ok((summary, messages))
    })
}

/// Transcript page for the UI: the newest `limit` rows with id < `before_id`, in ascending order.
pub fn events(
    core: &Core,
    thread_id: i64,
    before_id: Option<i64>,
    limit: usize,
) -> anyhow::Result<Vec<EventRow>> {
    core.db.with(|c| {
        let source = source_of(c, thread_id)?;
        let mut stmt = c.prepare(
            "SELECT id, epoch, kind, body, created_at, origin, speaker_id
             FROM events WHERE thread_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![thread_id, before_id.unwrap_or(i64::MAX), limit as i64],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (id, epoch, kind, body, created_at, mut origin, speaker_id) = row?;
            let item = if kind == "summary" {
                EventItem::Summary {
                    text: summary_text(&body)?,
                }
            } else {
                EventItem::Message {
                    message: serde_json::from_str(&body)?,
                }
            };
            if let EventItem::Message {
                message: msg @ Message::User { .. },
            } = &item
            {
                origin = origin.or_else(|| Some(infer_origin(&source, msg)));
            }
            out.push(EventRow {
                id,
                epoch,
                created_at,
                origin,
                speaker_id,
                item,
            });
        }
        out.reverse();
        Ok(out)
    })
}

pub fn epoch(core: &Core, thread_id: i64) -> anyhow::Result<i64> {
    core.db.with(|c| epoch_of(c, thread_id))
}

/// Starts a new compaction epoch without a summary (e.g. after forget rewrote history) and drops the
/// frozen prefix so the next request re-renders it. Returns the new epoch.
pub fn bump_epoch(core: &Core, thread_id: i64) -> anyhow::Result<i64> {
    core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let epoch = next_epoch(&tx, thread_id)?;
        tx.commit()?;
        Ok(epoch)
    })
}

/// Compaction commit: new epoch, a summary event, then `tail` re-appended verbatim. One transaction.
pub fn commit_compaction(
    core: &Core,
    thread_id: i64,
    summary: &str,
    tail: &[Message],
) -> anyhow::Result<i64> {
    let summary_body = serde_json::to_string(&serde_json::json!({ "text": summary }))?;
    let tail: Vec<(String, String)> = tail
        .iter()
        .map(|m| Ok((serde_json::to_string(m)?, plain_text(m))))
        .collect::<anyhow::Result<_>>()?;
    let epoch = core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let epoch = next_epoch(&tx, thread_id)?;
        insert_event(
            &tx,
            thread_id,
            epoch,
            "summary",
            &summary_body,
            summary,
            None,
        )?;
        for (body, text) in &tail {
            // ponytail: the re-appended tail loses `origin`; `events` falls back to inferring it.
            insert_event(&tx, thread_id, epoch, "message", body, text, None)?;
        }
        tx.commit()?;
        Ok(epoch)
    })?;
    core.emit(CoreEvent::ThreadChanged { thread_id });
    Ok(epoch)
}

/// Who writes the user-role rows of a thread, for `infer_origin`: a channel's platform, else the origin of its first
/// user row stored with one that is no note or system input (the ioti app's default conversation `human`, a task's
/// `bot`), else `system`. Design-thread-unification 2.3 (15); the rows of before `events.origin` got theirs from
/// the ioti app's tables (`app::schema`).
fn source_of(c: &Connection, thread_id: i64) -> anyhow::Result<String> {
    c.query_row(
        "SELECT COALESCE(t.platform,
                  (SELECT e.origin FROM events e WHERE e.thread_id = t.id AND e.origin NOT IN ('note', 'system')
                   ORDER BY e.id LIMIT 1),
                  'system')
         FROM threads t WHERE t.id = ?1",
        [thread_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("thread {thread_id} does not exist"))
}

/// Origin of a user-role row stored without one (older rows, compaction tails); `source` is the thread's
/// (`source_of`).
pub fn infer_origin(source: &str, msg: &Message) -> String {
    if is_note(msg) {
        return "note".into();
    }
    if visible_text(msg).starts_with("<system-input>") {
        return "system".into();
    }
    source.into()
}

/// Plain text used for events_fts (text, thinking, tool args, tool results).
pub fn plain_text(msg: &Message) -> String {
    let content = match msg {
        Message::User { content, .. }
        | Message::Assistant { content, .. }
        | Message::ToolResult { content, .. } => content,
    };
    let mut parts: Vec<String> = Vec::new();
    if let Message::ToolResult { tool_name, .. } = msg {
        parts.push(tool_name.clone());
    }
    for c in content {
        match c {
            Content::Text { text } => parts.push(text.clone()),
            Content::Thinking {
                thinking,
                redacted: false,
                ..
            } => parts.push(thinking.clone()),
            Content::ToolCall {
                name, arguments, ..
            } => parts.push(format!("{name} {arguments}")),
            Content::Thinking { .. } | Content::Image { .. } | Content::Audio { .. } => {}
        }
    }
    parts.join("\n")
}

/// Only the `Text` blocks of a message, joined: what a user sees.
pub fn visible_text(msg: &Message) -> String {
    let content = match msg {
        Message::User { content, .. }
        | Message::Assistant { content, .. }
        | Message::ToolResult { content, .. } => content,
    };
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    texts.join("\n")
}

fn epoch_of(c: &Connection, thread_id: i64) -> anyhow::Result<i64> {
    c.query_row(
        "SELECT epoch FROM threads WHERE id = ?1",
        [thread_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("thread {thread_id} does not exist"))
}

fn next_epoch(c: &Connection, thread_id: i64) -> anyhow::Result<i64> {
    let epoch = epoch_of(c, thread_id)? + 1;
    c.execute(
        "UPDATE threads SET epoch = ?1 WHERE id = ?2",
        params![epoch, thread_id],
    )?;
    c.execute(
        "DELETE FROM prefix_snapshots WHERE thread_id = ?1",
        [thread_id],
    )?;
    Ok(epoch)
}

fn insert_event(
    c: &Connection,
    thread_id: i64,
    epoch: i64,
    kind: &str,
    body: &str,
    text: &str,
    // A user-role input's origin and who wrote it (the speaker's number; None = the owner). None = infer the origin.
    input: Option<(&str, Option<i64>)>,
) -> anyhow::Result<i64> {
    let (origin, speaker) = input.unzip();
    let speaker = speaker.flatten();
    c.execute(
        "INSERT INTO events(thread_id, epoch, kind, body, created_at, origin, speaker_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![thread_id, epoch, kind, body, now_ms(), origin, speaker],
    )?;
    let id = c.last_insert_rowid();
    c.execute(
        "INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)",
        params![id, text],
    )?;
    Ok(id)
}

fn summary_text(body: &str) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Body {
        text: String,
    }
    Ok(serde_json::from_str::<Body>(body)?.text)
}

/// A match of [`search_threads`]: a message or a compaction summary of another conversation.
#[derive(Clone, Debug)]
pub struct Hit {
    pub event_id: i64,
    pub thread_id: i64,
    /// The thread's channel name (`#general`, `a direct message`); None for a conversation without a channel.
    pub label: Option<String>,
    pub created_at: i64,
    pub summary: bool,
    /// Who wrote it (`events.speaker_id`); None for the owner, the bot and summaries.
    pub speaker: Option<i64>,
    /// The indexed text (`events_fts`), whole.
    pub text: String,
}

/// Puts the conversation of `thread_id` in `scope` (a bot's, a project's, `all`): whoever sees that scope may search
/// it (`readable_threads`). Idempotent. The host links its threads to its scopes when it makes them.
pub fn link_scope(
    core: &Core,
    thread_id: i64,
    scope: crate::scopes::ScopeRef,
) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO thread_scopes (thread_id, scope_kind, scope_id) VALUES (?1, ?2, ?3)",
            rusqlite::params![thread_id, scope.kind, scope.id],
        )?;
        Ok(())
    })
}

/// Puts the conversation of the channel thread `thread_id` of bot `bot_id` in its scope: the bot's when the host
/// registers the `bot` kind and has this bot, else `all`. Idempotent; the entrances call it with the thread they got.
pub fn link_channel(core: &Core, thread_id: i64, bot_id: i64) -> anyhow::Result<()> {
    let bot = crate::scopes::ScopeRef::new(crate::scopes::BOT, bot_id);
    let scope = match crate::scopes::check(core, bot) {
        Ok(()) => bot,
        Err(_) => crate::scopes::ScopeRef::ALL,
    };
    link_scope(core, thread_id, scope)
}

/// At start: links the conversation threads no scope holds yet (made before `link_scope` was called for them), as
/// `link_channel` does. The bot comes from the address (`<connection>/<channel>`, the connection being the bot's id);
/// the host's `bots` table stands for the `bot` kind, which is not registered yet when the database opens.
pub(crate) fn backfill_scopes(c: &Connection) -> rusqlite::Result<()> {
    const UNLINKED: &str = "t.platform IS NOT NULL AND NOT EXISTS (SELECT 1 FROM thread_scopes s WHERE s.thread_id = t.id)";
    if crate::db::has_table(c, "bots")? {
        c.execute(
            &format!(
                "INSERT OR IGNORE INTO thread_scopes (thread_id, scope_kind, scope_id) \
                 SELECT t.id, 'bot', b.id FROM threads t JOIN bots b \
                   ON instr(t.address, '/') > 1 AND substr(t.address, 1, instr(t.address, '/') - 1) = CAST(b.id AS TEXT) \
                 WHERE {UNLINKED}"
            ),
            [],
        )?;
    }
    c.execute(
        &format!(
            "INSERT OR IGNORE INTO thread_scopes (thread_id, scope_kind, scope_id) \
             SELECT t.id, 'all', 0 FROM threads t WHERE {UNLINKED}"
        ),
        [],
    )?;
    Ok(())
}

/// The other threads whose conversation `turn` may read (design-multi-speaker 4.5), optionally those of the scope
/// `kind` (and `id`); kind `thread` names one thread by its id:
/// - Those linked (`link_scope`) to a scope `turn` sees for its memory (`memory::scopes`).
/// - When someone but the owner has written in the turn's thread, only the threads where someone but the owner
///   wrote and nobody but the speakers of this one did: what the owner said alone (the main conversation, a DM)
///   or a person said elsewhere is not shown to people who were not there.
pub fn readable_threads(
    core: &Core,
    turn: &crate::tools::Turn<'_>,
    kind: Option<&str>,
    id: Option<i64>,
) -> anyhow::Result<Vec<i64>> {
    let thread_kind = kind == Some(crate::scopes::THREAD);
    let scopes: Vec<_> = crate::memory::scopes(core, turn)?
        .into_iter()
        .filter(|s| thread_kind || kind.is_none_or(|k| k == s.kind) && id.is_none_or(|i| i == s.id))
        .collect();
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    let any = scopes
        .iter()
        .map(|s| s.sql("s"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut ids: Vec<i64> = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT DISTINCT s.thread_id FROM thread_scopes s WHERE ({any}) AND s.thread_id != ?1 ORDER BY s.thread_id"
        ))?;
        let rows = st.query_map([turn.thread_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    if thread_kind && let Some(id) = id {
        ids.retain(|t| *t == id);
    }
    let here = crate::channel::thread_speakers(core, turn.thread_id)?;
    if here.is_empty() {
        return Ok(ids);
    }
    let mut out = Vec::new();
    for id in ids {
        let there = crate::channel::thread_speakers(core, id)?;
        if !there.is_empty() && there.iter().all(|s| here.contains(s)) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Full-text search ([`crate::memory::FullText`]) over the messages the users and the bot wrote and the compaction
/// summaries of `threads` (`readable_threads`), closest first, at most `limit`. A message kept again after a
/// compaction counts once. Read only.
pub fn search_threads(
    core: &Core,
    threads: &[i64],
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<Hit>> {
    let ft = crate::memory::FullText::new(query);
    if ft.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    if threads.is_empty() {
        return Ok(Vec::new());
    }
    let q = ft.sql("events_fts", "e.id", &["f.text"]);
    let in_list = threads
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // The kept tail of a compaction repeats earlier rows: ask for more rows than `limit`, keep the first of each text.
    let rows = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "{} SELECT e.id, e.thread_id, t.label, t.address IS NOT NULL, e.kind, e.created_at, e.speaker_id, f.text
             FROM events e JOIN events_fts f ON f.rowid = e.id JOIN threads t ON t.id = e.thread_id {}
             WHERE {} AND e.thread_id IN ({in_list})
               AND (e.kind = 'summary' OR json_extract(e.body, '$.role') IN ('user', 'assistant'))
             ORDER BY {}, e.id LIMIT ?1",
            q.with, q.join, q.filter, q.order
        ))?;
        let rows = st.query_map([(limit * 4) as i64], |r| {
            let has_channel: bool = r.get(3)?;
            Ok(Hit {
                event_id: r.get(0)?,
                thread_id: r.get(1)?,
                label: has_channel.then(|| r.get(2)).transpose()?,
                summary: r.get::<_, String>(4)? == "summary",
                created_at: r.get(5)?,
                speaker: r.get(6)?,
                text: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let mut seen = std::collections::HashSet::new();
    Ok(rows
        .into_iter()
        .filter(|h| seen.insert((h.thread_id, h.text.clone())))
        .take(limit)
        .collect())
}

/// The text `events_fts` holds for an event body.
pub fn index_text(kind: &str, body: &str) -> anyhow::Result<String> {
    Ok(match kind {
        "message" => plain_text(&serde_json::from_str(body)?),
        "summary" => serde_json::from_str::<serde_json::Value>(body)?["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use ioti_router::{Content, Message};

    /// A conversation of a core-only test.
    fn default_thread(core: &crate::Core) -> i64 {
        crate::agent::testutil::conversation(core)
    }

    fn user(text: &str) -> Message {
        Message::User {
            content: vec![Content::Text { text: text.into() }],
            timestamp: 0,
        }
    }

    #[test]
    fn events_carry_stored_or_inferred_origin() {
        let (core, _llm, _dir) = crate::agent::testutil::core_only(vec![], 1000);
        let t = default_thread(&core);
        super::append_input(&core, t, &user("hi"), "human").unwrap();
        super::append_message(&core, t, &user("<system-input>\nTask #1\n</system-input>")).unwrap();
        super::append_message(&core, t, &user("legacy")).unwrap();
        let origins: Vec<_> = super::events(&core, t, None, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.origin.unwrap())
            .collect();
        assert_eq!(origins, ["human", "system", "human"]);
    }

    #[test]
    fn speaker_is_stored_and_shown() {
        let (core, _llm, _dir) = crate::agent::testutil::core_only(vec![], 1000);
        let t = default_thread(&core);
        super::append_input_as(&core, t, &user("hi"), "discord", Some(42)).unwrap();
        super::append_input(&core, t, &user("owner"), "human").unwrap();
        let rows = super::events(&core, t, None, 10).unwrap();
        assert_eq!(rows[0].speaker_id, Some(42));
        assert_eq!(rows[0].origin.as_deref(), Some("discord"));
        assert_eq!(rows[1].speaker_id, None);
    }

    /// A row without a speaker serializes as it did before the field existed.
    #[test]
    fn row_without_speaker_json_is_unchanged() {
        let (core, _llm, _dir) = crate::agent::testutil::core_only(vec![], 1000);
        let t = default_thread(&core);
        super::append_input(&core, t, &user("hi"), "human").unwrap();
        let rows = super::events(&core, t, None, 10).unwrap();
        let v = serde_json::to_value(&rows[0]).unwrap();
        assert!(v.get("speaker_id").is_none());
        assert_eq!(v["origin"], "human");
    }

    /// A note written in the middle of a tool exchange waits for the next message; at the end it is
    /// replayed but asks for no reply.
    #[test]
    fn notes_keep_out_of_tool_exchanges_and_need_no_reply() {
        let (core, _llm, _dir) = crate::agent::testutil::core_only(vec![], 1000);
        let t = default_thread(&core);
        let call = Message::Assistant {
            content: vec![Content::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            }],
            provider: "test".into(),
            model: "m".into(),
            api: "a".into(),
            usage: Default::default(),
            stop_reason: ioti_router::StopReason::ToolUse,
            error: None,
            timestamp: 0,
        };
        super::append_input(&core, t, &user("hi"), "human").unwrap();
        super::append_message(&core, t, &call).unwrap();
        super::append_note(&core, t, "kind=\"report\" entry=\"1\"", "card").unwrap();
        let live = super::load_live(&core, t).unwrap().1;
        assert_eq!(live.len(), 2, "held while the call is open");
        let result = Message::ToolResult {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            content: vec![],
            is_error: false,
            timestamp: 0,
        };
        super::append_message(&core, t, &result).unwrap();
        super::append_input(&core, t, &user("next"), "human").unwrap();
        let live = super::load_live(&core, t).unwrap().1;
        let kinds: Vec<_> = live
            .iter()
            .map(|m| match m {
                Message::User { .. } if super::is_note(m) => "note",
                Message::User { .. } => "user",
                Message::Assistant { .. } => "assistant",
                Message::ToolResult { .. } => "result",
            })
            .collect();
        assert_eq!(kinds, ["user", "assistant", "result", "note", "user"]);
        assert_eq!(
            super::visible_text(&live[3]),
            "<harness-note kind=\"report\" entry=\"1\">\ncard\n</harness-note>"
        );
        super::append_note(&core, t, "kind=\"answer\"", "answered").unwrap();
        let live = super::load_live(&core, t).unwrap().1;
        assert!(super::is_note(live.last().unwrap()));
        assert!(
            crate::turns::needs_model(&live),
            "the user's message still waits"
        );
        let origins: Vec<_> = super::events(&core, t, None, 10)
            .unwrap()
            .into_iter()
            .filter_map(|r| r.origin)
            .collect();
        assert_eq!(origins.last().map(String::as_str), Some("note"));
    }
}

#[cfg(test)]
mod scope_tests {
    use crate::agent::testutil;
    use crate::scopes::{ALL, BOT, ScopeRef};
    use crate::thread;

    fn scopes_of(core: &crate::Core, t: i64) -> Vec<(String, i64)> {
        core.db
            .with(|c| {
                let mut st = c.prepare(
                    "SELECT scope_kind, scope_id FROM thread_scopes WHERE thread_id = ?1 ORDER BY 1, 2",
                )?;
                let rows = st.query_map([t], |r| Ok((r.get(0)?, r.get(1)?)))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap()
    }

    /// A channel's thread goes to its bot's scope when the host registered the kind and has the bot, else to `all`.
    #[test]
    fn a_channel_thread_links_to_its_bot_or_all() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 1000);
        let t = testutil::channel_thread(&core, "1/c1");
        thread::link_channel(&core, t, 1).unwrap();
        assert_eq!(scopes_of(&core, t), [(ALL.to_string(), 0)]);
        let app = testutil::app(&core);
        let bot = app.bot(&core);
        let u = testutil::channel_thread(&core, &format!("{}/c2", bot.id));
        thread::link_channel(&core, u, bot.id).unwrap();
        thread::link_channel(&core, u, bot.id).unwrap();
        assert_eq!(scopes_of(&core, u), [(BOT.to_string(), bot.id)]);
        let _ = ScopeRef::ALL;
    }

    /// Start-up links the conversation threads no scope holds (not work threads), by the bot of the address, and
    /// the second run changes nothing.
    #[test]
    fn start_links_the_unlinked_conversations_once() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 1000);
        let t = testutil::channel_thread(&core, "1/c1");
        let work = thread::create(&core, None).unwrap();
        let held = testutil::channel_thread(&core, "2/c1");
        thread::link_scope(&core, held, ScopeRef::new(BOT, 5)).unwrap();
        core.db
            .with(|c| {
                c.execute_batch("CREATE TABLE bots (id INTEGER PRIMARY KEY)")?;
                c.execute_batch("INSERT INTO bots(id) VALUES (1)")?;
                thread::backfill_scopes(c)?;
                thread::backfill_scopes(c)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(scopes_of(&core, t), [(BOT.to_string(), 1)]);
        assert_eq!(scopes_of(&core, held), [(BOT.to_string(), 5)]);
        assert!(scopes_of(&core, work).is_empty());
        let orphan = testutil::channel_thread(&core, "9/c1");
        core.db.with(|c| Ok(thread::backfill_scopes(c)?)).unwrap();
        assert_eq!(scopes_of(&core, orphan), [(ALL.to_string(), 0)]);
        assert_eq!(scopes_of(&core, t), [(BOT.to_string(), 1)]);
    }
}
