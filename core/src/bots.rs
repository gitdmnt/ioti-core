//! OWNER: CoreBots. Bot roster CRUD and the bot's conversations.
//!
//! Each bot has one eternal default conversation (`Bot.thread_id`), its main one, and one per channel it talks in
//! (`ensure_channel`); core runs their turns (`turns.rs`), and the bot's functions here go to its default one. What
//! the conversations of a bot share comes from its row: the turn's setup (`turn_setup`, its name, model, role
//! prompt, SOUL.md and tool settings) and its memory (`BotScope`, the bot's scope every thread of the bot sees, so
//! their memory work runs one at a time). Its status is its default conversation's (`bots.status`, `app.rs`).

use std::sync::Arc;

use ioti_router::Content;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::agent;
use crate::scopes::{ScopeKind, ScopeRef, Section, Use, Visible};
use crate::{
    Core, CoreEvent, TurnSetup, consolidate, now_ms, persona, roles, skills, thread, tools,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Bot {
    pub id: i64,
    pub name: String,
    pub title: String,
    pub avatar: String,
    /// The creature its generated icon shows (`bot_icon.rs`); empty = never drawn.
    pub avatar_subject: String,
    pub role_prompt: String,
    /// provider/id
    pub model: String,
    /// Coding tools (file/shell) the bot may use; empty = all of `tools::names()`. They apply to its tasks
    /// (sub-agents) and, unless `tools_tasks_only`, to its own thread too.
    pub tools: Vec<String>,
    /// When set, the bot's own thread is a pure orchestrator (memory and task tools only, the M9 default
    /// design) and `tools` apply to its tasks only.
    pub tools_tasks_only: bool,
    /// Reasoning effort of the bot's own turns; None = no reasoning request.
    pub effort: Option<ioti_router::Effort>,
    /// Model roles of its sub-agents and background calls (`roles.rs`); `default` is a task's without a role.
    /// What a role leaves unset falls back to `model` and `effort`.
    pub model_roles: roles::Roles,
    /// idle|thinking|working|waiting|blocked|limited (waiting for a usage limit to reset, `limits.rs`)
    pub status: String,
    /// Replies that ended while its conversation was not on screen (`unread.rs`).
    pub unread: u32,
    pub thread_id: i64,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BotInput {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub role_prompt: String,
    pub model: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub tools_tasks_only: bool,
    #[serde(default)]
    pub effort: Option<ioti_router::Effort>,
    #[serde(default)]
    pub model_roles: roles::Roles,
}

const SELECT: &str = "SELECT b.id, b.name, b.title, b.avatar, b.role_prompt, b.model, b.tools, b.status, t.id, b.created_at, b.tools_tasks_only, b.model_roles, b.avatar_subject, b.unread, b.effort
     FROM bots b JOIN threads t ON t.id = b.thread_id";

fn row(r: &Row) -> rusqlite::Result<Bot> {
    let tools: Vec<String> = serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default();
    // Bots saved before sub-agent tasks may list memory tools, which are no longer selectable.
    let known = tools::names();
    Ok(Bot {
        id: r.get(0)?,
        name: r.get(1)?,
        title: r.get(2)?,
        avatar: r.get(3)?,
        avatar_subject: r.get(12)?,
        role_prompt: r.get(4)?,
        model: r.get(5)?,
        tools: tools.into_iter().filter(|t| known.contains(t)).collect(),
        status: r.get(7)?,
        thread_id: r.get(8)?,
        created_at: r.get(9)?,
        tools_tasks_only: r.get(10)?,
        model_roles: roles::decode(r.get::<_, Option<String>>(11)?.as_deref()),
        unread: r.get(13)?,
        effort: r
            .get::<_, Option<String>>(14)?
            .as_deref()
            .and_then(roles::parse_effort),
    })
}

/// Columns derived from the input: (tools JSON, model, model_roles JSON).
fn validate(input: &BotInput) -> anyhow::Result<(String, String, String)> {
    anyhow::ensure!(!input.name.trim().is_empty(), "bot name is empty");
    let (model_roles, model) = roles::normalize(&input.model_roles, &input.model)?;
    let known = tools::names();
    if let Some(bad) = input.tools.iter().find(|t| !known.contains(t)) {
        anyhow::bail!("unknown tool `{bad}`; valid: {}", known.join(", "));
    }
    Ok((
        serde_json::to_string(&input.tools)?,
        model,
        serde_json::to_string(&model_roles)?,
    ))
}

pub fn create(core: &Core, input: &BotInput) -> anyhow::Result<Bot> {
    // ponytail: the initial role table is a copy of bot 1's current one (no bot 1 = empty). To use a
    // dedicated template instead, store it under a settings key (register it in KEYS in
    // src-tauri/src/commands/settings.rs) and read that here.
    let mut input = input.clone();
    if input.model_roles.is_empty()
        && let Ok(first) = get(core, 1)
    {
        input.model_roles = first.model_roles;
        // The table used to hold the bot's own effort too (`roles::migrate_own_effort`): it comes along.
        input.effort = input.effort.or(first.effort);
    }
    let input = &input;
    let (tools, model, model_roles) = validate(input)?;
    let id = core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO bots(name, title, avatar, role_prompt, model, tools, tools_tasks_only, model_roles, created_at, sort_order, effort) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, (SELECT COALESCE(MAX(sort_order), 0) + 1 FROM bots), ?10)",
            params![input.name.trim(), input.title, input.avatar, input.role_prompt, model, tools, input.tools_tasks_only, model_roles, now_ms(), input.effort.map(roles::effort_name)],
        )?;
        let id = tx.last_insert_rowid();
        // The default conversation: no channel, no tool list (design-thread-unification 3.4.4).
        tx.execute("INSERT INTO threads(bot_id, created_at) VALUES (?1, ?2)", params![id, now_ms()])?;
        tx.execute("UPDATE bots SET thread_id = ?1 WHERE id = ?2", params![tx.last_insert_rowid(), id])?;
        tx.commit()?;
        Ok(id)
    })?;
    get(core, id)
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Bot> {
    core.db
        .with(|c| {
            Ok(c.query_row(&format!("{SELECT} WHERE b.id = ?1"), [id], row)
                .optional()?)
        })?
        .ok_or_else(|| anyhow::anyhow!("bot {id} does not exist"))
}

