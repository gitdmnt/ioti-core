//! OWNER: CoreBots. Threads and their append-only event log (+ events_fts).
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
    /// Who wrote a user-role message; absent for the owner (app, or the owner's DM) and for non-user rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<Speaker>,
    #[serde(flatten)]
    pub item: EventItem,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Speaker {
    pub id: i64,
    /// The display name last seen (`speakers.name`).
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventItem {
    Message { message: Message },
    Summary { text: String },
}

/// A work thread of `bot_id` (a task's, a forget job's, a skill review's): no channel, no tool list.
pub fn create(core: &Core, bot_id: Option<i64>) -> anyhow::Result<i64> {
    core.db.with(|c| {
        c.execute(
            "INSERT INTO threads(bot_id, created_at) VALUES (?1, ?2)",
            params![bot_id, now_ms()],
        )?;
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

/// A thread a bot talks in (`conversation`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub thread_id: i64,
    pub bot_id: i64,
    /// None: only the owner writes here.
    pub channel: Option<Channel>,
    /// The bot's default conversation (`bots.thread_id`): what is the bot's (status, unread, reports) goes here.
    pub default: bool,
}

const CONVERSATION: &str = "SELECT t.id, t.bot_id, t.platform, t.address, t.label,
       EXISTS (SELECT 1 FROM bots b WHERE b.thread_id = t.id)
     FROM threads t";

fn conversation_row(r: &rusqlite::Row) -> rusqlite::Result<Option<Conversation>> {
    let (thread_id, bot_id, platform, address, label, default): (
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
        bool,
    ) = (
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    );
    let channel = platform.zip(address).map(|(platform, address)| Channel {
        platform,
        address,
        label,
    });
    Ok(match bot_id {
        Some(bot_id) if default || channel.is_some() => Some(Conversation {
            thread_id,
            bot_id,
            channel,
            default,
        }),
        _ => None,
    })
}

/// The conversation of `thread_id`; None for a work thread or no thread.
pub fn conversation(core: &Core, thread_id: i64) -> anyhow::Result<Option<Conversation>> {
    core.db.with(|c| {
        Ok(c.query_row(
            &format!("{CONVERSATION} WHERE t.id = ?1"),
            [thread_id],
            conversation_row,
        )
        .optional()?
        .flatten())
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

/// The bot's conversations: the default one first, then those with a channel, oldest first.
pub fn conversations(core: &Core, bot_id: i64) -> anyhow::Result<Vec<Conversation>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "{CONVERSATION} WHERE t.bot_id = ?1
               AND (t.address IS NOT NULL OR t.id IN (SELECT thread_id FROM bots WHERE id = ?1))
             ORDER BY t.address IS NOT NULL, t.id"
        ))?;
        let rows = st.query_map([bot_id], conversation_row)?;
        let all: Vec<Option<Conversation>> = rows.collect::<rusqlite::Result<_>>()?;
        Ok(all.into_iter().flatten().collect())
    })
}

/// The bot's conversation on `channel.platform` at `channel.address`, made when new with `initial` for its tool
/// list (design-thread-unification 3.4.4; the entrance decides it). An existing one keeps its list and takes the
/// new label. Returns its thread.
pub fn ensure_channel(
    core: &Core,
    bot_id: i64,
    channel: &Channel,
    initial: &[String],
) -> anyhow::Result<i64> {
    let list = list_json(initial)?;
    core.db.with(|c| {
        let tx = c.transaction()?;
        let found: Option<(i64, Option<i64>)> = tx
            .query_row(
                "SELECT id, bot_id FROM threads WHERE platform = ?1 AND address = ?2",
                params![channel.platform, channel.address],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let id = match found {
            Some((id, owner)) => {
                anyhow::ensure!(
                    owner == Some(bot_id),
                    "{} {} is a conversation of another bot",
                    channel.platform,
                    channel.address
                );
                tx.execute(
                    "UPDATE threads SET label = ?1 WHERE id = ?2",
                    params![channel.label, id],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO threads(bot_id, platform, address, label, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        bot_id,
                        channel.platform,
                        channel.address,
                        channel.label,
                        now_ms()
                    ],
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
    let json: Option<String> = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT tools FROM tool_lists WHERE scope_kind = 'thread' AND scope_id = ?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
}

/// Writes the thread's tool list (None: no limit). The tools are part of the cache key, so a change starts a
/// new epoch, which renders the prefix again too (3.4.3); the history stays.
pub fn set_tools(core: &Core, thread_id: i64, names: Option<&[String]>) -> anyhow::Result<()> {
    let want = names.map(list_json).transpose()?;
    let now = tools(core, thread_id)?.map(|t| list_json(&t)).transpose()?;
    if want == now {
        return Ok(());
    }
    epoch(core, thread_id)?;
    core.db.with(|c| {
        match &want {
            Some(list) => c.execute(
                "INSERT INTO tool_lists(scope_kind, scope_id, tools) VALUES ('thread', ?1, ?2)
                 ON CONFLICT(scope_kind, scope_id) DO UPDATE SET tools = excluded.tools",
                params![thread_id, list],
            )?,
            None => c.execute(
                "DELETE FROM tool_lists WHERE scope_kind = 'thread' AND scope_id = ?1",
                [thread_id],
            )?,
        };
        Ok(())
    })?;
    bump_epoch(core, thread_id)?;
    Ok(())
}

/// Deletes the tool lists of the threads `ids_sql` selects (`?1` bound to `arg`), before the threads go: a new
/// thread may take a deleted one's id, and must not inherit its list (3.4.1).
pub(crate) fn delete_tools(
    c: &Connection,
    ids_sql: &str,
    arg: impl rusqlite::ToSql,
) -> rusqlite::Result<usize> {
    c.execute(
        &format!("DELETE FROM tool_lists WHERE scope_kind = 'thread' AND scope_id IN ({ids_sql})"),
        [arg],
    )
}

/// The names sorted and once each, as JSON.
fn list_json(names: &[String]) -> anyhow::Result<String> {
    let mut names = names.to_vec();
    names.sort();
    names.dedup();
    Ok(serde_json::to_string(&names)?)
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

/// `append_input` recording who wrote it (`speakers.id`); `None` is the owner.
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
        let tx = c.transaction()?;
        let epoch = epoch_of(&tx, thread_id)?;
        let id = insert_event(&tx, thread_id, epoch, "message", &body, &text, input)?;
        tx.commit()?;
        Ok(id)
    })?;
    core.emit(CoreEvent::ThreadChanged { thread_id });
    Ok(id)
}

/// Where the user last wrote in the thread and when: the newest user input typed by the user, in the app
/// (`human`) or in Discord (`discord`). System inputs, routines and reports do not count.
pub fn last_user_input(core: &Core, thread_id: i64) -> anyhow::Result<Option<(String, i64)>> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT origin, created_at FROM events WHERE thread_id = ?1 AND origin IN ('human', 'discord') ORDER BY id DESC LIMIT 1",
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
            "SELECT e.id, e.epoch, e.kind, e.body, e.created_at, e.origin, s.id, s.name
             FROM events e LEFT JOIN speakers s ON s.id = e.speaker_id
             WHERE e.thread_id = ?1 AND e.id < ?2 ORDER BY e.id DESC LIMIT ?3",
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
                    r.get::<_, Option<String>>(7)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (id, epoch, kind, body, created_at, mut origin, speaker_id, speaker_name) = row?;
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
            let speaker = speaker_id
                .zip(speaker_name)
                .map(|(id, name)| Speaker { id, name });
            out.push(EventRow {
                id,
                epoch,
                created_at,
                origin,
                speaker,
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
        let tx = c.transaction()?;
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
        let tx = c.transaction()?;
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

/// Who writes the user-role rows of a thread, for `infer_origin`: a task's thread (`bot`), a channel's (its
/// platform), a default conversation (`human`), anything else (`system`). Design-thread-unification 2.3 (15).
fn source_of(c: &Connection, thread_id: i64) -> anyhow::Result<String> {
    c.query_row(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM tasks WHERE thread_id = t.id) THEN 'bot'
                     WHEN t.platform IS NOT NULL THEN t.platform
                     WHEN EXISTS (SELECT 1 FROM bots WHERE thread_id = t.id) THEN 'human'
                     ELSE 'system' END
         FROM threads t WHERE t.id = ?1",
        [thread_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| anyhow::anyhow!("thread {thread_id} does not exist"))
}

/// Origin of a user-role row stored without one (older rows, compaction tails); `source` is the thread's
/// (`source_of`).
fn infer_origin(source: &str, msg: &Message) -> String {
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
            Content::Thinking { .. } | Content::Image { .. } => {}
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
    // A user-role input's origin and who wrote it (`speakers.id`; None = the owner). None = infer the origin.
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

#[cfg(test)]
mod tests {
    use ioti_router::{Content, Message};

    /// The default conversation of a new bot.
    fn default_thread(core: &crate::Core) -> i64 {
        let input = crate::bots::BotInput {
            name: "B".into(),
            model: "test/m".into(),
            ..Default::default()
        };
        crate::bots::create(core, &input).unwrap().thread_id
    }

    fn user(text: &str) -> Message {
        Message::User {
            content: vec![Content::Text { text: text.into() }],
            timestamp: 0,
        }
    }

    #[test]
    fn events_carry_stored_or_inferred_origin() {
        let (core, _llm, _dir) = crate::agent::testutil::core(vec![], 1000);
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
        let (core, _llm, _dir) = crate::agent::testutil::core(vec![], 1000);
        let t = default_thread(&core);
        let sid = core
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO speakers(platform, external_id, name, created_at, last_seen_at) VALUES ('discord', '42', 'Alice', 0, 0)",
                    [],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();
        super::append_input_as(&core, t, &user("hi"), "discord", Some(sid)).unwrap();
        super::append_input(&core, t, &user("owner"), "human").unwrap();
        let rows = super::events(&core, t, None, 10).unwrap();
        assert_eq!(
            rows[0].speaker,
            Some(super::Speaker {
                id: sid,
                name: "Alice".into()
            })
        );
        assert_eq!(rows[0].origin.as_deref(), Some("discord"));
        assert_eq!(rows[1].speaker, None);
    }

    /// A row without a speaker serializes as it did before the field existed.
    #[test]
    fn row_without_speaker_json_is_unchanged() {
        let (core, _llm, _dir) = crate::agent::testutil::core(vec![], 1000);
        let t = default_thread(&core);
        super::append_input(&core, t, &user("hi"), "human").unwrap();
        let rows = super::events(&core, t, None, 10).unwrap();
        let v = serde_json::to_value(&rows[0]).unwrap();
        assert!(v.get("speaker").is_none());
        assert_eq!(v["origin"], "human");
    }

    /// A note written in the middle of a tool exchange waits for the next message; at the end it is
    /// replayed but asks for no reply.
    #[test]
    fn notes_keep_out_of_tool_exchanges_and_need_no_reply() {
        let (core, _llm, _dir) = crate::agent::testutil::core(vec![], 1000);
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
            crate::bots::needs_model(&live),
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