pub fn list(core: &Core) -> anyhow::Result<Vec<Bot>> {
    core.db.with(|c| {
        let mut stmt = c.prepare(&format!("{SELECT} ORDER BY b.sort_order, b.id"))?;
        Ok(stmt.query_map([], row)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Stores the sidebar order: `ids` is the full list of bot ids in the new order. Bots missing from `ids`
/// (created meanwhile) keep their relative order after the listed ones.
pub fn reorder(core: &Core, ids: &[i64]) -> anyhow::Result<()> {
    core.db.with(|c| {
        let tx = c.transaction()?;
        let mut rest: Vec<i64> = tx
            .prepare("SELECT id FROM bots ORDER BY sort_order, id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut order: Vec<i64> = Vec::new();
        for id in ids {
            if let Some(i) = rest.iter().position(|r| r == id) {
                order.push(rest.remove(i));
            }
        }
        order.extend(rest);
        for (i, id) in order.iter().enumerate() {
            tx.execute(
                "UPDATE bots SET sort_order = ?1 WHERE id = ?2",
                params![i as i64 + 1, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// Role prompt changes take effect at the next compaction epoch (the prefix is frozen); tools and model
/// roles at the next turn (roles change the `task_create` description, so an edit costs one tool cache miss).
pub fn update(core: &Core, id: i64, input: &BotInput) -> anyhow::Result<Bot> {
    let (tools, model, model_roles) = validate(input)?;
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE bots SET name = ?1, title = ?2, avatar = ?3, role_prompt = ?4, model = ?5, tools = ?6, tools_tasks_only = ?7, model_roles = ?8, effort = ?10 WHERE id = ?9",
            params![input.name.trim(), input.title, input.avatar, input.role_prompt, model, tools, input.tools_tasks_only, model_roles, id, input.effort.map(roles::effort_name)],
        )?)
    })?;
    anyhow::ensure!(n == 1, "bot {id} does not exist");
    get(core, id)
}

/// Deletes the bot with its thread, tasks, memories and routines, and its spilled tool outputs.
pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    get(core, id)?;
    let conversations: Vec<i64> = conversations(core, id)?
        .iter()
        .map(|c| c.thread_id)
        .collect();
    crate::turns::drop_threads(core, &conversations);
    crate::tasks::abort_bot(core, id);
    crate::platform::bot_removed(core, id);
    let threads: Vec<i64> = core.db.with(|c| {
        let tx = c.transaction()?;
        let ids = tx
            .prepare("SELECT id FROM threads WHERE bot_id = ?1")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        // The threads go by cascade; their tool lists reference nothing and go first (3.4.1).
        thread::delete_tools(&tx, "SELECT id FROM threads WHERE bot_id = ?1", id)?;
        tx.execute("DELETE FROM bots WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(ids)
    })?;
    for thread_id in threads {
        let spill = agent::spill_dir(core, thread_id);
        if spill.exists() {
            std::fs::remove_dir_all(spill)?;
        }
    }
    // Its memories and its tool list went with it before S4 (foreign keys); the scope's rows go now.
    crate::scopes::forget(core, scope(id))?;
    // Its unread replies leave the Dock badge.
    crate::notify::refresh_badge(core)
}

/// Resets stale statuses, gives open report queue entries from before report cards their card, then starts the
/// turns (`start_turns`).
pub fn start(core: Arc<Core>) {
    for bot in list(&core).unwrap_or_default() {
        if bot.status != "idle" {
            set_status(&core, bot.id, "idle");
        }
    }
    if let Err(e) = crate::reports::post_missing_cards(&core) {
        tracing::warn!("report cards for open entries: {e:#}");
    }
    crate::turns::start(core);
}

/// Stores the status of the bot's default conversation (`CoreEvent::ThreadStatus` of its thread, `app.rs`) and tells
/// it (`CoreEvent::BotStatus`).
pub(crate) fn set_status(core: &Core, bot_id: i64, status: &str) {
    let r = core.db.with(|c| {
        c.execute(
            "UPDATE bots SET status = ?1 WHERE id = ?2",
            params![status, bot_id],
        )?;
        Ok(())
    });
    if let Err(e) = r {
        tracing::warn!("bot {bot_id} status update failed: {e:#}");
    }
    core.emit(CoreEvent::BotStatus {
        bot_id,
        status: status.into(),
    });
}

/// The role prompt of the bot's conversations (`TurnSetup::role_prompt`): `owner_role_prompt` in one without a channel,
/// then the bot's own role.
pub(crate) fn role_prompt(core: &Core, bot: &Bot, channel: bool) -> String {
    let mut s = match channel {
        true => String::new(),
        false => owner_role_prompt(core, bot),
    };
    if !bot.role_prompt.trim().is_empty() {
        s.push_str("\n\n# Role\n\n");
        s.push_str(bot.role_prompt.trim());
    }
    s
}

/// What a conversation without a channel (with the owner) is told after the bot's name: what the bot is and how it
/// works with the user, its tasks and the reports.
fn owner_role_prompt(core: &Core, bot: &Bot) -> String {
    let mut s = String::new();
    s.push_str(
        ".\nYou are a persistent assistant: this conversation never resets. Older turns are summarized and \
         long-term memories are kept: pinned ones are shown below in full, indexed ones as an index of titles \
         (read one with `memory_get`), and all of them are searchable with `memory_search`. \
         Your replies stream directly to the user's chat. Refer to a file by its absolute path in inline code. \
         Only when the user asks to see a text file's contents, write `![[/absolute/path]]` on a line of its own \
         (lines 10 to 20: `![[/absolute/path#L10-L20]]`) instead of copying them: the chat shows the file there \
         (Markdown rendered, other text as a code block) and Discord gets it as a code block or attachment, \
         while your context keeps only that line.\n\
         Messages wrapped in <system-input> come from routines, your tasks or other bots, not from the user.\n\
         The user has other bots too: `bot_list` shows them, `bot_message` sends one a letter. A letter to you \
         arrives as <system-input> starting with `Letter from bot #id`; answer it with `bot_message` when it \
         needs an answer.\n",
    );
    s.push_str(&format!(
        "Your persona, tone and conduct are in SOUL.md in your working directory; what is known about the user \
         (name, preferences, working style) is in USER.md ({}), shared by all of the user's assistants. Both are \
         shown below when not empty and, like memory, edits show from the next compaction{}. Keep facts about \
         the user in USER.md and events and working knowledge in memory.\n\n# How you work\n\n",
        persona::user_path(&core.data_dir).display(),
        if bot.tools_tasks_only {
            ""
        } else {
            "; you may edit them with your file tools"
        }
    ));
    if bot.tools_tasks_only {
        s.push_str(
            "You are the user's interface and a task manager. You have no file or shell tools: delegate any \
             multi-step work (code, files, shell, research) to a sub-agent",
        );
    } else {
        s.push_str(
            "You are the user's interface and a task manager. Your coding tools (file/shell, as listed in \
             your tool definitions) work in your own workspace; use them for quick checks and small edits. Delegate larger multi-step work (code changes, \
             research, anything in a project's repository) to a sub-agent",
        );
    }
    s.push_str(
        " with `task_create`, giving a clear title and a \
         self-contained instruction in its four required parts: `goal`, `scope` (globs of the files the task \
         may change or delete, and the invariants), `acceptance`, `solution_space`. For work in a repository, \
         pass it as `project` (an id or name: registered projects are not listed here, so look them up with \
         `project_list`; or the repository's absolute path) instead of writing the path into the instruction: \
         the task then works in its own git worktree and branch, and the harness merges its commits into the \
         default branch when a turn ends. Changes outside `scope` are listed in the handover; when the user \
         turned the scope check on in the settings, they hold the merge instead and the user decides on a \
         report card (merge them, or send the task back). Use `worktree: false` for reading or research in the main checkout. \
         Move a task created in the wrong place with `task_move`; merge a held or blocked branch with \
         `task_merge`. Track tasks with `task_list`/`task_get`, steer them with `task_message`, stop them \
         with `task_cancel`. \
         A user pointing out a defect can be an implicit request to fix it; use the surrounding context and \
         act when appropriate, not just explain. If you say you will do work, actually do it or delegate it \
         before ending; if unable, say so. Respect requests for explanation only and instructions not to change anything. \
         Anything the user must answer or act on (a choice, a confirmation, a go-ahead, a merge, an opinion on \
         samples or drafts) goes through one of two tools, and only through them. By default, `report`: an \
         explanation for the user plus decisions, which goes into the user's decision queue (the explanation \
         shows in this chat as a report card, its answer form waits in the form panel of the right column). The \
         exception, `ask_user`: a quick form with questions only, opened in the form panel at once; use it only \
         when a form must be opened right away (you cannot go on until the user answers, or the answer is \
         needed now). NEVER ask the user anything in chat prose, and never invite their opinion or \
         confirmation there; the only exception is free-form discussion the user started. Explanations, \
         questions, options and reasons MUST be in the user's language as USER.md gives it, NEVER English when \
         USER.md names another language. When a related report is still open, yours or a task's, add to it \
         (`report` with its `id`) instead of filing a second one; a task's report stays the task's, all its \
         answers go to the task and the answers to the decisions you added also come back to you. Do not ask \
         what USER.md or ordinary judgement already settles: decide and say why. After filing, end your turn: \
         the answers arrive as <system-input>. \
         A finished task turn files a structured report. Without decisions it arrives as <system-input>: relay \
         the outcome briefly. With decisions it is a report card too, the task's own explanation and decisions \
         shown the moment they arrive. You get no turn for it; the card is in your thread as a <harness-note>. \
         The harness passes the user's answers to the task (a finished task reopens) and resolves the report, \
         and a <harness-note> records that too. So do not relay, re-explain or re-ask a task's card: harness \
         notes never need a reply. Only when the user asks you about a card (in their own words, or with the \
         form's 「質問を送る」) do you answer, in the chat: what is being decided, what each option means in \
         practice and what follows from it. Do not answer the form for the user and do not file it again: it \
         stays open in the form panel. `report` show and `task_get` give you a task's full report when you need more. \
         When the user settles a card's decisions in the chat instead of the form, pass a task's on with \
         `task_message` (quoting the decision ids) and `report` resolve it; `report` dismiss one that the user \
         drops. In Discord there is no form: cards and quick forms are posted there as text, and you record the \
         user's reply with `report` answer or `ask_user` answer (see `report` list); a task's answers then go to \
         the task by themselves. \
         Be thorough and careful in replies to the user: explain fully and do not cut \
         things short; length is fine when it helps clarity. Answer simple conversational questions directly.",
    );
    s
}

/// A thread a bot talks in (`conversation`): its default conversation or one with a channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub thread_id: i64,
    pub bot_id: i64,
    /// None: only the owner writes here.
    pub channel: Option<thread::Channel>,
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
    let channel = platform
        .zip(address)
        .map(|(platform, address)| thread::Channel {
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

/// Every bot's conversations.
pub fn all_conversations(core: &Core) -> anyhow::Result<Vec<Conversation>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!("{CONVERSATION} ORDER BY t.id"))?;
        let rows = st.query_map([], conversation_row)?;
        let all: Vec<Option<Conversation>> = rows.collect::<rusqlite::Result<_>>()?;
        Ok(all.into_iter().flatten().collect())
    })
}

/// The bot's conversation on `channel.platform` at `channel.address` (`thread::ensure_channel`); an error when it is
/// another bot's.
pub fn ensure_channel(
    core: &Core,
    bot_id: i64,
    channel: &thread::Channel,
    initial: &[String],
) -> anyhow::Result<i64> {
    let found = thread::find_channel(core, channel)?;
    if let Some(id) = found {
        anyhow::ensure!(
            of_thread(core, id) == Some(bot_id),
            "{} {} is a conversation of another bot",
            channel.platform,
            channel.address
        );
    }
    let id = thread::ensure_channel(core, channel, initial)?;
    if found.is_none() {
        core.db.with(|c| {
            c.execute(
                "UPDATE threads SET bot_id = ?1 WHERE id = ?2",
                params![bot_id, id],
            )?;
            Ok(())
        })?;
    }
    Ok(id)
}

// ---- the bot's conversations (`turns.rs` runs their turns) -----------------------------------------------

/// How a message typed in the app reaches a busy bot (the `bot_send` command): Cmd+Shift+Enter interrupts the
/// running turn (`send_user_message`), Cmd+Enter queues behind it (`queue_user_message`). An idle bot gets either
/// at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    Interrupt,
    Queue,
}

pub use crate::turns::{Queued, Taken};

/// The bot's default conversation; an error for an unknown bot.
fn main_thread(core: &Core, bot_id: i64) -> anyhow::Result<i64> {
    Ok(get(core, bot_id)?.thread_id)
}

/// Interrupts the running turn (if any) of the bot's default conversation; the message runs in the next turn
/// (Cmd+Shift+Enter in the app, Discord, answered forms; `queue_user_message` waits instead). Output arrives as
/// CoreEvents.
pub fn send_user_message(core: &Arc<Core>, bot_id: i64, text: String) -> anyhow::Result<()> {
    send_user_input(core, bot_id, vec![Content::Text { text }], "human")
}

/// `send_user_message` with any content (text and images) and the origin to record (`human` or `discord`)
/// (`turns::send_user_input`).
pub fn send_user_input(
    core: &Arc<Core>,
    bot_id: i64,
    content: Vec<Content>,
    origin: &'static str,
) -> anyhow::Result<()> {
    crate::turns::send_user_input(core, main_thread(core, bot_id)?, content, origin)
}

/// A message in a channel to the conversation on `thread_id` (`turns::send_channel_input`).
pub fn send_channel_input(
    core: &Arc<Core>,
    thread_id: i64,
    content: Vec<Content>,
    speaker: Option<i64>,
) -> anyhow::Result<Taken> {
    crate::turns::send_channel_input(core, thread_id, content, speaker)
}

/// Compacts the conversation on `thread_id` now (`turns::compact`).
pub async fn compact_thread(
    core: &Arc<Core>,
    thread_id: i64,
    focus: Option<String>,
) -> anyhow::Result<bool> {
    crate::turns::compact(core, thread_id, focus).await
}

/// Stops the running turn of a conversation with a channel.
pub fn cancel_channel(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<()> {
    crate::turns::cancel(core, thread_id)
}

/// The status of a conversation with a channel (the values of `Bot.status`); `idle` before its first turn.
pub fn channel_status(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<String> {
    crate::turns::status(core, thread_id)
}

/// Cmd+Enter in the app: the message waits behind the running turn of the bot's default conversation
/// (`turns::queue_user_message`).
pub fn queue_user_message(core: &Arc<Core>, bot_id: i64, text: String) -> anyhow::Result<()> {
    crate::turns::queue_user_message(core, main_thread(core, bot_id)?, text)
}

/// The bot's queued messages, oldest first.
pub fn queued(core: &Core, bot_id: i64) -> anyhow::Result<Vec<Queued>> {
    crate::turns::queued(core, main_thread(core, bot_id)?)
}

/// Takes back queued messages of the bot before their turn (`turns::unqueue`).
pub fn unqueue(core: &Core, bot_id: i64, id: Option<i64>) -> anyhow::Result<Vec<String>> {
    crate::turns::unqueue(core, main_thread(core, bot_id)?, id)
}

/// The scope kind of a bot (design-crate-split 5.3): its memory, its skills and its tool list, seen by every
/// thread of the bot (its conversations and its tasks').
pub const KIND: &str = "bot";

/// The bot's scope.
pub fn scope(bot_id: i64) -> ScopeRef {
    ScopeRef::new(KIND, bot_id)
}

/// The bot of a bot's scope.
pub fn scope_bot(scope: ScopeRef) -> Option<i64> {
    (scope.kind == KIND).then_some(scope.id)
}

/// The bot a thread belongs to (the app's `threads.bot_id`); None for a thread of no bot.
pub fn of_thread(core: &Core, thread_id: i64) -> Option<i64> {
    core.db
        .with(|c| {
            Ok(c.query_row(
                "SELECT bot_id FROM threads WHERE id = ?1",
                [thread_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
        })
        .ok()
        .flatten()
}

/// The bot whose consolidation brings the scope's memory under its budget: the bot's own, a project's lead bot.
pub fn consolidating_bot(core: &Core, scope: ScopeRef) -> anyhow::Result<Option<i64>> {
    if scope.kind == crate::projects::KIND {
        return core.db.with(|c| {
            Ok(c.query_row(
                "SELECT bot_id FROM projects WHERE id = ?1",
                [scope.id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
        });
    }
    Ok(scope_bot(scope))
}

pub(crate) struct BotScope;

impl ScopeKind for BotScope {
    fn name(&self) -> &'static str {
        KIND
    }

    /// The turn's bot, for everything.
    fn visible(&self, core: &Core, turn: &tools::Turn<'_>, _: Use) -> anyhow::Result<Vec<Visible>> {
        let Some(bot_id) = of_thread(core, turn.thread_id) else {
            return Ok(Vec::new());
        };
        let name = get(core, bot_id).map(|b| b.name).unwrap_or_default();
        Ok(vec![Visible::new(bot_id, name)])
    }

    fn section(&self) -> Section {
        Section {
            order: 10,
            heading: "your own memory, in all your conversations",
            prefix: true,
        }
    }

    /// `bots/<id>/skills` and `skills-managed/bot-<id>` of every bot that has one.
    fn skill_roots(&self, core: &Core) -> anyhow::Result<Vec<skills::Root>> {
        Ok(skills::bot_roots(&core.data_dir))
    }
}

/// The skills a bot's conversations see (no project's: design-skills 5.2), with a channel or without
/// (design-thread-unification 3.4.6).
pub fn skill_view(bot_id: i64) -> crate::skills::View {
    crate::skills::View {
        bot: Some(bot_id),
        project: None,
    }
}

/// Queues a non-user input (routine prompt, task report) to the bot's default conversation. Pending inputs are
/// batched into one turn.
pub fn enqueue_system_input(core: &Arc<Core>, bot_id: i64, text: String) -> anyhow::Result<()> {
    enqueue(core, bot_id, text, None)
}

/// Like `enqueue_system_input`; `reply` receives the turn's final assistant text.
pub(crate) fn enqueue(
    core: &Arc<Core>,
    bot_id: i64,
    text: String,
    reply: Option<oneshot::Sender<String>>,
) -> anyhow::Result<()> {
    crate::turns::enqueue(core, main_thread(core, bot_id)?, text, reply, 0)
}

/// Queues a letter from another bot (`tools::letters`) as system input; `chain` counts it.
pub(crate) fn enqueue_letter(
    core: &Arc<Core>,
    bot_id: i64,
    text: String,
    chain: u32,
) -> anyhow::Result<()> {
    crate::turns::enqueue(core, main_thread(core, bot_id)?, text, None, chain)
}

/// The `chain` of the letters that started the current (or last) turn of the bot's default conversation; 0 when a
/// user message or no letter did.
pub(crate) fn turn_chain(core: &Arc<Core>, bot_id: i64) -> u32 {
    main_thread(core, bot_id).map_or(0, |t| crate::turns::chain(core, t))
}

/// Stops the running turn of the bot's default conversation (UI stop button).
pub fn cancel(core: &Arc<Core>, bot_id: i64) {
    if let Ok(t) = main_thread(core, bot_id) {
        let _ = crate::turns::cancel(core, t);
    }
}

/// Warms the provider cache for the next request of the bot's default conversation (`turns::prewarm`).
pub async fn prewarm(core: &Arc<Core>, bot_id: i64) -> anyhow::Result<()> {
    crate::turns::prewarm(core, main_thread(core, bot_id)?).await
}

/// Consolidates the bot's memory now (the "consolidate now" button), in its default conversation
/// (`turns::consolidate`).
pub async fn consolidate(core: &Arc<Core>, bot_id: i64) -> anyhow::Result<consolidate::Report> {
    crate::turns::consolidate(core, main_thread(core, bot_id)?).await
}

/// Compacts the bot's default conversation now (`/compact`, `focus`: what the summary should keep). Ok(false):
/// nothing to compact.
pub async fn compact(core: &Arc<Core>, bot_id: i64, focus: Option<String>) -> anyhow::Result<bool> {
    crate::turns::compact(core, main_thread(core, bot_id)?, focus).await
}

/// The setup of the conversation on `thread_id` from its bot's row (`Setup` of the ioti app, `app.rs`): the bot's
/// name, title, role prompt, model, effort and roles, its SOUL.md and working directory, and the tools its settings take away
/// (`bot_allows`).
pub(crate) fn turn_setup(core: &Core, thread_id: i64) -> anyhow::Result<TurnSetup> {
    let conv = conversation(core, thread_id)?
        .ok_or_else(|| anyhow::anyhow!("thread {thread_id} is no conversation"))?;
    let bot = get(core, conv.bot_id)?;
    let channel = conv.channel.is_some();
    let coding = tools::names();
    let without = coding
        .iter()
        .filter(|n| !bot_allows(&bot, &coding, n, channel))
        .cloned()
        .collect();
    Ok(TurnSetup {
        role_prompt: role_prompt(core, &bot, channel),
        soul: persona::soul_path(core, bot.id),
        cwd: core.data_dir.join("bots").join(bot.id.to_string()),
        name: bot.name,
        title: bot.title,
        model: bot.model,
        effort: bot.effort,
        roles: bot.model_roles,
        without,
    })
}

/// Every bot's conversations (`Setup::conversations`): each bot's default one, then those with a channel.
pub(crate) fn conversation_threads(core: &Core) -> anyhow::Result<Vec<i64>> {
    let mut out = Vec::new();
    for bot in list(core)? {
        out.extend(conversations(core, bot.id)?.iter().map(|c| c.thread_id));
    }
    Ok(out)
}

/// Whether the bot's settings let its conversations have tool `name`: a coding tool (`coding`, `tools::names`) only
/// when `Bot.tools` names it (empty: all of them) and they are not for its tasks only. A conversation with a channel
/// has `web_search` and `web_fetch` whatever the settings (design-thread-unification 4.5).
fn bot_allows(bot: &Bot, coding: &[String], name: &str, channel: bool) -> bool {
    !coding.iter().any(|c| c == name)
        || (channel && matches!(name, "web_search" | "web_fetch"))
        || (!bot.tools_tasks_only && (bot.tools.is_empty() || bot.tools.iter().any(|t| t == name)))
}

/// The tools and the context of a bot's conversation as its turns make them (`turns::tools_for`,
/// `turns::build_context`), for the tests.
#[cfg(test)]
pub(crate) fn tools_for(
    core: &Arc<Core>,
    _bot: &Bot,
    conv: &Conversation,
) -> anyhow::Result<Vec<Arc<dyn crate::agent::Tool>>> {
    crate::turns::tools_for(
        core,
        &core.turn_setup(conv.thread_id)?,
        &crate::turns::turn_of(conv.thread_id, conv.channel.as_ref()),
    )
}

#[cfg(test)]
pub(crate) fn build_context(
    core: &Arc<Core>,
    _bot: &Bot,
    setup: &TurnSetup,
    conv: &Conversation,
) -> anyhow::Result<(ioti_router::Context, Vec<Arc<dyn crate::agent::Tool>>)> {
    crate::turns::build_context(
        core,
        setup,
        &crate::turns::turn_of(conv.thread_id, conv.channel.as_ref()),
    )
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use std::time::Duration;

    use ioti_router::{Context, Message, StopReason, StreamOptions};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::app::{ACTION_JUDGE_PROMPT, action_check_needed};
    use crate::channel;
    use crate::turns::{Input, handle, run_turn, turn_opts, user};
    use crate::{Notification, NotificationKind, judge, prefix};

    const NOOP: &str = r#"{"ops":[]}"#;

    fn new_bot(core: &Core) -> Bot {
        create(
            core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn live(core: &Core, bot: &Bot) -> Vec<Message> {
        thread::load_live(core, bot.thread_id).unwrap().1
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn action_check_reconsiders_only_flagged_user_turns() {
        for (input, first, verdict, expected) in [
            (
                "文字の間隔が詰まりすぎる",
                "間隔が狭いようです。",
                true,
                "修正を依頼します。",
            ),
            (
                "再発防止を実装して",
                "実装します。",
                true,
                "作業を依頼します。",
            ),
            (
                "説明だけして、変更しないで",
                "原因を説明します。",
                false,
                "原因を説明します。",
            ),
            (
                "今日はいい天気ですね",
                "そうですね。",
                false,
                "そうですね。",
            ),
        ] {
            let judge_reply = if verdict {
                r#"{"reconsider":true}"#
            } else {
                r#"{"reconsider":false}"#
            };
            let mut script = vec![ScriptedLlm::text(first), ScriptedLlm::text(judge_reply)];
            if verdict {
                script.push(ScriptedLlm::text(expected));
            }
            script.push(ScriptedLlm::text(NOOP));
            let (core, llm, _dir) = testutil::core(script, 200_000);
            let bot = new_bot(&core);
            let h = handle(&core, bot.thread_id).unwrap();
            let mut events = core.events.subscribe();
            run_turn(
                &core,
                &h,
                vec![Input::User {
                    content: vec![Content::Text { text: input.into() }],
                    origin: "human",
                    speaker: None,
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let messages = live(&core, &bot);
            assert_eq!(thread::visible_text(messages.last().unwrap()), expected);
            assert_eq!(
                messages
                    .iter()
                    .filter(|m| thread::visible_text(m).contains("Before ending, reconsider"))
                    .count(),
                usize::from(verdict)
            );
            let seen = llm.seen.lock().unwrap();
            let judges: Vec<_> = seen
                .iter()
                .filter(|c| {
                    c.system
                        .iter()
                        .any(|s| s.text.contains(ACTION_JUDGE_PROMPT))
                })
                .collect();
            assert_eq!(judges.len(), 1);
            let judge_input = thread::visible_text(&judges[0].messages[0]);
            assert!(judge_input.contains(input));
            assert!(judge_input.contains(first));
            drop(seen);
            let notifications: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|e| match e {
                    CoreEvent::Notification(n) => Some(n),
                    _ => None,
                })
                .collect();
            assert_eq!(notifications.len(), 1);
            assert_eq!(notifications[0].body, expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn configured_mcp_tool_runs_in_bot_turn() {
        let script = vec![
            ScriptedLlm::tool_call("c1", "test__echo", serde_json::json!({"text":"from bot"})),
            ScriptedLlm::text("done"),
            ScriptedLlm::text(r#"{"reconsider":false}"#),
            ScriptedLlm::text(NOOP),
        ];
        let (core, llm, _dir) = testutil::core(script, 200_000);
        let bot = new_bot(&core);
        let server = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 method=m['method']
 r={'protocolVersion':'2025-06-18'} if method=='initialize' else {'tools':[{'name':'echo','inputSchema':{'type':'object'}}]} if method=='tools/list' else {'content':[{'type':'text','text':m['params']['arguments']['text']}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':r}),flush=True)
"#;
        crate::mcp_config::set(
            &core,
            &crate::mcp_config::Config {
                servers: vec![crate::mcp_config::ServerConfig {
                    name: "test".into(),
                    bot_ids: vec![bot.id],
                    connection: crate::mcp_config::Connection::Stdio {
                        command: "python3".into(),
                        args: vec!["-u".into(), "-c".into(), server.into()],
                        env: Default::default(),
                    },
                }],
                projects: vec![],
            },
        )
        .unwrap();
        run_turn(
            &core,
            &handle(&core, bot.thread_id).unwrap(),
            vec![Input::User {
                content: vec![Content::Text {
                    text: "run tool".into(),
                }],
                origin: "human",
                speaker: None,
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let seen = llm.seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|ctx| ctx.tools.iter().any(|tool| tool.name == "test__echo"))
        );
        assert!(seen.iter().any(|ctx| {
            ctx.messages
                .iter()
                .any(|m| thread::visible_text(m).contains("from bot"))
        }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn action_check_sees_tool_calls_and_results() {
        let script = vec![
            ScriptedLlm::tool_call(
                "c1",
                "bash",
                serde_json::json!({"command": "echo inspected"}),
            ),
            ScriptedLlm::text("確認しました。"),
            ScriptedLlm::text(r#"{"reconsider":false}"#),
            ScriptedLlm::text(NOOP),
        ];
        let (core, llm, _dir) = testutil::core(script, 200_000);
        let bot = new_bot(&core);
        run_turn(
            &core,
            &handle(&core, bot.thread_id).unwrap(),
            vec![Input::User {
                content: vec![Content::Text {
                    text: "確認して".into(),
                }],
                origin: "human",
                speaker: None,
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let seen = llm.seen.lock().unwrap();
        let judge = seen
            .iter()
            .find(|c| {
                c.system
                    .iter()
                    .any(|s| s.text.contains(ACTION_JUDGE_PROMPT))
            })
            .unwrap();
        let text = thread::visible_text(&judge.messages[0]);
        assert!(text.contains("called bash"));
        assert!(text.contains("inspected"));
    }

    #[test]
    fn action_check_skips_successful_submissions_but_not_failed_or_read_only_calls() {
        let call = |name: &str, args: serde_json::Value, error: bool| {
            vec![
                Message::Assistant {
                    content: ScriptedLlm::tool_call("id", name, args),
                    provider: "test".into(),
                    model: "m".into(),
                    api: "test".into(),
                    usage: Default::default(),
                    stop_reason: StopReason::ToolUse,
                    error: None,
                    timestamp: 0,
                },
                Message::ToolResult {
                    tool_call_id: "id".into(),
                    tool_name: name.into(),
                    content: vec![],
                    is_error: error,
                    timestamp: 0,
                },
            ]
        };
        assert!(!action_check_needed(
            true,
            StopReason::Stop,
            &call("task_create", serde_json::json!({}), false)
        ));
        assert!(!action_check_needed(
            true,
            StopReason::Stop,
            &call("report", serde_json::json!({}), false)
        ));
        assert!(action_check_needed(
            true,
            StopReason::Stop,
            &call("report", serde_json::json!({"action":"list"}), false)
        ));
        assert!(action_check_needed(
            true,
            StopReason::Stop,
            &call("task_create", serde_json::json!({}), true)
        ));
        assert!(!action_check_needed(false, StopReason::Stop, &[]));
        assert!(!action_check_needed(true, StopReason::Aborted, &[]));
    }

    struct FailingJudge(Arc<ScriptedLlm>);

    impl ioti_router::Llm for FailingJudge {
        fn stream(
            &self,
            model: &ioti_router::Model,
            ctx: &Context,
            opts: &StreamOptions,
        ) -> ioti_router::EventStream {
            if ctx
                .system
                .iter()
                .any(|s| s.text.contains(ACTION_JUDGE_PROMPT))
            {
                let message = Message::Assistant {
                    content: vec![],
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    api: model.api.clone(),
                    usage: Default::default(),
                    stop_reason: StopReason::Error,
                    error: Some("judge unavailable".into()),
                    timestamp: 0,
                };
                return Box::pin(futures::stream::iter([ioti_router::Event::Error {
                    message,
                    metrics: Default::default(),
                }]));
            }
            self.0.stream(model, ctx, opts)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn judge_failure_keeps_original_answer() {
        let dir = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new([
            ScriptedLlm::text("元の返答"),
            ScriptedLlm::text(NOOP),
        ]));
        let catalog = Arc::new(ioti_router::Catalog::from_models(vec![testutil::model(
            200_000,
        )]));
        let core = Core::open_in_memory(
            dir.path().to_path_buf(),
            Arc::new(FailingJudge(llm)),
            catalog,
        )
        .unwrap();
        let bot = new_bot(&core);
        run_turn(
            &core,
            &handle(&core, bot.thread_id).unwrap(),
            vec![Input::User {
                content: vec![Content::Text {
                    text: "こんにちは".into(),
                }],
                origin: "human",
                speaker: None,
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            thread::visible_text(live(&core, &bot).last().unwrap()),
            "元の返答"
        );
        assert_eq!(get(&core, bot.id).unwrap().status, "idle");
    }

    /// Chat from `ScriptedLlm`; judge-only requests answered with probability `p` of yes, and kept.
    struct JevJudge {
        chat: Arc<ScriptedLlm>,
        p: f64,
        asked: std::sync::Mutex<Vec<judge::JudgeRequest>>,
    }

    impl ioti_router::Llm for JevJudge {
        fn stream(
            &self,
            model: &ioti_router::Model,
            ctx: &Context,
            opts: &StreamOptions,
        ) -> ioti_router::EventStream {
            self.chat.stream(model, ctx, opts)
        }

        fn judge<'a>(
            &'a self,
            _model: &'a ioti_router::Model,
            req: &'a judge::JudgeRequest,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<judge::JudgeResult>> {
            self.asked.lock().unwrap().push(req.clone());
            let answer = judge::Answer::Noul {
                yes: self.p >= 0.5,
                probability: Some(self.p),
            };
            Box::pin(async move {
                Ok(judge::JudgeResult {
                    answers: [("reconsider".to_string(), answer)].into(),
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_judge_only_model_in_the_judge_role_flags_only_when_fairly_sure() {
        // 0.6 leans yes but is unsure: no flag. 0.8: the one extra step.
        for (p, flagged) in [(0.6, false), (0.8, true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut script = vec![ScriptedLlm::text("直します。")];
            if flagged {
                script.push(ScriptedLlm::text("依頼しました。"));
            }
            script.push(ScriptedLlm::text(NOOP));
            let llm = Arc::new(JevJudge {
                chat: Arc::new(ScriptedLlm::new(script)),
                p,
                asked: Default::default(),
            });
            let jev = ioti_router::Model {
                id: "jev".into(),
                api: "typesafe".into(),
                kind: Some("judge".into()),
                ..testutil::model(65_536)
            };
            let catalog = Arc::new(ioti_router::Catalog::from_models(vec![
                testutil::model(200_000),
                jev,
            ]));
            let core =
                Core::open_in_memory(dir.path().to_path_buf(), llm.clone(), catalog).unwrap();
            let bot = create(
                &core,
                &BotInput {
                    name: "Ann".into(),
                    model: "test/m".into(),
                    model_roles: serde_json::from_value(
                        serde_json::json!({"judge": {"model": "test/jev"}}),
                    )
                    .unwrap(),
                    ..Default::default()
                },
            )
            .unwrap();
            run_turn(
                &core,
                &handle(&core, bot.thread_id).unwrap(),
                vec![Input::User {
                    content: vec![Content::Text {
                        text: "余白が詰まりすぎる".into(),
                    }],
                    origin: "human",
                    speaker: None,
                }],
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let asked = llm.asked.lock().unwrap();
            assert_eq!(asked.len(), 1);
            // The same question, sent as a Noul; the turn is the state.
            assert!(matches!(&asked[0].questions[0],
                (name, judge::Question::Noul { instructions, .. })
                if name == "reconsider" && instructions == ACTION_JUDGE_PROMPT));
            assert!(
                asked[0].state["turn_inputs"]
                    .as_str()
                    .unwrap()
                    .contains("余白が詰まりすぎる")
            );
            let reminders = live(&core, &bot)
                .iter()
                .filter(|m| thread::visible_text(m).contains("Before ending, reconsider"))
                .count();
            assert_eq!(reminders, usize::from(flagged));
        }
    }

    #[test]
    fn reorder_persists_and_new_bots_go_last() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let ids: Vec<i64> = (0..3).map(|_| new_bot(&core).id).collect();
        let names = |core: &Core| list(core).unwrap().iter().map(|b| b.id).collect::<Vec<_>>();
        assert_eq!(names(&core), ids);
        reorder(&core, &[ids[2], ids[0], ids[1]]).unwrap();
        assert_eq!(names(&core), vec![ids[2], ids[0], ids[1]]);
        let new = new_bot(&core).id;
        assert_eq!(names(&core), vec![ids[2], ids[0], ids[1], new]);
        // Partial lists keep the rest after the listed ones.
        reorder(&core, &[ids[1]]).unwrap();
        assert_eq!(names(&core), vec![ids[1], ids[2], ids[0], new]);
    }

    #[test]
    fn new_bot_copies_bot_1_roles_unless_given() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let mk = |name: &str, roles: serde_json::Value| BotInput {
            name: name.into(),
            model: "test/m".into(),
            model_roles: serde_json::from_value(roles).unwrap(),
            ..Default::default()
        };
        // No bot 1 yet: empty table.
        let first = create(&core, &mk("A", serde_json::json!({}))).unwrap();
        assert!(first.model_roles.is_empty());
        update(
            &core,
            first.id,
            &mk(
                "A",
                serde_json::json!({"smol": {"model": "test/s"}, "default": {"effort": "low"}}),
            ),
        )
        .unwrap();
        let copied = create(&core, &mk("B", serde_json::json!({}))).unwrap();
        assert_eq!(
            copied.model_roles,
            get(&core, first.id).unwrap().model_roles
        );
        assert!(!copied.model_roles.is_empty());
        // The bot's own effort comes along with the table it used to be part of.
        update(
            &core,
            first.id,
            &BotInput {
                effort: Some(ioti_router::Effort::High),
                ..mk(
                    "A",
                    serde_json::json!({"smol": {"model": "test/s"}, "default": {"effort": "low"}}),
                )
            },
        )
        .unwrap();
        let copied = create(&core, &mk("B2", serde_json::json!({}))).unwrap();
        assert_eq!(copied.effort, Some(ioti_router::Effort::High));
        let own = create(
            &core,
            &mk("C", serde_json::json!({"slow": {"model": "test/x"}})),
        )
        .unwrap();
        assert_eq!(own.model_roles.len(), 1);
        assert!(own.model_roles.contains_key("slow"));
    }

    #[test]
    fn model_roles_are_per_bot() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let plain = new_bot(&core);
        let input = BotInput {
            name: "Bo".into(),
            model: "test/m".into(),
            effort: Some(ioti_router::Effort::Low),
            model_roles: serde_json::from_value(serde_json::json!({
                "default": {"model": "test/other", "effort": "high"},
                "smol": {"model": "test/m", "effort": "low"},
                "scribe": {}
            }))
            .unwrap(),
            ..Default::default()
        };
        let bot = create(&core, &input).unwrap();
        // The bot's own model and effort and the `default` role (its sub-agents') are kept apart.
        assert_eq!(bot.model, "test/m");
        assert_eq!(bot.effort, Some(ioti_router::Effort::Low));
        assert_eq!(
            bot.model_roles[roles::DEFAULT].model.as_deref(),
            Some("test/other")
        );
        let setup = core.turn_setup(bot.thread_id).unwrap();
        assert_eq!(setup.model, "test/m");
        assert_eq!(
            turn_opts(&setup, bot.thread_id).reasoning,
            Some(ioti_router::Effort::Low)
        );
        let setup = core.turn_setup(plain.thread_id).unwrap();
        assert_eq!(turn_opts(&setup, plain.thread_id).reasoning, None);
        assert_eq!(roles::for_bot(&bot, roles::SMOL).unwrap().model, "test/m");
        assert_eq!(
            roles::for_bot(&bot, "scribe").unwrap(),
            roles::Resolved {
                model: "test/other".into(),
                effort: Some(ioti_router::Effort::High)
            }
        );
        // Without a `default` role the sub-agents run as the bot itself.
        let mut own = input.clone();
        own.model_roles.remove(roles::DEFAULT);
        let own = update(&core, bot.id, &own).unwrap();
        assert_eq!(
            roles::for_bot(&own, "scribe").unwrap(),
            roles::Resolved {
                model: "test/m".into(),
                effort: Some(ioti_router::Effort::Low)
            }
        );
        let bot = update(&core, bot.id, &input).unwrap();
        assert!(roles::for_bot(&plain, "scribe").is_err());
        let def = |b: &Bot| {
            let tools = testutil::tools(&core, b.id);
            let t = tools
                .iter()
                .find(|t| t.def().name == "task_create")
                .unwrap();
            t.def().description
        };
        assert!(
            def(&bot).contains("scribe (test/other, high)"),
            "{}",
            def(&bot)
        );
        assert!(!def(&plain).contains("scribe"));
    }

    #[test]
    fn crud() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        assert_eq!((bot.status.as_str(), bot.tools.len()), ("idle", 0));
        let input = BotInput {
            name: "Bo".into(),
            model: "test/m".into(),
            tools: vec!["read".into()],
            ..Default::default()
        };
        let bot = update(&core, bot.id, &input).unwrap();
        assert_eq!(
            (bot.name.as_str(), bot.tools.clone()),
            ("Bo", vec!["read".to_string()])
        );
        assert!(
            update(
                &core,
                bot.id,
                &BotInput {
                    tools: vec!["nope".into()],
                    ..input.clone()
                }
            )
            .is_err()
        );
        assert!(
            create(
                &core,
                &BotInput {
                    name: "x".into(),
                    model: "nomodel".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        thread::append_message(&core, bot.thread_id, &user("searchable words".into())).unwrap();
        assert_eq!(list(&core).unwrap().len(), 1);
        delete(&core, bot.id).unwrap();
        assert!(get(&core, bot.id).is_err());
        let fts: i64 = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'searchable'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(fts, 0, "cascade delete must clean events_fts");
    }

    fn tool_names(core: &Arc<Core>, bot: &Bot) -> Vec<String> {
        agent::tool_defs(&tools_for(core, bot, &default_conv(core, bot)).unwrap())
            .into_iter()
            .map(|d| d.name)
            .collect()
    }

    const ORCHESTRATION: [&str; 26] = [
        "ask_user",
        "bot_list",
        "bot_message",
        "memory_add",
        "memory_get",
        "memory_remove",
        "memory_search",
        "memory_update",
        "project_create",
        "project_list",
        "project_update",
        "report",
        "routine_create",
        "routine_delete",
        "routine_list",
        "routine_run",
        "routine_update",
        "skill",
        "skill_manage",
        "task_cancel",
        "task_create",
        "task_get",
        "task_list",
        "task_merge",
        "task_message",
        "task_move",
    ];

    #[test]
    fn bot_thread_gets_configured_tools_with_memory_and_task_tools() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        // No tools checked = all coding tools.
        let mut want: Vec<String> = tools::names();
        want.extend(ORCHESTRATION.map(String::from));
        want.sort();
        assert_eq!(tool_names(&core, &bot), want);

        let bot = update(
            &core,
            bot.id,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                tools: vec!["bash".into(), "edit".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let mut want: Vec<String> = vec!["bash".into(), "edit".into()];
        want.extend(ORCHESTRATION.map(String::from));
        want.sort();
        assert_eq!(tool_names(&core, &bot), want);
        assert!(
            !prefix::for_bot(&core, &bot).unwrap().blocks[0]
                .text
                .contains("no file or shell tools")
        );
    }

    #[test]
    fn tasks_only_bot_orchestrates_without_file_or_shell_tools() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = create(
            &core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                tools: vec!["bash".into()],
                tools_tasks_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(get(&core, bot.id).unwrap().tools_tasks_only);
        assert_eq!(tool_names(&core, &bot), ORCHESTRATION);
        assert!(
            prefix::for_bot(&core, &bot).unwrap().blocks[0]
                .text
                .contains("no file or shell tools")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reply_off_screen_is_unread_and_notified() {
        let turns = vec![
            ScriptedLlm::text("first reply"),
            ScriptedLlm::text(r#"{"reconsider":false}"#),
            ScriptedLlm::text(NOOP),
            ScriptedLlm::text("second reply"),
            ScriptedLlm::text(r#"{"reconsider":false}"#),
            ScriptedLlm::text(NOOP),
        ];
        let (core, _llm, _dir) = testutil::core(turns, 200_000);
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();
        let notes = |events: &mut crate::events::Receiver| -> Vec<Notification> {
            std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|ev| match ev {
                    CoreEvent::Notification(n) => Some(n),
                    _ => None,
                })
                .collect()
        };

        send_user_message(&core, bot.id, "go".into()).unwrap();
        eventually(|| get(&core, bot.id).unwrap().unread == 1).await;
        let got = notes(&mut events);
        let [n] = &got[..] else { panic!("{got:?}") };
        assert!(matches!(n.kind, NotificationKind::BotReply));
        assert_eq!(
            (n.title.as_str(), n.body.as_str(), n.bot_id),
            ("Ann", "first reply", Some(bot.id))
        );

        // Shown in a focused window: read, and the next reply stays read without a notification.
        crate::unread::set_open(&core, Some(bot.id)).unwrap();
        crate::unread::set_focused(&core, true).unwrap();
        assert_eq!(get(&core, bot.id).unwrap().unread, 0);
        send_user_message(&core, bot.id, "again".into()).unwrap();
        eventually(|| live(&core, &bot).len() == 4).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        assert_eq!(get(&core, bot.id).unwrap().unread, 0);
        assert!(notes(&mut events).is_empty());
    }

    fn texts(core: &Core, thread_id: i64) -> Vec<String> {
        let (_, messages) = thread::load_live(core, thread_id).unwrap();
        messages.iter().map(thread::visible_text).collect()
    }

    /// The bot's default conversation.
    fn default_conv(core: &Core, bot: &Bot) -> Conversation {
        conversation(core, bot.thread_id).unwrap().unwrap()
    }

    /// The bot's conversation in Discord channel `channel`; `full`: without a tool list.
    fn channel_conv(core: &Core, bot: &Bot, channel: &str, full: bool) -> Conversation {
        let conv = testutil::channel(core, bot.id, channel);
        if full {
            thread::set_tools(core, conv.thread_id, None).unwrap();
        }
        conv
    }

    fn said(text: &str) -> Vec<Content> {
        vec![Content::Text {
            text: channel::mark("arx", 7, crate::now_ms(), true, text),
        }]
    }

    /// A channel's turn leaves the owner alone: no unread reply, notification, missed action check or bot status.
    /// Keeping quiet (`<no-reply/>`) answers nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_turn_has_no_unread_notification_or_action_check() {
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("hello there"),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text(channel::NO_REPLY),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let p = channel_conv(&core, &bot, "c1", false);
        let mut events = core.events.subscribe();

        send_channel_input(&core, p.thread_id, said("hi, what are you up to?"), Some(7)).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 2).await;
        eventually(|| channel_status(&core, p.thread_id).unwrap() == "idle").await;
        assert_eq!(texts(&core, p.thread_id)[1], "hello there");
        let (tx, rx) = oneshot::channel();
        handle(&core, p.thread_id)
            .unwrap()
            .send(Input::System {
                text: "say something".into(),
                reply: Some(tx),
                chain: 0,
            })
            .unwrap();
        assert_eq!(rx.await.unwrap(), "");
        eventually(|| llm.seen.lock().unwrap().len() == 4).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Two turns and their update passes: no judge request.
        assert_eq!(llm.seen.lock().unwrap().len(), 4);
        assert_eq!(texts(&core, p.thread_id).last().unwrap(), channel::NO_REPLY);

        assert_eq!(get(&core, bot.id).unwrap().unread, 0);
        assert_eq!(get(&core, bot.id).unwrap().status, "idle");
        let mut channel_statuses = Vec::new();
        while let Ok(ev) = events.try_recv() {
            match ev {
                CoreEvent::ChannelStatus {
                    thread_id, status, ..
                } if thread_id == p.thread_id => channel_statuses.push(status),
                CoreEvent::BotStatus { .. }
                | CoreEvent::Notification(_)
                | CoreEvent::BotUnread { .. } => {
                    panic!("{ev:?}")
                }
                _ => {}
            }
        }
        assert_eq!(channel_statuses, ["thinking", "idle", "thinking", "idle"]);
    }

    /// A channel with the Discord default list gets web search, memory and skills only (design-thread-unification
    /// 3.4.4); one without a list the default conversation's tools.
    #[test]
    fn a_channel_with_the_default_list_has_no_shell_files_tasks_or_reports() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        let chat = channel_conv(&core, &bot, "c1", false);
        let names = |p: &Conversation| -> Vec<String> {
            agent::tool_defs(&tools_for(&core, &bot, p).unwrap())
                .into_iter()
                .map(|d| d.name)
                .collect()
        };
        let mut got = names(&chat);
        got.sort();
        assert_eq!(
            got,
            [
                "memory_add",
                "memory_get",
                "memory_remove",
                "memory_search",
                "memory_update",
                "skill",
                "web_fetch",
                "web_search"
            ]
        );
        for absent in [
            "bash",
            "read",
            "write",
            "task_create",
            "report",
            "ask_user",
            "skill_manage",
        ] {
            assert!(!got.iter().any(|n| n == absent), "{absent}");
        }
        let full = channel_conv(&core, &bot, "c2", true);
        assert_eq!(names(&full), tool_names(&core, &bot));
    }

    /// A user row of a bot's default conversation stored without an origin reads `human` once the app's schema has
    /// filled it in (`app::schema`, S6); core alone would call it `system`.
    #[test]
    fn a_row_without_origin_gets_the_apps_after_migration() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        thread::append_message(&core, bot.thread_id, &user("legacy".into())).unwrap();
        let origin = || {
            thread::events(&core, bot.thread_id, None, 10).unwrap()[0]
                .origin
                .clone()
        };
        assert_eq!(origin().as_deref(), Some("system"));
        core.db.with(|c| (crate::app::SCHEMA.migrate)(c)).unwrap();
        assert_eq!(origin().as_deref(), Some("human"));
    }

    /// A usage limit wait that starts in a bot's turn is notified once (`app.rs`, from `CoreEvent::LimitWait`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_usage_limit_wait_is_notified_once() {
        let (core, _llm, _dir) =
            testutil::core_limited((0..3).map(|_| ScriptedLlm::text(NOOP)).collect(), 3, None);
        let bot = new_bot(&core);
        send_user_message(&core, bot.id, "first".into()).unwrap();
        let notices = || -> i64 {
            core.db
                .with(|c| {
                    Ok(c.query_row(
                        "SELECT COUNT(DISTINCT dedupe_key) FROM notification_log WHERE kind = 'quota_exhausted'",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap()
        };
        eventually(|| notices() == 1).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        assert_eq!(notices(), 1);
    }

    /// A routine of the bot goes to its default conversation; the app notifies its result with the bot's name.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_routine_notifies_its_result() {
        let turns = vec![
            ScriptedLlm::text("All green.\n\nDetails follow."),
            ScriptedLlm::text(r#"{"reconsider":false}"#),
            ScriptedLlm::text(NOOP),
        ];
        let (core, _llm, _dir) = testutil::core(turns, 200_000);
        let bot = new_bot(&core);
        let r = crate::routines::create(
            &core,
            &crate::routines::RoutineInput {
                bot_id: bot.id,
                cron: "0 9 * * *".into(),
                prompt: "status?".into(),
                enabled: true,
            },
        )
        .unwrap();
        assert_eq!((r.thread_id, r.bot_id), (bot.thread_id, bot.id));
        assert_eq!(
            crate::routines::list(&core, Some(bot.id)).unwrap(),
            std::slice::from_ref(&r)
        );
        let mut events = core.events.subscribe();
        crate::routines::fire(core.clone(), r).await;
        let n = loop {
            if let CoreEvent::Notification(n) = events.recv().await.unwrap() {
                break n;
            }
        };
        assert_eq!(n.kind, NotificationKind::RoutineResult);
        assert_eq!(n.body, "All green.\nDetails follow.");
        assert_eq!(n.bot_id, Some(bot.id));
    }

    /// A bot's channel is its own: another bot cannot take it; the bot's conversations are its default one, then its
    /// channels; they go with the bot, their tool lists too.
    #[test]
    fn a_bots_channels_go_with_it() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        let p = testutil::channel(&core, bot.id, "c1");
        assert!(!p.default && p.bot_id == bot.id);
        let other = new_bot(&core);
        assert!(ensure_channel(&core, other.id, p.channel.as_ref().unwrap(), &[]).is_err());
        let main = conversation(&core, bot.thread_id).unwrap().unwrap();
        assert!(main.default && main.channel.is_none());
        assert_eq!(
            conversations(&core, bot.id)
                .unwrap()
                .iter()
                .map(|c| c.thread_id)
                .collect::<Vec<_>>(),
            [bot.thread_id, p.thread_id]
        );
        assert_eq!(get(&core, bot.id).unwrap().thread_id, bot.thread_id);
        delete(&core, bot.id).unwrap();
        assert_eq!(conversation(&core, p.thread_id).unwrap(), None);
        let lists: i64 = core
            .db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM tool_lists", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(lists, 0, "the bot's threads take their tool lists along");
    }
}

/// Design-thread-unification 4.4: the prefix and tools of a default conversation, and of a channel with the
/// Discord default list, are what they were before U1 (`testdata/u1_golden.json`, written by `prefix::for_bot`,
/// `prefix::for_place` and `tools_for` of ac5d5c5, the data directory as `<data>`; tools as their names and
/// `prefix::tools_hash`). The skill there is the bot's own, so the end of `own_only` changes nothing.
#[cfg(test)]
mod u1_golden {
    use super::*;
    use crate::agent::Tool;
    use crate::agent::testutil;
    use crate::prefix;

    #[test]
    fn the_prefix_and_tools_are_those_of_before_u1() {
        let (core, _llm, dir) = testutil::core(vec![], 200_000);
        let home = tempfile::tempdir().unwrap();
        let mut out = serde_json::Map::new();
        let tools = |t: &[Arc<dyn Tool>]| {
            let defs = agent::tool_defs(t);
            serde_json::json!({
                "names": defs.iter().map(|d| d.name.clone()).collect::<Vec<_>>(),
                "hash": prefix::tools_hash(&defs),
            })
        };
        for (key, tasks_only) in [("full", false), ("tasks_only", true)] {
            let bot = create(
                &core,
                &BotInput {
                    name: "Mia".into(),
                    title: "the helper".into(),
                    role_prompt: "Be brief.".into(),
                    model: "test/m".into(),
                    tools_tasks_only: tasks_only,
                    ..Default::default()
                },
            )
            .unwrap();
            let d = crate::skills::bot_dir(dir.path(), bot.id).join("quiz");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("SKILL.md"),
                "---\nname: quiz\ndescription: Asks a quiz.\n---\n# quiz\n\nBody.\n",
            )
            .unwrap();
            crate::skills::sync_with_home(&core, Some(home.path())).unwrap();
            persona::write_soul(&core, bot.id, "Answer like a pirate.\n").unwrap();
            let texts = |p: &prefix::Prefix| -> Vec<String> {
                p.blocks.iter().map(|b| b.text.clone()).collect()
            };
            let main = conversation(&core, bot.thread_id).unwrap().unwrap();
            let main_tools = tools_for(&core, &bot, &main).unwrap();
            let setup = core.turn_setup(bot.thread_id).unwrap();
            let main_prefix = build_context(&core, &bot, &setup, &main).unwrap();
            assert_eq!(main_prefix.1.len(), main_tools.len());
            let main_prefix = prefix::load(&core, bot.thread_id, None).unwrap().unwrap();
            let conv = testutil::channel(&core, bot.id, "c1");
            let pb = Bot {
                thread_id: conv.thread_id,
                ..bot.clone()
            };
            let setup = core.turn_setup(conv.thread_id).unwrap();
            let (_, chan_tools) = build_context(&core, &pb, &setup, &conv).unwrap();
            let chan = prefix::load(&core, conv.thread_id, None).unwrap().unwrap();
            out.insert(
                key.into(),
                serde_json::json!({
                    "default": {"blocks": texts(&main_prefix), "hashes": main_prefix.hashes, "tools": tools(&main_tools)},
                    "channel": {"blocks": texts(&chan), "hashes": chan.hashes, "tools": tools(&chan_tools)},
                }),
            );
        }
        let got = serde_json::to_string_pretty(&out)
            .unwrap()
            .replace(&dir.path().display().to_string(), "<data>");
        if std::env::var_os("U1_GOLDEN_WRITE").is_some() {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/u1_golden.json");
            std::fs::write(path, got.clone() + "\n").unwrap();
        }
        let want = include_str!("testdata/u1_golden.json");
        let (mut got, mut want): (serde_json::Value, serde_json::Value) = (
            serde_json::from_str(&got).unwrap(),
            serde_json::from_str(want).unwrap(),
        );
        for v in [&mut got, &mut want] {
            for conv in v
                .as_object_mut()
                .unwrap()
                .values_mut()
                .flat_map(|b| b.as_object_mut().unwrap().values_mut())
            {
                // The hashes are of the texts before `<data>` replaced the data directory: their sections only.
                let keys: Vec<String> = conv["hashes"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect();
                conv["hashes"] = serde_json::json!(keys);
            }
        }
        assert_eq!(got, want);
    }
}

/// S2 of design-crate-split: a conversation's tools from the tool registry are those `tools_for` gave before it
/// (`testdata/s2_tools_golden.json`, written by `tools_for` of 765334f; tools as their names and
/// `prefix::tools_hash`), for the default conversation and a channel with and without a list, under each kind of
/// bot tool setting. `S2_GOLDEN_WRITE=1` writes the file instead.
#[cfg(test)]
mod s2_golden {
    use super::*;
    use crate::agent::Tool;
    use crate::agent::testutil;
    use crate::prefix;

    #[test]
    fn a_conversations_tools_are_those_of_before_the_registry() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let mut out = serde_json::Map::new();
        let tools = |t: &[Arc<dyn Tool>]| {
            let defs = agent::tool_defs(t);
            serde_json::json!({
                "names": defs.iter().map(|d| d.name.clone()).collect::<Vec<_>>(),
                "hash": prefix::tools_hash(&defs),
            })
        };
        let settings: [(&str, &[&str], bool); 5] = [
            ("all", &[], false),
            ("tasks_only", &[], true),
            ("some", &["bash", "edit", "web_fetch"], false),
            ("image_only", &["image_generate"], false),
            ("some_tasks_only", &["bash", "web_search"], true),
        ];
        for (i, (key, names, tasks_only)) in settings.into_iter().enumerate() {
            let bot = create(
                &core,
                &BotInput {
                    name: format!("B{i}"),
                    model: "test/m".into(),
                    tools: names.iter().map(|s| s.to_string()).collect(),
                    tools_tasks_only: tasks_only,
                    ..Default::default()
                },
            )
            .unwrap();
            let main = conversation(&core, bot.thread_id).unwrap().unwrap();
            let listed = testutil::channel(&core, bot.id, "listed");
            let full = testutil::channel(&core, bot.id, "full");
            thread::set_tools(&core, full.thread_id, None).unwrap();
            let narrowed = testutil::channel(&core, bot.id, "narrowed");
            let few: Vec<String> = ["bash", "memory_get", "web_fetch", "task_list", "gh__issues"]
                .map(String::from)
                .into();
            thread::set_tools(&core, narrowed.thread_id, Some(&few)).unwrap();
            let mut cases = serde_json::Map::new();
            cases.insert(
                "default".into(),
                tools(&tools_for(&core, &bot, &main).unwrap()),
            );
            cases.insert(
                "channel_listed".into(),
                tools(&tools_for(&core, &bot, &listed).unwrap()),
            );
            cases.insert(
                "channel_full".into(),
                tools(&tools_for(&core, &bot, &full).unwrap()),
            );
            cases.insert(
                "channel_narrowed".into(),
                tools(&tools_for(&core, &bot, &narrowed).unwrap()),
            );
            thread::set_tools(&core, bot.thread_id, Some(&few)).unwrap();
            let main = conversation(&core, bot.thread_id).unwrap().unwrap();
            cases.insert(
                "default_narrowed".into(),
                tools(&tools_for(&core, &bot, &main).unwrap()),
            );
            out.insert(key.into(), cases.into());
        }
        let got = serde_json::Value::Object(out);
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/testdata/s2_tools_golden.json"
        );
        if std::env::var_os("S2_GOLDEN_WRITE").is_some() {
            std::fs::write(path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
        }
        let want: serde_json::Value =
            serde_json::from_str(include_str!("testdata/s2_tools_golden.json")).unwrap();
        assert_eq!(got, want);
    }
}
