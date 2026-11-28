//! OWNER: CoreBots. Bot roster CRUD and the turn runtime.
//!
//! Each bot has one eternal default conversation (`Bot.thread_id`), its main one. Every thread of a bot that runs turns has a queue
//! task of its own (`Handle`, keyed by thread id; `handle` gives the main one). User messages cancel the running
//! turn and run next; other inputs (routines, task reports, letters from other bots) wait and are batched into
//! one turn. The memory work after turns (update pass, compaction, consolidation) runs one at a time per bot
//! (`Lane`), whichever thread it comes from, since it writes the same memory.
//!
//! A conversation with a channel (`thread::Conversation`, `channel.rs`) has a queue of its own: its messages never
//! cancel the running turn but wait and are batched into the next one (`send_channel_input`), its turns take one
//! of the bot's `CHANNEL_TURNS` slots, and it has no unread count, notification, missed action check or Discord
//! hand-off of the default conversation. A conversation's tools are the bot's, narrowed to its thread's tool list
//! (`tools_for`, design-thread-unification 3.4).
//!
//! Status (of each conversation, `CoreEvent::ThreadStatus`; the default one's is `bots.status`, `app.rs`): `thinking`
//! while a request streams, `working` while tools run, `waiting` while input is queued behind an interrupt or the
//! current turn, `blocked` on error, else `idle`. The end of a turn goes out as `CoreEvent::TurnEnded` (the app marks
//! a reply that ended off screen unread). What the app adds to a turn (the Discord form hint, the missed action check,
//! the idle skill curation) comes through `TurnHooks`, and what the turn runs with through `Setup` (`hooks.rs`).
//!
//! The roster (above `runtime`) and `role_prompt` are the app's; the runtime below names no app module but still
//! keys its queues by bot and reads the bot's row for its threads, tool settings and queued messages (S4 to S8 of
//! design-crate-split 7 move that).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use ioti_router::{Content, Context, Event, Message, StopReason, StreamOptions};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx};
use crate::memory;
use crate::scopes::{ScopeKind, ScopeRef, Section, Use, Visible};
use crate::slots::{Slots, TurnSlot};
use crate::{
    AfterTurn, Core, CoreEvent, TurnSetup, channel, compaction, consolidate, now_ms, persona,
    prefix, recall, roles, skills, thread, tools,
};
use thread::Conversation;

const MAX_STEPS: usize = 100;
/// Skip a prewarm when the cache was touched this recently (Anthropic short TTL is 5 minutes).
const PREWARM_INTERVAL: Duration = Duration::from_secs(240);
/// How often idle bots are checked for a due consolidation.
const IDLE_CHECK: Duration = Duration::from_secs(300);
/// Turns a bot runs at once in its channels (design-multi-speaker 2.3); the default conversation takes none.
const CHANNEL_TURNS: usize = 2;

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
    if let Some(rt) = runtimes().lock().unwrap().get_mut(&core_key(core)) {
        rt.threads.retain(|_, h| {
            if h.bot_id == id {
                h.turn.lock().unwrap().cancel();
            }
            h.bot_id != id
        });
        rt.main.remove(&id);
        rt.lanes.remove(&id);
    }
    crate::tasks::abort_bot(core, id);
    crate::discord::forget_bot(core, id);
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
    start_turns(core);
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

// ---- runtime -------------------------------------------------------------------------------------------

enum Input {
    /// A user message: `origin` is `human` (typed in the app) or `discord` (`discord.rs`).
    User {
        content: Vec<Content>,
        origin: &'static str,
        /// `speakers.id` of who wrote it; `None` is the owner.
        speaker: Option<i64>,
    },
    /// `chain`: how many letters between bots led here without the user in between (0 = not a letter,
    /// `tools::letters`).
    System {
        text: String,
        reply: Option<oneshot::Sender<String>>,
        chain: u32,
    },
    /// Continue a turn interrupted by an app restart.
    Resume,
    /// A message waits in `queued_inputs` (`queue_user_message`): wakes the loop, which takes one per turn. Not
    /// counted in `Handle::pending` (the table is), so a message taken back leaves no stale count.
    Queued,
    /// Run a consolidation pass (idle or on request), then re-render the prefix at the next turn.
    Consolidate(Option<oneshot::Sender<Result<consolidate::Report, String>>>),
    /// Run `TurnHooks::between_turns` for this idle conversation, under the bot's memory work (`Lane::maint`).
    BetweenTurns,
    /// Compact the conversation now (`/compact`); the reply says whether there was anything to compact.
    Compact {
        focus: Option<String>,
        reply: oneshot::Sender<Result<bool, String>>,
    },
}

/// The queue of one conversation: a thread of the bot and the task that runs its turns one at a time.
struct Handle {
    bot_id: i64,
    thread_id: i64,
    /// The bot's default conversation (`Bot.thread_id`): only it takes the messages queued with `queue_user_message`.
    main: bool,
    /// The conversation has a channel: its memory pass never writes USER.md.
    channel: bool,
    /// Shared by all the bot's threads.
    lane: Arc<Lane>,
    tx: mpsc::UnboundedSender<Input>,
    /// Inputs sent but not yet taken into a turn.
    pending: AtomicUsize,
    /// Token of the running (or next) turn.
    turn: Mutex<CancellationToken>,
    busy: AtomicBool,
    last_request: Mutex<Option<Instant>>,
    /// Last status written; the lock orders concurrent updates.
    status: Mutex<String>,
    /// `chain` of the letters that started the current (or last) turn; 0 when a user message or no letter did.
    chain: AtomicU32,
    /// A channel's: the end of the day it was told it is closed for (`Taken::Closed`), so it is told once. Kept in
    /// memory only: after a restart the channel is told once more.
    told_closed: Mutex<i64>,
}

/// What the bot's conversations share: their memory work writes the same memory.
struct Lane {
    /// Held by the update pass, compaction and consolidation so they never overlap, whichever thread runs them.
    maint: tokio::sync::Mutex<()>,
    /// When this process last started a consolidation pass (failed passes leave no log memory).
    last_consolidation: Mutex<Option<i64>>,
    /// The turns of the bot's conversations with a channel, `CHANNEL_TURNS` at a time.
    turns: Arc<Slots>,
}

impl Default for Lane {
    fn default() -> Self {
        Lane {
            maint: Default::default(),
            last_consolidation: Default::default(),
            turns: Slots::new(CHANNEL_TURNS),
        }
    }
}

impl Handle {
    fn new(
        bot_id: i64,
        thread_id: i64,
        main: bool,
        channel: bool,
        lane: Arc<Lane>,
        tx: mpsc::UnboundedSender<Input>,
        status: String,
    ) -> Self {
        Handle {
            bot_id,
            thread_id,
            main,
            channel,
            lane,
            tx,
            pending: AtomicUsize::new(0),
            turn: Mutex::new(CancellationToken::new()),
            busy: AtomicBool::new(false),
            last_request: Mutex::new(None),
            status: Mutex::new(status),
            chain: AtomicU32::new(0),
            told_closed: Mutex::new(0),
        }
    }

    fn send(&self, input: Input) -> anyhow::Result<()> {
        if !matches!(input, Input::Queued) {
            self.pending.fetch_add(1, Ordering::SeqCst);
        }
        self.tx
            .send(input)
            .map_err(|_| anyhow::anyhow!("bot runtime stopped"))
    }

    /// The bot as this conversation sees it: `thread_id` is the queue's thread.
    fn bot(&self, core: &Core) -> anyhow::Result<Bot> {
        Ok(Bot {
            thread_id: self.thread_id,
            ..get(core, self.bot_id)?
        })
    }

    /// The conversation of this queue.
    fn conversation(&self, core: &Core) -> anyhow::Result<Conversation> {
        thread::conversation(core, self.thread_id)?
            .ok_or_else(|| anyhow::anyhow!("thread {} is no conversation", self.thread_id))
    }

    /// Sets `status` when it differs from the current one and `when(current)` holds, and tells it
    /// (`CoreEvent::ThreadStatus`).
    fn set_status_if(&self, core: &Core, status: &str, when: impl FnOnce(&str) -> bool) {
        let mut cur = self.status.lock().unwrap();
        if *cur != status && when(&cur) {
            *cur = status.to_string();
            core.emit(CoreEvent::ThreadStatus {
                thread_id: self.thread_id,
                status: status.into(),
            });
        }
    }

    fn set_status(&self, core: &Core, status: &str) {
        self.set_status_if(core, status, |_| true);
    }
}

struct Runtime {
    core: Weak<Core>,
    /// Keyed by thread id.
    threads: HashMap<i64, Arc<Handle>>,
    /// Each bot's main thread (`Bot.thread_id`, fixed at creation), so `handle` asks the database once.
    main: HashMap<i64, i64>,
    /// Keyed by bot id.
    lanes: HashMap<i64, Arc<Lane>>,
}

/// Keyed by Core address so several Cores (tests) never share queues.
static RUNTIMES: LazyLock<Mutex<HashMap<usize, Runtime>>> = LazyLock::new(Mutex::default);

fn runtimes() -> &'static Mutex<HashMap<usize, Runtime>> {
    &RUNTIMES
}

fn core_key(core: &Core) -> usize {
    core as *const Core as usize
}

/// The Core's runtime, new when the Core is new or a dropped Core's address was reused.
fn runtime<'a>(all: &'a mut HashMap<usize, Runtime>, core: &Arc<Core>) -> &'a mut Runtime {
    let fresh = || Runtime {
        core: Arc::downgrade(core),
        threads: HashMap::new(),
        main: HashMap::new(),
        lanes: HashMap::new(),
    };
    let rt = all.entry(core_key(core)).or_insert_with(fresh);
    if rt.core.upgrade().is_none() {
        *rt = fresh();
    }
    rt
}

/// The bot's main thread; None for an unknown bot.
fn main_thread(core: &Arc<Core>, bot_id: i64) -> Option<i64> {
    let mut all = runtimes().lock().unwrap();
    let rt = runtime(&mut all, core);
    if let Some(t) = rt.main.get(&bot_id) {
        return Some(*t);
    }
    let t = get(core, bot_id).ok()?.thread_id;
    rt.main.insert(bot_id, t);
    Some(t)
}

/// The queue of the bot's main conversation. An unknown bot gets a queue that is not kept and takes no input.
fn handle(core: &Arc<Core>, bot_id: i64) -> Arc<Handle> {
    match main_thread(core, bot_id) {
        Some(thread_id) => thread_handle(core, bot_id, thread_id),
        None => {
            let (tx, _) = mpsc::unbounded_channel();
            Arc::new(Handle::new(
                bot_id,
                0,
                false,
                false,
                Arc::default(),
                tx,
                "idle".into(),
            ))
        }
    }
}

/// The queue of `thread_id`, a thread of the bot, started on first use.
fn thread_handle(core: &Arc<Core>, bot_id: i64, thread_id: i64) -> Arc<Handle> {
    let main = main_thread(core, bot_id) == Some(thread_id);
    let channel = !main
        && thread::conversation(core, thread_id)
            .unwrap_or_else(|e| {
                tracing::warn!("conversation of thread {thread_id}: {e:#}");
                None
            })
            .is_some_and(|c| c.channel.is_some());
    let mut all = runtimes().lock().unwrap();
    let rt = runtime(&mut all, core);
    if let Some(h) = rt.threads.get(&thread_id) {
        return h.clone();
    }
    let lane = rt.lanes.entry(bot_id).or_default().clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let h = Arc::new(Handle::new(
        bot_id,
        thread_id,
        main,
        channel,
        lane,
        tx,
        "idle".into(),
    ));
    rt.threads.insert(thread_id, h.clone());
    core.spawn(queue(Arc::downgrade(core), h.clone(), rx));
    h
}

/// Demotes expired memories, drops usage limit waits whose turn is gone, resumes turns interrupted by the last
/// shutdown and starts the idle check (`queue_idle_consolidations`).
fn start_turns(core: Arc<Core>) {
    let weak = Arc::downgrade(&core);
    core.clone().spawn(async move {
        loop {
            tokio::time::sleep(IDLE_CHECK).await;
            let Some(core) = weak.upgrade() else { break };
            if let Err(e) = queue_idle_consolidations(&core) {
                tracing::warn!("idle consolidation check: {e:#}");
            }
        }
    });
    if let Err(e) = memory::demote_expired(&core) {
        tracing::warn!("demote_expired failed: {e:#}");
    }
    if let Err(e) = crate::limits::prune(&core) {
        tracing::warn!("limit wait prune failed: {e:#}");
    }
    let bots = match list(&core) {
        Ok(b) => b,
        Err(e) => return tracing::error!("bots runtime: {e:#}"),
    };
    let journaled: Vec<i64> = agent::journaled(&core)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for bot in bots {
        let unfinished = thread::load_live(&core, bot.thread_id)
            .map(|(_, m)| needs_model(&m))
            .unwrap_or(false);
        if journaled.contains(&bot.thread_id) || unfinished {
            let _ = handle(&core, bot.id).send(Input::Resume);
        }
        // Messages queued before the restart run after the resumed turn, as they would have.
        if has_queued(&core, bot.id).unwrap_or(false) {
            let _ = handle(&core, bot.id).send(Input::Queued);
        }
        let others = thread::conversations(&core, bot.id).unwrap_or_default();
        for conv in others.iter().filter(|c| !c.default) {
            let unfinished = thread::load_live(&core, conv.thread_id)
                .map(|(_, m)| needs_model(&m))
                .unwrap_or(false);
            if journaled.contains(&conv.thread_id) || unfinished {
                let _ = thread_handle(&core, bot.id, conv.thread_id).send(Input::Resume);
            }
        }
    }
}

/// How a message typed in the app reaches a busy bot (the `bot_send` command): Cmd+Shift+Enter interrupts the
/// running turn (`send_user_message`), Cmd+Enter queues behind it (`queue_user_message`). An idle bot gets either
/// at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    Interrupt,
    Queue,
}

/// Interrupts the running turn (if any); the message runs in the next turn (Cmd+Shift+Enter in the app, Discord,
/// answered forms; `queue_user_message` waits instead). Output arrives as CoreEvents.
pub fn send_user_message(core: &Arc<Core>, bot_id: i64, text: String) -> anyhow::Result<()> {
    send_user_input(core, bot_id, vec![Content::Text { text }], "human")
}

/// `send_user_message` with any content (text and images) and the origin to record (`human` or `discord`).
/// A text that invokes a skill (`/skill:<name>`, `slash.rs`) gets the skill in front of it; an unknown or
/// switched-off skill is an error and nothing is sent.
pub fn send_user_input(
    core: &Arc<Core>,
    bot_id: i64,
    content: Vec<Content>,
    origin: &'static str,
) -> anyhow::Result<()> {
    let bot = get(core, bot_id)?;
    let content =
        crate::slash::expand_content(core, skill_view(bot_id), Some(bot.thread_id), content)
            .map_err(anyhow::Error::msg)?;
    let h = handle(core, bot_id);
    h.turn.lock().unwrap().cancel();
    if h.busy.load(Ordering::SeqCst) {
        h.set_status(core, "waiting");
    }
    h.send(Input::User {
        content,
        origin,
        speaker: None,
    })
}

/// The conversation with a channel on `thread_id`; an error for any other thread.
fn channel_of(core: &Core, thread_id: i64) -> anyhow::Result<Conversation> {
    thread::conversation(core, thread_id)?
        .filter(|c| c.channel.is_some())
        .ok_or_else(|| anyhow::anyhow!("thread {thread_id} has no channel"))
}

/// The queue of a conversation with a channel, started on first use.
fn channel_handle(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<Arc<Handle>> {
    let conv = channel_of(core, thread_id)?;
    Ok(thread_handle(core, conv.bot_id, thread_id))
}

/// What became of a message sent to a channel (`send_channel_input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// It waits for the conversation's next turn.
    Queued,
    /// Its speaker is past their limit (`channel::Over::Speaker`): no turn, and nothing is said.
    Ignored,
    /// The channel or the bot is past the day's limit (`channel::Over::Day`): no turn. `tell` is set the first
    /// time of the day, when the platform says once that the bot cannot talk any more today.
    Closed { tell: bool },
}

/// A message in a channel (design-multi-speaker 3.4) to the conversation on `thread_id`: `content` as the model
/// reads it (each message in its `channel::mark`), `speaker` who wrote it. Unlike `send_user_input` it never
/// cancels the running turn: the message waits, and the messages that came meanwhile go into the next turn
/// together. No skill is expanded (the owner's are, before: `slash::expand_in_channel`). A message past a limit
/// starts nothing (`channel::over`, 5.4).
pub fn send_channel_input(
    core: &Arc<Core>,
    thread_id: i64,
    content: Vec<Content>,
    speaker: Option<i64>,
) -> anyhow::Result<Taken> {
    let conv = channel_of(core, thread_id)?;
    let h = thread_handle(core, conv.bot_id, thread_id);
    match channel::over(core, &conv, speaker, now_ms(), &channel::LIMITS)? {
        None => {}
        Some(channel::Over::Speaker) => return Ok(Taken::Ignored),
        Some(channel::Over::Day { until }) => {
            let mut told = h.told_closed.lock().unwrap();
            let tell = *told != until;
            *told = until;
            return Ok(Taken::Closed { tell });
        }
    }
    h.send(Input::User {
        content,
        origin: "discord",
        speaker,
    })?;
    Ok(Taken::Queued)
}

/// Compacts the conversation on `thread_id` now (`/compact`, `focus`: what the summary should keep; in a
/// channel the owner's, `slash::run_in_channel`). Queued behind the running turn and its memory work.
/// Ok(false): nothing to compact.
pub async fn compact_thread(
    core: &Arc<Core>,
    thread_id: i64,
    focus: Option<String>,
) -> anyhow::Result<bool> {
    let conv = thread::conversation(core, thread_id)?
        .ok_or_else(|| anyhow::anyhow!("thread {thread_id} is no conversation"))?;
    let (tx, rx) = oneshot::channel();
    thread_handle(core, conv.bot_id, thread_id).send(Input::Compact { focus, reply: tx })?;
    rx.await
        .map_err(|_| anyhow::anyhow!("bot runtime stopped"))?
        .map_err(anyhow::Error::msg)
}

/// Stops the running turn of a conversation with a channel (`cancel` for a channel).
pub fn cancel_channel(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<()> {
    channel_handle(core, thread_id)?
        .turn
        .lock()
        .unwrap()
        .cancel();
    Ok(())
}

/// The status of a conversation with a channel (the values of `Bot.status`); `idle` before its first turn.
pub fn channel_status(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<String> {
    Ok(channel_handle(core, thread_id)?
        .status
        .lock()
        .unwrap()
        .clone())
}

/// A message the user queued while the bot was busy (`queue_user_message`), as the app shows it until its turn.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Queued {
    pub id: i64,
    /// As typed.
    pub text: String,
    pub created_at: i64,
}

/// Cmd+Enter in the app (omp's follow-up, beside the interrupt of `send_user_message`): a busy bot is not
/// interrupted; the message waits in `queued_inputs` and starts a turn of its own once the running one ends.
/// Queued messages go one per turn, oldest first (omp's default follow-up mode, `one-at-a-time`), after any
/// message that interrupted meanwhile. An idle bot gets the message at once, as `send_user_message`. The queue
/// survives a restart (`start`). A skill invocation is expanded now, so an unknown skill fails here.
pub fn queue_user_message(core: &Arc<Core>, bot_id: i64, text: String) -> anyhow::Result<()> {
    let bot = get(core, bot_id)?;
    let h = handle(core, bot_id);
    if !h.busy.load(Ordering::SeqCst)
        && h.pending.load(Ordering::SeqCst) == 0
        && !has_queued(core, bot_id)?
    {
        return send_user_message(core, bot_id, text);
    }
    let content = crate::slash::expand_content(
        core,
        skill_view(bot_id),
        Some(bot.thread_id),
        vec![Content::Text { text: text.clone() }],
    )
    .map_err(anyhow::Error::msg)?;
    let content = serde_json::to_string(&content)?;
    core.db.with(|c| {
        c.execute(
            "INSERT INTO queued_inputs(thread_id, text, content, created_at) VALUES ((SELECT thread_id FROM bots WHERE id = ?1), ?2, ?3, ?4)",
            params![bot_id, text, content, now_ms()],
        )?;
        Ok(())
    })?;
    core.emit(CoreEvent::QueueChanged { bot_id });
    // The loop may have looked at the table just before the insert and be waiting for input.
    h.send(Input::Queued)
}

/// The bot's queued messages, oldest first.
pub fn queued(core: &Core, bot_id: i64) -> anyhow::Result<Vec<Queued>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, text, created_at FROM queued_inputs WHERE thread_id = (SELECT thread_id FROM bots WHERE id = ?1) ORDER BY id",
        )?;
        let rows = st.query_map([bot_id], |r| {
            Ok(Queued {
                id: r.get(0)?,
                text: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

fn has_queued(core: &Core, bot_id: i64) -> anyhow::Result<bool> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE thread_id = (SELECT thread_id FROM bots WHERE id = ?1))",
            [bot_id],
            |r| r.get(0),
        )?)
    })
}

/// Takes back queued messages before their turn (omp puts them back in the editor): `id` one of them, `None`
/// all of them. Returns their typed texts, oldest first; a message whose turn already started is not among them.
pub fn unqueue(core: &Core, bot_id: i64, id: Option<i64>) -> anyhow::Result<Vec<String>> {
    let texts = core.db.with(|c| {
        let mut st = c.prepare(
            "DELETE FROM queued_inputs WHERE thread_id = (SELECT thread_id FROM bots WHERE id = ?1) AND (?2 IS NULL OR id = ?2) RETURNING id, text",
        )?;
        let mut rows = st
            .query_map(params![bot_id, id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.sort_by_key(|(id, _)| *id);
        Ok(rows.into_iter().map(|(_, t)| t).collect::<Vec<_>>())
    })?;
    if !texts.is_empty() {
        core.emit(CoreEvent::QueueChanged { bot_id });
    }
    Ok(texts)
}

/// Takes the oldest queued message for its turn. A row that does not decode is dropped (logged).
fn take_queued(core: &Core, bot_id: i64) -> Option<Vec<Content>> {
    let taken = core.db.with(|c| {
        Ok(c.query_row(
            "DELETE FROM queued_inputs WHERE id = (SELECT MIN(id) FROM queued_inputs WHERE thread_id = (SELECT thread_id FROM bots WHERE id = ?1))
             RETURNING content",
            [bot_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?)
    });
    let content = match taken {
        Ok(Some(c)) => c,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("bot {bot_id} queued message: {e:#}");
            return None;
        }
    };
    core.emit(CoreEvent::QueueChanged { bot_id });
    serde_json::from_str(&content)
        .inspect_err(|e| tracing::warn!("bot {bot_id} queued message does not decode: {e}"))
        .ok()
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

/// Queues a non-user input (routine prompt, task report). Pending inputs are batched into one turn.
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
    get(core, bot_id)?;
    handle(core, bot_id).send(Input::System {
        text,
        reply,
        chain: 0,
    })
}

/// Queues a letter from another bot (`tools::letters`) as system input; `chain` counts it.
pub(crate) fn enqueue_letter(
    core: &Arc<Core>,
    bot_id: i64,
    text: String,
    chain: u32,
) -> anyhow::Result<()> {
    get(core, bot_id)?;
    handle(core, bot_id).send(Input::System {
        text,
        reply: None,
        chain,
    })
}

/// The `chain` of the letters that started the bot's current (or last) turn (see `Handle::chain`).
pub(crate) fn turn_chain(core: &Arc<Core>, bot_id: i64) -> u32 {
    handle(core, bot_id).chain.load(Ordering::SeqCst)
}

/// Stops the running turn (UI stop button).
pub fn cancel(core: &Arc<Core>, bot_id: i64) {
    handle(core, bot_id).turn.lock().unwrap().cancel();
}

/// Warms the provider cache for the bot's next request: same prefix, tools and history, `max_tokens` 1.
/// No-op while a turn runs or when the cache was touched within the last 4 minutes.
pub async fn prewarm(core: &Arc<Core>, bot_id: i64) -> anyhow::Result<()> {
    let h = handle(core, bot_id);
    {
        let mut last = h.last_request.lock().unwrap();
        if h.busy.load(Ordering::SeqCst) || last.is_some_and(|t| t.elapsed() < PREWARM_INTERVAL) {
            return Ok(());
        }
        *last = Some(Instant::now());
    }
    let bot = h.bot(core)?;
    let setup = core.turn_setup(h.thread_id)?;
    let model = turn_model(core, &setup)?;
    let (ctx, _) = build_context(core, &bot, &setup, &h.conversation(core)?)?;
    let mut ctx = ctx;
    if !matches!(ctx.messages.last(), Some(Message::User { .. })) {
        ctx.messages.push(Message::User {
            content: vec![Content::Text {
                text: "(cache warm-up, reply with one word)".into(),
            }],
            timestamp: now_ms(),
        });
    }
    // ponytail: no reasoning on the 1-token warm-up (an Anthropic thinking budget must stay below
    // max_tokens). On Anthropic the thinking setting keys the message cache, so with an effort set this
    // warms the system and tools blocks only.
    let opts = StreamOptions {
        max_tokens: Some(1),
        reasoning: None,
        tail_reminder: None,
        ..turn_opts(&setup, h.thread_id)
    };
    let attribution = Attribution {
        thread_kind: "bot".into(),
        scope: Some(crate::bots::scope(bot_id)),
    };
    agent::complete(
        core,
        core.llm.as_ref(),
        Some(bot.thread_id),
        &model,
        &ctx,
        &opts,
        &attribution,
    )
    .await?;
    Ok(())
}

/// The loop of one thread's queue. Messages queued with `queue_user_message` belong to the main conversation.
async fn queue(core: Weak<Core>, h: Arc<Handle>, mut rx: mpsc::UnboundedReceiver<Input>) {
    let bot_id = h.bot_id;
    loop {
        // A queued message waits in the table: take it without waiting for input (`Input::Queued` only wakes).
        let waiting = match core.upgrade() {
            Some(core) => h.main && has_queued(&core, bot_id).unwrap_or(false),
            None => break,
        };
        let mut batch = Vec::new();
        if !waiting {
            match rx.recv().await {
                Some(first) => batch.push(first),
                None => break,
            }
        }
        let Some(core) = core.upgrade() else { break };
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        batch.retain(|i| !matches!(i, Input::Queued));
        h.pending.fetch_sub(batch.len(), Ordering::SeqCst);
        let (jobs, mut batch): (Vec<Input>, Vec<Input>) = batch.into_iter().partition(|i| {
            matches!(
                i,
                Input::Consolidate(_) | Input::Compact { .. } | Input::BetweenTurns
            )
        });
        if !jobs.is_empty() {
            h.busy.store(true, Ordering::SeqCst);
            let mut consolidations = Vec::new();
            for job in jobs {
                match job {
                    Input::Compact { focus, reply } => {
                        let _ = reply.send(compact_between_turns(&core, &h, bot_id, focus).await);
                    }
                    Input::Consolidate(reply) => consolidations.push(reply),
                    Input::BetweenTurns => {
                        let _serial = h.lane.maint.lock().await;
                        core.hooks().between_turns(&core, h.thread_id).await;
                    }
                    _ => {}
                }
            }
            if !consolidations.is_empty() {
                let result = consolidate_between_turns(&core, &h, bot_id).await;
                for reply in consolidations.into_iter().flatten() {
                    let _ = reply.send(result.clone());
                }
            }
            h.busy.store(false, Ordering::SeqCst);
        }
        // One queued message per turn, after any message that interrupted and any interrupted turn to resume.
        // `busy` first, so a message queued meanwhile queues behind it.
        h.busy.store(true, Ordering::SeqCst);
        if !batch
            .iter()
            .any(|i| matches!(i, Input::User { .. } | Input::Resume))
            && h.main
            && let Some(content) = take_queued(&core, bot_id)
        {
            batch.insert(
                0,
                Input::User {
                    content,
                    origin: "human",
                    speaker: None,
                },
            );
        }
        if batch.is_empty() {
            h.busy.store(false, Ordering::SeqCst);
            continue;
        }
        let cancel = CancellationToken::new();
        *h.turn.lock().unwrap() = cancel.clone();
        h.busy.store(true, Ordering::SeqCst);
        if let Err(e) = run_turn(&core, &h, bot_id, batch, cancel).await {
            tracing::error!("bot {bot_id} turn failed: {e:#}");
            h.set_status(&core, "blocked");
            if h.main {
                crate::discord::turn_ended(&core, bot_id, None, &[]);
            }
        }
        *h.last_request.lock().unwrap() = Some(Instant::now());
        h.busy.store(false, Ordering::SeqCst);
    }
}

/// Consolidation queued between turns. The provider cache is cold (idle) or the user asked, so the frozen
/// prefix is dropped and the next turn renders it again from the consolidated memory, in the same epoch.
async fn consolidate_between_turns(
    core: &Arc<Core>,
    h: &Handle,
    bot_id: i64,
) -> Result<consolidate::Report, String> {
    let _serial = h.lane.maint.lock().await;
    let result = run_consolidation(core, &h.lane, h.thread_id)
        .await
        .and_then(|r| {
            let thread_id = get(core, bot_id)?.thread_id;
            core.db.with(|c| {
                c.execute(
                    "DELETE FROM prefix_snapshots WHERE thread_id = ?1",
                    [thread_id],
                )?;
                Ok(())
            })?;
            Ok(r)
        });
    result.map_err(|e| {
        tracing::warn!("bot {bot_id} memory consolidation failed: {e:#}");
        format!("{e:#}")
    })
}

/// `/compact` between turns: the same request as the compaction after a turn (prefix, history, tools and
/// options of the bot's turns, so it reads the conversation from the cache), then consolidation, as after an
/// automatic compaction. Ok(false): the live history has nothing to summarize.
async fn compact_between_turns(
    core: &Arc<Core>,
    h: &Handle,
    bot_id: i64,
    focus: Option<String>,
) -> Result<bool, String> {
    let _serial = h.lane.maint.lock().await;
    let result: anyhow::Result<bool> = async {
        let bot = h.bot(core)?;
        let setup = core.turn_setup(h.thread_id)?;
        let model = turn_model(core, &setup)?;
        let conv = h.conversation(core)?;
        let (ctx, _) = build_context(core, &bot, &setup, &conv)?;
        if !ctx
            .messages
            .iter()
            .any(|m| !thread::visible_text(m).trim().is_empty())
        {
            return Ok(false);
        }
        let attribution = attribution(bot_id, conv.channel.is_some());
        let opts = turn_opts(&setup, h.thread_id);
        compaction::compact(
            core,
            bot.thread_id,
            &model,
            &ctx,
            &opts,
            &attribution,
            focus.as_deref(),
        )
        .await?;
        if let Err(e) = run_consolidation(core, &h.lane, h.thread_id).await {
            tracing::warn!("bot {bot_id} memory consolidation failed: {e:#}");
        }
        Ok(true)
    }
    .await;
    result.map_err(|e| {
        tracing::warn!("bot {bot_id} compaction failed: {e:#}");
        format!("{e:#}")
    })
}

fn turn_opts(setup: &TurnSetup, thread_id: i64) -> StreamOptions {
    StreamOptions {
        session_id: Some(format!("thread-{thread_id}")),
        message_cache: Some(ioti_router::CacheTtl::Short),
        reasoning: setup.effort,
        // SOUL.md again at the end of every request: see `persona::render_soul_reminder`.
        tail_reminder: Some(persona::render_soul_reminder(&persona::read_soul_file(
            &setup.soul,
        ))),
        ..Default::default()
    }
}

/// The model of the turns `setup` is for.
fn turn_model(core: &Core, setup: &TurnSetup) -> anyhow::Result<ioti_router::Model> {
    core.catalog
        .get(&setup.model)
        .ok_or_else(|| anyhow::anyhow!("unknown model `{}`", setup.model))
}

/// The turn of a conversation the tool registry makes the tools for.
fn tool_turn(conv: &Conversation) -> tools::Turn<'_> {
    tools::Turn {
        thread_id: conv.thread_id,
        channel: conv.channel.as_ref(),
        speakers: &[],
    }
}

/// The tools of a conversation (design-crate-split 5.4): those of the tool registry that the tool lists of the
/// scopes its definitions see allow (`tools::lists::allowed`, no speakers: 5.4.3) and the bot's settings allow
/// (`bot_allows`).
fn tools_for(
    core: &Arc<Core>,
    bot: &Bot,
    conv: &Conversation,
) -> anyhow::Result<Vec<Arc<dyn Tool>>> {
    let turn = tool_turn(conv);
    let allowed = tools::lists::allowed(core, &turn)?;
    let mut all = core.tools.for_turn(core, &turn, &allowed);
    let coding = tools::names();
    all.retain(|t| bot_allows(bot, &coding, &t.def().name, conv.channel.is_some()));
    Ok(all)
}

/// The names of the tools the conversation on `thread_id` defines (`tools_for` and the sources' tools), sorted.
pub(crate) async fn conversation_tool_names(
    core: &Arc<Core>,
    thread_id: i64,
) -> anyhow::Result<Vec<String>> {
    let conv = thread::conversation(core, thread_id)?
        .ok_or_else(|| anyhow::anyhow!("thread {thread_id} is no conversation"))?;
    let bot = get(core, conv.bot_id)?;
    let turn = tool_turn(&conv);
    let allowed = tools::lists::allowed(core, &turn)?;
    let mut names: Vec<String> = tools_for(core, &bot, &conv)?
        .iter()
        .chain(&core.tools.from_sources(core, &turn, &allowed).await.0)
        .map(|t| t.def().name)
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Whether the bot's settings let its conversations have tool `name`: a coding tool (`coding`, `tools::names`) only
/// when `Bot.tools` names it (empty: all of them) and they are not for its tasks only. A conversation with a channel
/// has `web_search` and `web_fetch` whatever the settings (design-thread-unification 4.5).
fn bot_allows(bot: &Bot, coding: &[String], name: &str, channel: bool) -> bool {
    !coding.iter().any(|c| c == name)
        || (channel && matches!(name, "web_search" | "web_fetch"))
        || (!bot.tools_tasks_only && (bot.tools.is_empty() || bot.tools.iter().any(|t| t == name)))
}

/// The attribution of a conversation's requests: `channel` for one with a channel.
fn attribution(bot_id: i64, channel: bool) -> Attribution {
    Attribution {
        thread_kind: if channel { "channel" } else { "bot" }.into(),
        scope: Some(crate::bots::scope(bot_id)),
    }
}

/// Frozen prefix + live history of the conversation. Returns the context and the tools it was built with.
fn build_context(
    core: &Arc<Core>,
    bot: &Bot,
    setup: &TurnSetup,
    conv: &Conversation,
) -> anyhow::Result<(Context, Vec<Arc<dyn Tool>>)> {
    let tools = tools_for(core, bot, conv)?;
    let skills = tools.iter().any(|t| t.def().name == "skill");
    let prefix = prefix::for_thread(core, setup, conv, skills)?;
    let (_, messages) = thread::load_live(core, conv.thread_id)?;
    Ok((
        Context {
            system: prefix.blocks,
            messages,
            tools: agent::tool_defs(&tools),
        },
        tools,
    ))
}

/// Whether the history ends where the model must speak next (user input, tool results, unanswered calls).
/// Harness notes at the end do not count: they are context, not something to reply to (`thread::is_note`).
pub(crate) fn needs_model(messages: &[Message]) -> bool {
    match messages.iter().rev().find(|m| !thread::is_note(m)) {
        Some(Message::User { .. } | Message::ToolResult { .. }) => true,
        Some(Message::Assistant {
            content,
            stop_reason,
            ..
        }) => {
            *stop_reason == StopReason::ToolUse
                && content
                    .iter()
                    .any(|c| matches!(c, Content::ToolCall { .. }))
        }
        None => false,
    }
}

/// Ends a new turn's input with the skills notice (`skills::notice`) when the skills changed since the frozen list.
/// A resumed turn (history ending in tool results) gets it at its next head instead. Never fails the turn.
pub(crate) fn tell_skills(
    core: &Core,
    thread_id: i64,
    view: skills::View,
    messages: &mut Vec<Message>,
) {
    if !matches!(
        messages.iter().rev().find(|m| !thread::is_note(m)),
        Some(Message::User { .. })
    ) {
        return;
    }
    let told = skills::notice(core, thread_id, view).and_then(|text| {
        let Some(text) = text else { return Ok(None) };
        let msg = user(text);
        thread::append_input(core, thread_id, &msg, "system")?;
        Ok(Some(msg))
    });
    match told {
        Ok(Some(msg)) => messages.push(msg),
        Ok(None) => {}
        Err(e) => tracing::warn!("skills notice for thread {thread_id}: {e:#}"),
    }
}

/// Mirrors the turn's stream into the status: `thinking` per request, `working` while tools run.
/// Updates stop once the turn is cancelled (an interrupt has already set `waiting`).
fn watch_status(
    core: &Arc<Core>,
    h: &Arc<Handle>,
    cancel: &CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let mut rx = core.events.subscribe();
    let (core, h, cancel, thread) = (core.clone(), h.clone(), cancel.clone(), h.thread_id);
    core.clone().spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(CoreEvent::Stream { thread_id, event }) if thread_id == thread => event,
                // Waiting for a usage limit to reset (`limits.rs`), until the retry goes through.
                Ok(CoreEvent::LimitWait {
                    thread_id, until, ..
                }) if thread_id == thread => {
                    let status = if until.is_some() {
                        "limited"
                    } else {
                        "thinking"
                    };
                    h.set_status_if(&core, status, |_| !cancel.is_cancelled());
                    continue;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let status = match event {
                Event::Start => "thinking",
                Event::Done {
                    message:
                        Message::Assistant {
                            stop_reason: StopReason::ToolUse,
                            ..
                        },
                    ..
                } => "working",
                _ => continue,
            };
            h.set_status_if(&core, status, |_| !cancel.is_cancelled());
        }
    })
}

async fn run_turn(
    core: &Arc<Core>,
    h: &Arc<Handle>,
    bot_id: i64,
    batch: Vec<Input>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let bot = h.bot(core)?;
    let setup = core.turn_setup(h.thread_id)?;
    let conv = h.conversation(core)?;
    let in_channel = conv.channel.is_some();
    let turn = tool_turn(&conv);

    let mut replies = Vec::new();
    let mut system = Vec::new();
    // Before the batch is stored, so the hook sees where the conversation was.
    let origins: Vec<&str> = batch
        .iter()
        .filter_map(|i| match i {
            Input::User { origin, .. } => Some(*origin),
            _ => None,
        })
        .collect();
    let note = core.hooks().before_turn(core, &turn, &origins);
    // A user message ends the chain of letters; otherwise the turn continues the longest one in the batch.
    let (mut by_user, mut chain) = (false, 0);
    // What the user wrote in this batch: the query of the memory recall (`recall.rs`).
    let mut said = Vec::new();
    // In a channel, who already has a speaker card in this epoch (design-multi-speaker 4.5).
    // Who wrote the batch's messages: the speakers whose tool lists the turn's calls meet (design-crate-split 5.4.2).
    let mut speakers: Vec<i64> = Vec::new();
    let mut carded = match in_channel {
        true => recall::card_speakers(&thread::load_live(core, bot.thread_id)?.1),
        false => Default::default(),
    };
    for input in batch {
        match input {
            Input::User {
                content,
                origin,
                speaker,
            } => {
                by_user = true;
                let typed = recall::typed(&content);
                let mut wrote: Vec<i64> = speaker.into_iter().collect();
                if in_channel {
                    for s in channel::speakers_in(&typed) {
                        if !wrote.contains(&s) {
                            wrote.push(s);
                        }
                    }
                    for &s in &wrote {
                        if !speakers.contains(&s) {
                            speakers.push(s);
                        }
                        if !carded.contains(&s)
                            && let Some(card) = recall::speaker_card(core, s)?
                        {
                            thread::append_input(core, bot.thread_id, &card, "note")?;
                            carded.insert(s);
                        }
                    }
                    said.push(channel::unmark(&typed));
                } else {
                    said.push(typed);
                }
                let msg = Message::User {
                    content,
                    timestamp: now_ms(),
                };
                thread::append_input_as(core, bot.thread_id, &msg, origin, speaker)?;
            }
            Input::System {
                text,
                reply,
                chain: c,
            } => {
                system.push(format!("<system-input>\n{}\n</system-input>", text.trim()));
                replies.extend(reply);
                chain = chain.max(c);
            }
            Input::Resume
            | Input::Queued
            | Input::Consolidate(_)
            | Input::Compact { .. }
            | Input::BetweenTurns => {}
        }
    }
    h.chain
        .store(if by_user { 0 } else { chain }, Ordering::SeqCst);
    if let Some(note) = note {
        system.push(format!("<system-input>\n{note}\n</system-input>"));
    }
    if !system.is_empty() {
        thread::append_input(core, bot.thread_id, &user(system.join("\n\n")), "system")?;
    }
    // Inputs are stored first so a misconfigured model never loses them.
    let model = turn_model(core, &setup)?;

    let (mut ctx, mut tools) = build_context(core, &bot, &setup, &conv)?;
    if !needs_model(&ctx.messages) {
        return Ok(());
    }
    // MCP tools (`<server>__<tool>`, the registry's sources) by the same lists (design-thread-unification 3.4.2).
    let allowed = tools::lists::allowed(core, &turn)?;
    let (extra, _) = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        extra = core.tools.from_sources(core, &turn, &allowed) => extra,
    };
    ctx.tools.extend(agent::tool_defs(&extra));
    tools.extend(extra);
    // The speakers' and their roles' lists narrow what runs, not what is defined (design-crate-split 5.4.3).
    if !speakers.is_empty() {
        let runs = tools::lists::allowed(
            core,
            &tools::Turn {
                speakers: &speakers,
                ..tool_turn(&conv)
            },
        )?;
        for t in &mut tools {
            if !runs.permits(&t.def().name) {
                *t = Arc::new(tools::Refused {
                    inner: t.clone(),
                    why: "This tool is not available to the people who wrote this turn's messages.",
                });
            }
        }
    }
    // Only a batch with a message from the user gets a recall, after its inputs (before the skills notice; `recall.rs`).
    if by_user {
        recall::attach(core, bot.thread_id, &said.join("\n"), &mut ctx.messages);
    }
    if tools.iter().any(|t| t.def().name == "skill") {
        tell_skills(core, bot.thread_id, skill_view(bot.id), &mut ctx.messages);
    }
    // The turn = the trailing user inputs plus everything the loop appends.
    let turn_start = ctx
        .messages
        .iter()
        .rposition(|m| !matches!(m, Message::User { .. }))
        .map_or(0, |i| i + 1);
    // A conversation with a channel waits for one of the bot's `CHANNEL_TURNS` slots (design-multi-speaker
    // 2.3); a usage limit wait gives it back meanwhile (`TurnSlot`).
    let slot = if !in_channel {
        None
    } else {
        let turns = h.lane.turns.clone();
        if turns.available() == 0 {
            h.set_status(core, "waiting");
        }
        let Some(held) = turns.acquire(&cancel).await else {
            h.set_status(core, "idle");
            return Ok(());
        };
        let (c, hh, cc) = (core.clone(), h.clone(), cancel.clone());
        let on_queue = move |queued: bool| {
            let status = if queued { "waiting" } else { "thinking" };
            hh.set_status_if(&c, status, |_| !cc.is_cancelled());
        };
        Some(Arc::new(TurnSlot::new(
            turns,
            Some(held),
            Box::new(on_queue),
        )))
    };
    h.set_status(core, "thinking");

    std::fs::create_dir_all(&setup.cwd)?;
    let attribution = attribution(bot_id, in_channel);
    let params = LoopParams {
        llm: core.llm.clone(),
        model: model.clone(),
        tools,
        opts: turn_opts(&setup, h.thread_id),
        max_steps: MAX_STEPS,
        tool_cx: ToolCx {
            thread_id: bot.thread_id,
            cwd: setup.cwd.clone(),
            cancel: cancel.clone(),
            spill_dir: None,
            model: None,
        },
        attribution: attribution.clone(),
        slot,
    };
    let watcher = watch_status(core, h, &cancel);
    let result = async {
        let mut stop = agent::run(core, bot.thread_id, &mut ctx, &params).await?;
        let ended = AfterTurn {
            messages: &ctx.messages,
            turn_start,
            stop,
            by_user,
            model: &model,
            cancel: &cancel,
        };
        if let Some(text) = core.hooks().after_turn(core, &turn, &ended).await
            && !cancel.is_cancelled()
        {
            let reminder = user(text);
            thread::append_input(core, bot.thread_id, &reminder, "system")?;
            ctx.messages.push(reminder);
            stop = agent::run(core, bot.thread_id, &mut ctx, &params).await?;
        }
        if cancel.is_cancelled() {
            stop = StopReason::Aborted;
        }
        anyhow::Ok(stop)
    }
    .await;
    watcher.abort();
    let _ = watcher.await;
    let stop = result?;

    let messages: Vec<Message> = ctx.messages[turn_start.min(ctx.messages.len())..].to_vec();
    let answer = messages
        .iter()
        .rev()
        .find(|m| matches!(m, Message::Assistant { .. }))
        .map(thread::visible_text)
        .unwrap_or_default();
    // A bot that keeps quiet in a channel answers nothing (3.5); the mark stays in the thread.
    let answer = match in_channel && channel::is_no_reply(&answer) {
        true => String::new(),
        false => answer,
    };
    // A routine tells its own result (`routines::fire`).
    let awaited = !replies.is_empty();
    for r in replies {
        let _ = r.send(answer.clone());
    }
    let status = if h.pending.load(Ordering::SeqCst) > 0
        || (h.main && has_queued(core, bot_id).unwrap_or(false))
    {
        "waiting"
    } else if stop == StopReason::Error {
        "blocked"
    } else {
        "idle"
    };
    h.set_status(core, status);
    // Discord follows the default conversation only: a channel's reply is not for the owner (2.3), and its sending
    // comes with Discord's channels.
    if h.main {
        crate::discord::turn_ended(core, bot_id, Some((&answer, stop)), &messages);
    }
    core.emit(CoreEvent::TurnEnded {
        thread_id: h.thread_id,
        answer,
        failed: stop == StopReason::Error,
        aborted: stop == StopReason::Aborted,
        tools_called: tool_calls(&messages),
        awaited,
    });

    let update = matches!(
        stop,
        StopReason::Stop | StopReason::Length | StopReason::ToolUse
    )
    .then_some(messages);
    // A compaction ends the epoch: the next turn must wait for it (and the consolidation after it) so it
    // renders the new prefix from the updated memory. Otherwise the memory work runs in the background.
    let compact = (compaction::estimate(&ctx) > compaction::threshold(&model)).then_some(Compact {
        ctx,
        opts: params.opts,
        attribution,
    });
    let wait = compact.is_some();
    let work = maintain(
        core.clone(),
        h.clone(),
        bot.clone(),
        setup,
        model,
        update,
        compact,
    );
    if wait {
        work.await;
    } else {
        let mut work = Box::pin(work);
        if futures::poll!(work.as_mut()).is_pending() {
            tokio::spawn(work);
        }
    }
    if let Err(e) = memory::demote_expired(core) {
        tracing::warn!("demote_expired failed: {e:#}");
    }
    Ok(())
}

/// The turn's context and its request options: the summary request extends the turn's last request.
struct Compact {
    ctx: Context,
    opts: StreamOptions,
    attribution: Attribution,
}

/// Post-turn memory work, serialized per bot by `Lane::maint` whichever of its threads ran the turn: the update
/// pass of the turn's conversation (and the invalidate_note check), then compaction of the turn's thread, then
/// consolidation when the compaction started a new epoch (before that epoch's prefix is rendered, so the next
/// turn sees the consolidated memory).
async fn maintain(
    core: Arc<Core>,
    h: Arc<Handle>,
    bot: Bot,
    setup: TurnSetup,
    model: ioti_router::Model,
    turn: Option<Vec<Message>>,
    compact: Option<Compact>,
) {
    let _serial = h.lane.maint.lock().await;
    if let Some(turn) = turn {
        // Own prompts (no shared cache), so they run on the cheap role (model and effort). Compaction below
        // stays on the turn's model and request options: it reuses the warm conversation cache.
        let (smol, effort) = roles::model_in(
            &core,
            &setup.roles,
            &setup.model,
            setup.effort,
            roles::SMOL,
            &model,
        );
        // A channel's turn never writes USER.md (design-multi-speaker 4.4).
        let own = h
            .conversation(&core)
            .and_then(|conv| memory::own_scope(&core, &tools::lists::turn_of(&conv)));
        match own {
            Ok(Some(own)) => {
                if let Err(e) =
                    memory::update_pass_in(&core, own, h.channel, &smol, effort, &turn).await
                {
                    tracing::warn!("bot {} memory update failed: {e:#}", bot.id);
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("bot {} memory update: {e:#}", bot.id),
        }
        crate::invalidate::check_logged(&core, h.thread_id, &smol, effort, &turn).await;
    }
    let Some(Compact {
        ctx,
        opts,
        attribution,
    }) = compact
    else {
        return;
    };
    if let Err(e) = compaction::compact(
        &core,
        bot.thread_id,
        &model,
        &ctx,
        &opts,
        &attribution,
        None,
    )
    .await
    {
        return tracing::warn!("bot {} compaction failed: {e:#}", bot.id);
    }
    if let Err(e) = run_consolidation(&core, &h.lane, h.thread_id).await {
        tracing::warn!("bot {} memory consolidation failed: {e:#}", bot.id);
    }
}

/// One consolidation pass; the caller holds `Lane::maint`.
async fn run_consolidation(
    core: &Core,
    lane: &Lane,
    thread_id: i64,
) -> anyhow::Result<consolidate::Report> {
    *lane.last_consolidation.lock().unwrap() = Some(now_ms());
    consolidate::run(core, thread_id, &core.turn_setup(thread_id)?).await
}

/// Consolidates the bot's memory now (the "consolidate now" button). Queued behind the running turn and
/// its memory work; the next turn re-renders the prefix so the result shows at once.
pub async fn consolidate(core: &Arc<Core>, bot_id: i64) -> anyhow::Result<consolidate::Report> {
    get(core, bot_id)?;
    let (tx, rx) = oneshot::channel();
    handle(core, bot_id).send(Input::Consolidate(Some(tx)))?;
    rx.await
        .map_err(|_| anyhow::anyhow!("bot runtime stopped"))?
        .map_err(anyhow::Error::msg)
}

/// Compacts the bot's conversation now (`/compact`, `focus`: what the summary should keep). Queued behind the
/// running turn and its memory work. Ok(false): nothing to compact.
pub async fn compact(core: &Arc<Core>, bot_id: i64, focus: Option<String>) -> anyhow::Result<bool> {
    compact_thread(core, get(core, bot_id)?.thread_id, focus).await
}

/// Queues an idle consolidation for every bot that is due (`consolidate::due`), and `TurnHooks::between_turns` to
/// the default conversation of every bot idle for an hour (`consolidate::IDLE_MS`).
fn queue_idle_consolidations(core: &Arc<Core>) -> anyhow::Result<()> {
    let now = now_ms();
    for bot in list(core)? {
        let h = handle(core, bot.id);
        if h.busy.load(Ordering::SeqCst) || h.pending.load(Ordering::SeqCst) > 0 {
            continue;
        }
        let threads: Vec<i64> = thread::conversations(core, bot.id)?
            .iter()
            .map(|c| c.thread_id)
            .collect();
        let activity = consolidate::last_activity(core, &threads)?;
        if activity.is_none_or(|a| now - a >= consolidate::IDLE_MS) {
            h.send(Input::BetweenTurns)?;
        }
        let last = *h.lane.last_consolidation.lock().unwrap();
        if consolidate::due(core, bot.thread_id, activity, now, last)? {
            // Set now so the next check does not queue it again while it waits.
            *h.lane.last_consolidation.lock().unwrap() = Some(now);
            h.send(Input::Consolidate(None))?;
        }
    }
    Ok(())
}

fn user(text: String) -> Message {
    Message::User {
        content: vec![Content::Text { text }],
        timestamp: now_ms(),
    }
}

/// The names of the tools `messages` call, in order.
fn tool_calls(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::Assistant { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|c| match c {
            Content::ToolCall { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::app::{ACTION_JUDGE_PROMPT, action_check_needed};
    use crate::{Notification, NotificationKind, judge};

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

    #[tokio::test]
    async fn post_turn_memory_work_queues_before_requested_consolidation() {
        let script = ["hello back", r#"{"reconsider":false}"#, NOOP, NOOP].map(ScriptedLlm::text);
        let (core, llm, _dir) = testutil::core(script.into(), 200_000);
        let bot = new_bot(&core);
        memory::add(
            &core,
            scope(bot.id),
            &memory::NewMemory::new("pinned", "Likes tea", "user"),
        )
        .unwrap();
        let h = handle(&core, bot.id);
        let guard = h.lane.maint.lock().await;
        run_turn(
            &core,
            &h,
            bot.id,
            vec![Input::User {
                content: vec![Content::Text {
                    text: "hello".into(),
                }],
                origin: "human",
                speaker: None,
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let mut consolidation = Box::pin(consolidate_between_turns(&core, &h, bot.id));
        assert!(futures::poll!(consolidation.as_mut()).is_pending());
        drop(guard);
        consolidation.await.unwrap();
        let seen = llm.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen[2].system[0].text.starts_with("You maintain"));
        assert!(seen[3].system[0].text.starts_with("You consolidate"));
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
            let h = handle(&core, bot.id);
            let mut events = core.events.subscribe();
            run_turn(
                &core,
                &h,
                bot.id,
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
            &handle(&core, bot.id),
            bot.id,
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
            &handle(&core, bot.id),
            bot.id,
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
            &handle(&core, bot.id),
            bot.id,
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
                &handle(&core, bot.id),
                bot.id,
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
    async fn user_message_interrupts_running_turn() {
        let (core, llm, _dir) =
            testutil::core_hanging((0..3).map(|_| ScriptedLlm::text(NOOP)).collect(), 1);
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();

        send_user_message(&core, bot.id, "first".into()).unwrap();
        eventually(|| get(&core, bot.id).unwrap().status == "thinking").await;
        tokio::time::sleep(Duration::from_millis(200)).await; // the request hangs
        let started = Instant::now();
        send_user_message(&core, bot.id, "second".into()).unwrap();
        eventually(|| live(&core, &bot).len() == 3).await;
        assert!(started.elapsed() < Duration::from_secs(10));

        // The aborted (empty) reply is not replayed.
        let msgs = live(&core, &bot);
        assert_eq!(thread::visible_text(&msgs[0]), "first");
        assert_eq!(thread::visible_text(&msgs[1]), "second");
        assert_eq!(thread::visible_text(&msgs[2]), NOOP);
        // The interrupted turn did not get a memory pass; the second one did (the hung request is unrecorded).
        eventually(|| llm.seen.lock().unwrap().len() == 3).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        assert_eq!(
            statuses(&mut events),
            vec!["thinking", "waiting", "thinking", "idle"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn usage_limit_shows_limited_then_resumes() {
        let (core, _llm, _dir) = testutil::core_limited(
            (0..3).map(|_| ScriptedLlm::text(NOOP)).collect(),
            1,
            Some(crate::now_ms() + 500),
        );
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();
        send_user_message(&core, bot.id, "first".into()).unwrap();
        eventually(|| get(&core, bot.id).unwrap().status == "limited").await;
        eventually(|| live(&core, &bot).len() == 2).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        // No error message in the thread: the refused request was sent again after the reset.
        let msgs = live(&core, &bot);
        assert_eq!(msgs.len(), 2);
        assert_eq!(thread::visible_text(&msgs[1]), NOOP);
        // The retry's `thinking` may land after the turn ended (the watcher stops then).
        let seen = statuses(&mut events);
        let (head, rest) = seen.split_at(2);
        assert_eq!(head, ["thinking", "limited"]);
        let rest: Vec<&String> = rest.iter().filter(|s| *s != "thinking").collect();
        assert_eq!(rest, ["idle"]);
    }

    fn statuses(events: &mut crate::events::Receiver) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let CoreEvent::BotStatus { status, .. } = ev {
                out.push(status);
            }
        }
        out
    }

    fn user_texts(core: &Core, bot: &Bot) -> Vec<String> {
        live(core, bot)
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .map(thread::visible_text)
            .collect()
    }

    fn queued_texts(core: &Core, bot: &Bot) -> Vec<String> {
        queued(core, bot.id)
            .unwrap()
            .into_iter()
            .map(|q| q.text)
            .collect()
    }

    /// Cmd+Enter while a tool runs: the turn goes on to its end, then each queued message gets a turn of its own,
    /// oldest first; until then they are listed.
    #[tokio::test(flavor = "multi_thread")]
    async fn queued_messages_wait_for_the_turn_and_run_one_per_turn() {
        let mut turns = vec![ScriptedLlm::tool_call(
            "c1",
            "bash",
            serde_json::json!({"command": "while [ ! -f go ]; do sleep 0.05; done; echo went"}),
        )];
        turns.extend((0..10).map(|_| ScriptedLlm::text(NOOP)));
        let (core, _llm, _dir) = testutil::core(turns, 200_000);
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();
        send_user_message(&core, bot.id, "first".into()).unwrap();
        eventually(|| get(&core, bot.id).unwrap().status == "working").await;

        queue_user_message(&core, bot.id, "second".into()).unwrap();
        queue_user_message(&core, bot.id, "third".into()).unwrap();
        assert_eq!(queued_texts(&core, &bot), ["second", "third"]);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(get(&core, bot.id).unwrap().status, "working");
        assert_eq!(user_texts(&core, &bot), ["first"]);

        let cwd = core.data_dir.join("bots").join(bot.id.to_string());
        std::fs::write(cwd.join("go"), "").unwrap();
        eventually(|| live(&core, &bot).len() == 8).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        let msgs = live(&core, &bot);
        let Message::ToolResult { content, .. } = &msgs[2] else {
            panic!("{:?}", msgs[2])
        };
        assert!(
            matches!(&content[..], [Content::Text { text }] if text.contains("went")),
            "the tool ran to its end: {content:?}"
        );
        let shown: Vec<String> = msgs.iter().map(thread::visible_text).collect();
        assert_eq!(
            shown[3..],
            [NOOP, "second", NOOP, "third", NOOP].map(String::from)
        );
        assert!(queued_texts(&core, &bot).is_empty());
        let seen = statuses(&mut events);
        let waited = seen.iter().position(|s| s == "waiting").unwrap();
        assert!(
            !seen[..waited].contains(&"idle".to_string()),
            "the queue waited without the bot going idle: {seen:?}"
        );
    }

    /// Idle, Cmd+Enter sends at once; busy, Cmd+Shift+Enter still interrupts, ahead of the queued messages; taking
    /// them back (Stop) leaves the bot idle with nothing more sent.
    #[tokio::test(flavor = "multi_thread")]
    async fn queue_sends_at_once_when_idle_and_an_interrupt_goes_first() {
        let (core, _llm, _dir) =
            testutil::core_hanging((0..12).map(|_| ScriptedLlm::text(NOOP)).collect(), 2);
        let bot = new_bot(&core);
        queue_user_message(&core, bot.id, "first".into()).unwrap();
        assert!(queued_texts(&core, &bot).is_empty());
        eventually(|| get(&core, bot.id).unwrap().status == "thinking").await;
        assert_eq!(user_texts(&core, &bot), ["first"]);

        queue_user_message(&core, bot.id, "later".into()).unwrap();
        send_user_message(&core, bot.id, "now".into()).unwrap();
        // `now` hangs too; the queued message still waits.
        eventually(|| user_texts(&core, &bot) == ["first", "now"]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(queued_texts(&core, &bot), ["later"]);
        cancel(&core, bot.id);
        eventually(|| user_texts(&core, &bot) == ["first", "now", "later"]).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        assert!(queued_texts(&core, &bot).is_empty());

        let (core, _llm, _dir) =
            testutil::core_hanging((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 1);
        let bot = new_bot(&core);
        send_user_message(&core, bot.id, "first".into()).unwrap();
        eventually(|| get(&core, bot.id).unwrap().status == "thinking").await;
        queue_user_message(&core, bot.id, "a".into()).unwrap();
        queue_user_message(&core, bot.id, "b".into()).unwrap();
        let id = queued(&core, bot.id).unwrap()[1].id;
        assert_eq!(unqueue(&core, bot.id, Some(id)).unwrap(), ["b"]);
        assert!(unqueue(&core, bot.id, Some(id)).unwrap().is_empty());
        assert_eq!(unqueue(&core, bot.id, None).unwrap(), ["a"]);
        cancel(&core, bot.id);
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(user_texts(&core, &bot), ["first"]);
        assert_eq!(get(&core, bot.id).unwrap().status, "idle");
    }

    /// A message still in the table at start (the app quit before its turn) is read after the restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_queued_before_a_restart_is_read_after_it() {
        let (core, llm, _dir) =
            testutil::core((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let content = serde_json::to_string(&[Content::Text {
            text: "after restart".into(),
        }])
        .unwrap();
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO queued_inputs(thread_id, text, content, created_at) VALUES ((SELECT thread_id FROM bots WHERE id = ?1), ?2, ?3, 0)",
                    params![bot.id, "after restart", content],
                )?;
                Ok(())
            })
            .unwrap();
        start(core.clone());
        eventually(|| user_texts(&core, &bot) == ["after restart"]).await;
        eventually(|| !llm.seen.lock().unwrap().is_empty()).await;
        assert!(queued_texts(&core, &bot).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn system_inputs_are_batched_into_one_turn() {
        let (core, llm, _dir) =
            testutil::core_hanging((0..3).map(|_| ScriptedLlm::text(NOOP)).collect(), 1);
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();
        enqueue_system_input(&core, bot.id, "report A".into()).unwrap();
        eventually(|| get(&core, bot.id).unwrap().status == "thinking").await;
        enqueue_system_input(&core, bot.id, "report B".into()).unwrap();
        enqueue_system_input(&core, bot.id, "report C".into()).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel(&core, bot.id);
        eventually(|| live(&core, &bot).len() == 3).await;
        let batched = thread::visible_text(&live(&core, &bot)[1]);
        assert!(
            batched.contains("<system-input>\nreport B\n</system-input>")
                && batched.contains("report C"),
            "{batched}"
        );
        eventually(|| llm.seen.lock().unwrap().len() == 2).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        // Queued inputs leave the bot `thinking` until the turn ends, then `waiting` until the batch starts.
        assert_eq!(
            statuses(&mut events),
            vec!["thinking", "waiting", "thinking", "idle"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_resumes_journaled_turn_and_prewarm_reuses_prefix() {
        let (core, llm, _dir) =
            testutil::core((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        // Simulate a crash right after the user message was stored.
        thread::append_message(&core, bot.thread_id, &user("pending".into())).unwrap();
        start(core.clone());
        eventually(|| live(&core, &bot).len() == 2).await;
        eventually(|| llm.seen.lock().unwrap().len() == 2).await; // turn + memory pass
        *handle(&core, bot.id).last_request.lock().unwrap() = None;
        prewarm(&core, bot.id).await.unwrap();
        let seen = llm.seen.lock().unwrap();
        let (turn, warm) = (&seen[0], seen.last().unwrap());
        assert_eq!(turn.system, warm.system);
        assert_eq!(turn.tools, warm.tools);
        assert_eq!(
            live(&core, &bot).len(),
            2,
            "prewarm must not write to the thread"
        );
    }

    /// A skill put down mid-epoch is told once at the next turn's head; the frozen prefix stays as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_added_mid_epoch_is_told_once_without_touching_the_prefix() {
        let (core, llm, _dir) =
            testutil::core((0..9).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let put = |name: &str| {
            let d = skills::shared_dir(&core.data_dir).join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join(skills::SKILL_FILE),
                format!("---\nname: {name}\ndescription: How to {name}\n---\nBody\n"),
            )
            .unwrap();
        };
        put("first");
        let turn = |text: &str, n: usize| {
            send_user_message(&core, bot.id, text.into()).unwrap();
            let llm = llm.clone();
            async move { eventually(|| llm.seen.lock().unwrap().len() == n).await }
        };
        turn("one", 3).await;
        put("second");
        turn("two", 6).await;
        turn("three", 9).await;
        let seen = llm.seen.lock().unwrap();
        let (a, b, c) = (&seen[0], &seen[3], &seen[6]);
        assert_eq!(a.system, b.system);
        assert!(!a.system.iter().any(|s| s.text.contains("How to second")));
        let last = |ctx: &Context| thread::visible_text(ctx.messages.last().unwrap());
        assert_eq!(
            last(b),
            "<system-input>\n[skills] The skills changed since the list in your prompt was written; that list \
             stays as it is until the next compaction. Use this list instead where they differ:\n\
             - new: second: How to second\n</system-input>"
        );
        assert_eq!(last(c), "three");
    }

    /// A file the reply embeds (`![[path]]`) is read by the app and the Discord bridge, never by the model:
    /// the thread keeps the line as written, and no later request (the next turn, its memory pass, a
    /// compaction) carries the file's contents.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_embedded_file_stays_out_of_the_model_context() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "# Notes\n\nSECRET-CONTENTS-4711\n").unwrap();
        let reply = format!("中身です:\n![[{}#L1-L3]]", file.display());
        let mut turns = vec![ScriptedLlm::text(&reply)];
        turns.extend((0..9).map(|_| ScriptedLlm::text(NOOP)));
        let (core, llm, _data) = testutil::core(turns, 200_000);
        let bot = new_bot(&core);
        let prompt = |b: &Bot| prefix::for_bot(&core, b).unwrap().blocks[0].text.clone();
        assert!(prompt(&bot).contains("`![[/absolute/path#L10-L20]]`"));
        send_user_message(&core, bot.id, "notes.md を見せて".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 3).await;
        send_user_message(&core, bot.id, "ありがとう".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 6).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        assert!(compact(&core, bot.id, None).await.unwrap());

        let stored = thread::events(&core, bot.thread_id, None, 100).unwrap();
        let stored = serde_json::to_string(&stored).unwrap();
        assert!(
            stored.contains(&serde_json::to_string(&reply).unwrap()),
            "{stored}"
        );
        assert!(!stored.contains("SECRET-CONTENTS"));
        let seen = llm.seen.lock().unwrap();
        assert!(seen.len() >= 5, "the compaction asked too");
        for ctx in seen.iter() {
            assert!(
                !serde_json::to_string(ctx)
                    .unwrap()
                    .contains("SECRET-CONTENTS")
            );
        }
        let next = serde_json::to_string(&seen[3]).unwrap();
        assert!(next.contains(&serde_json::to_string(&reply).unwrap()));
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

    /// The end of a turn goes out as `CoreEvent::TurnEnded`: its answer, the tools it called, and that someone waited
    /// for it; the app counts it unread without a notification (`app.rs`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_tells_its_end() {
        let mut turns = vec![
            ScriptedLlm::tool_call("c1", "bash", serde_json::json!({"command": "echo hi"})),
            ScriptedLlm::text("done"),
        ];
        turns.extend((0..5).map(|_| ScriptedLlm::text(NOOP)));
        let (core, _llm, _dir) = testutil::core(turns, 200_000);
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();
        let (tx, rx) = oneshot::channel();
        enqueue(&core, bot.id, "go".into(), Some(tx)).unwrap();
        assert_eq!(rx.await.unwrap(), "done");
        let ended = loop {
            if let ev @ CoreEvent::TurnEnded { .. } = events.recv().await.unwrap() {
                break ev;
            }
        };
        let CoreEvent::TurnEnded {
            thread_id,
            answer,
            failed,
            aborted,
            tools_called,
            awaited,
        } = ended
        else {
            unreachable!()
        };
        assert_eq!(thread_id, bot.thread_id);
        assert_eq!(answer, "done");
        assert!(!failed && !aborted && awaited);
        assert_eq!(tools_called, ["bash"]);
        eventually(|| get(&core, bot.id).unwrap().unread == 1).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(ev) = events.try_recv() {
            assert!(!matches!(ev, CoreEvent::Notification(_)), "{ev:?}");
        }
    }

    fn system_input(text: &str) -> Input {
        Input::System {
            text: text.into(),
            reply: None,
            chain: 0,
        }
    }

    fn core_with(llm: Arc<dyn ioti_router::Llm>) -> (Arc<Core>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Arc::new(ioti_router::Catalog::from_models(vec![testutil::model(
            200_000,
        )]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm, catalog).unwrap();
        (core, dir)
    }

    fn texts(core: &Core, thread_id: i64) -> Vec<String> {
        let (_, messages) = thread::load_live(core, thread_id).unwrap();
        messages.iter().map(thread::visible_text).collect()
    }

    /// Two threads of one bot have queues of their own: the second runs a turn while the main one hangs, and
    /// neither takes the other's input. They share the bot's lane; only the main one writes `bots.status`.
    #[tokio::test(flavor = "multi_thread")]
    async fn threads_of_a_bot_run_apart() {
        let llm = Arc::new(testutil::Hanging {
            inner: Arc::new(ScriptedLlm::new(vec![
                ScriptedLlm::text("other reply"),
                ScriptedLlm::text(NOOP),
            ])),
            hang: AtomicUsize::new(1),
        });
        let (core, _dir) = core_with(llm.clone());
        let bot = new_bot(&core);
        let other = testutil::channel(&core, bot.id, "c9").thread_id;

        let main = handle(&core, bot.id);
        main.send(system_input("to main")).unwrap();
        eventually(|| llm.hang.load(Ordering::SeqCst) == 0).await;

        let side = thread_handle(&core, bot.id, other);
        assert!(!Arc::ptr_eq(&main, &side));
        assert!(Arc::ptr_eq(&main.lane, &side.lane));
        assert!(Arc::ptr_eq(&main, &handle(&core, bot.id)));
        assert!(Arc::ptr_eq(&side, &thread_handle(&core, bot.id, other)));
        side.send(system_input("to other")).unwrap();
        eventually(|| texts(&core, other).last().map(String::as_str) == Some("other reply")).await;

        assert!(main.busy.load(Ordering::SeqCst));
        assert_eq!(get(&core, bot.id).unwrap().status, "thinking");
        let main_texts = texts(&core, bot.thread_id);
        assert!(main_texts.iter().any(|t| t.contains("to main")));
        assert!(!main_texts.iter().any(|t| t.contains("to other")));
        assert!(!texts(&core, other).iter().any(|t| t.contains("to main")));

        cancel(&core, bot.id);
        eventually(|| !main.busy.load(Ordering::SeqCst)).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
    }

    /// `ScriptedLlm` that holds each update pass request for a while and records how many were in flight at once.
    struct Gauge {
        inner: Arc<ScriptedLlm>,
        now: Arc<AtomicUsize>,
        max: Arc<AtomicUsize>,
        done: Arc<AtomicUsize>,
    }

    impl ioti_router::Llm for Gauge {
        fn stream(
            &self,
            model: &ioti_router::Model,
            ctx: &Context,
            opts: &StreamOptions,
        ) -> ioti_router::EventStream {
            let events = self.inner.stream(model, ctx, opts);
            let update = ctx
                .system
                .iter()
                .any(|s| s.text.starts_with("You maintain the long-term memory"));
            if !update {
                return events;
            }
            let (now, max, done) = (self.now.clone(), self.max.clone(), self.done.clone());
            Box::pin(futures::StreamExt::flatten(futures::stream::once(
                async move {
                    max.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    now.fetch_sub(1, Ordering::SeqCst);
                    done.fetch_add(1, Ordering::SeqCst);
                    events
                },
            )))
        }
    }

    /// The update passes after turns in two threads of one bot run one after the other (`Lane::maint`).
    #[tokio::test(flavor = "multi_thread")]
    async fn update_passes_of_a_bot_never_overlap() {
        let llm = Arc::new(Gauge {
            inner: Arc::new(ScriptedLlm::new((0..4).map(|_| ScriptedLlm::text(NOOP)))),
            now: Arc::default(),
            max: Arc::default(),
            done: Arc::default(),
        });
        let (core, _dir) = core_with(llm.clone());
        let bot = new_bot(&core);
        let other = testutil::channel(&core, bot.id, "c9").thread_id;

        handle(&core, bot.id).send(system_input("to main")).unwrap();
        thread_handle(&core, bot.id, other)
            .send(system_input("to other"))
            .unwrap();
        eventually(|| llm.done.load(Ordering::SeqCst) == 2).await;
        assert_eq!(llm.max.load(Ordering::SeqCst), 1);
        assert_eq!(llm.inner.seen.lock().unwrap().len(), 4);
    }

    /// The bot's default conversation.
    fn default_conv(core: &Core, bot: &Bot) -> Conversation {
        thread::conversation(core, bot.thread_id).unwrap().unwrap()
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

    /// A turn request of a conversation with a channel (not the update pass after it).
    fn channel_turn(c: &Context) -> bool {
        c.system.iter().any(|s| s.text.contains("# Who is talking"))
    }

    /// `ScriptedLlm`, except that the first `held` requests wait until `open` gets a permit each.
    struct Gate {
        inner: Arc<ScriptedLlm>,
        held: AtomicUsize,
        waiting: AtomicUsize,
        open: Arc<tokio::sync::Semaphore>,
    }

    impl ioti_router::Llm for Gate {
        fn stream(
            &self,
            model: &ioti_router::Model,
            ctx: &Context,
            opts: &StreamOptions,
        ) -> ioti_router::EventStream {
            let held = self
                .held
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if !held {
                return self.inner.stream(model, ctx, opts);
            }
            self.waiting.fetch_add(1, Ordering::SeqCst);
            let (inner, open) = (self.inner.clone(), self.open.clone());
            let (model, ctx, opts) = (model.clone(), ctx.clone(), opts.clone());
            Box::pin(futures::StreamExt::flatten(futures::stream::once(
                async move {
                    open.acquire().await.unwrap().forget();
                    inner.stream(&model, &ctx, &opts)
                },
            )))
        }
    }

    /// A speaker's tool list narrows what their turn runs, not what it defines (design-crate-split 5.4.3): the
    /// definitions stay those of the channel's list, and a call of a tool the speaker may not use is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_speakers_list_refuses_calls_and_keeps_the_definitions() {
        let llm = Arc::new(ScriptedLlm::new(
            [
                ScriptedLlm::tool_call("c1", "memory_search", serde_json::json!({"query": "x"})),
                ScriptedLlm::text("done"),
            ]
            .into_iter()
            .chain((0..4).map(|_| ScriptedLlm::text(NOOP)))
            .collect::<Vec<_>>(),
        ));
        let (core, _dir) = core_with(llm.clone());
        let bot = new_bot(&core);
        let p = channel_conv(&core, &bot, "c1", false);
        tools::lists::set(
            &core,
            crate::scopes::ScopeRef::new(channel::SPEAKER, 7),
            Some(&["web_fetch".into()]),
        )
        .unwrap();
        send_channel_input(&core, p.thread_id, said("look it up"), Some(7)).unwrap();
        let refused = "not available to the people who wrote";
        eventually(|| {
            texts(&core, p.thread_id)
                .iter()
                .any(|t| t.contains(refused))
        })
        .await;
        let first = llm.seen.lock().unwrap()[0].clone();
        let defined: Vec<&str> = first.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(
            defined.contains(&"memory_search") && defined.contains(&"skill"),
            "{defined:?}"
        );
    }

    /// Messages in a channel never cancel the running turn: they wait and go into the next turn together.
    #[tokio::test(flavor = "multi_thread")]
    async fn channel_messages_wait_for_the_turn_and_are_batched() {
        let llm = Arc::new(Gate {
            inner: Arc::new(ScriptedLlm::new((0..6).map(|_| ScriptedLlm::text(NOOP)))),
            held: AtomicUsize::new(1),
            waiting: AtomicUsize::new(0),
            open: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let (core, _dir) = core_with(llm.clone());
        let bot = new_bot(&core);
        let p = channel_conv(&core, &bot, "c1", false);

        send_channel_input(&core, p.thread_id, said("first"), Some(7)).unwrap();
        eventually(|| llm.waiting.load(Ordering::SeqCst) == 1).await;
        send_channel_input(&core, p.thread_id, said("second"), Some(7)).unwrap();
        send_channel_input(&core, p.thread_id, said("third"), None).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(channel_status(&core, p.thread_id).unwrap(), "thinking");
        assert_eq!(texts(&core, p.thread_id).len(), 1);

        llm.open.add_permits(1);
        eventually(|| texts(&core, p.thread_id).len() == 5).await;
        let t = texts(&core, p.thread_id);
        assert!(t[0].contains("first") && t[2].contains("second") && t[3].contains("third"));
        // The first reply was not cut off by the messages after it.
        assert_eq!((t[1].as_str(), t[4].as_str()), (NOOP, NOOP));
        eventually(|| channel_status(&core, p.thread_id).unwrap() == "idle").await;
        let turns: Vec<Context> = llm
            .inner
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| channel_turn(c))
            .cloned()
            .collect();
        assert_eq!(turns.len(), 2);
        let last: Vec<String> = turns[1].messages[2..]
            .iter()
            .map(thread::visible_text)
            .collect();
        assert!(last.len() == 2 && last[0].contains("second") && last[1].contains("third"));
        // The speakers are recorded; the main conversation saw none of it.
        let rows = thread::events(&core, p.thread_id, None, 10).unwrap();
        assert_eq!(rows[0].origin.as_deref(), Some("discord"));
        assert!(texts(&core, bot.thread_id).is_empty());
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
        channel_handle(&core, p.thread_id)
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

    /// A bot runs `CHANNEL_TURNS` channel turns at once; the next waits for a slot. The default conversation takes none.
    #[tokio::test(flavor = "multi_thread")]
    async fn channel_turns_of_a_bot_run_two_at_a_time() {
        let llm = Arc::new(testutil::Hanging {
            inner: Arc::new(ScriptedLlm::new(vec![])),
            hang: AtomicUsize::new(4),
        });
        let (core, _dir) = core_with(llm.clone());
        let bot = new_bot(&core);
        let ps: Vec<Conversation> = ["c1", "c2", "c3"]
            .iter()
            .map(|c| channel_conv(&core, &bot, c, false))
            .collect();
        for p in &ps {
            send_channel_input(&core, p.thread_id, said("hey"), Some(7)).unwrap();
        }
        eventually(|| llm.hang.load(Ordering::SeqCst) == 2).await;
        let statuses = || -> Vec<String> {
            ps.iter()
                .map(|p| channel_status(&core, p.thread_id).unwrap())
                .collect()
        };
        eventually(|| statuses().iter().filter(|s| *s == "waiting").count() == 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(llm.hang.load(Ordering::SeqCst), 2);

        send_user_message(&core, bot.id, "main".into()).unwrap();
        eventually(|| llm.hang.load(Ordering::SeqCst) == 1).await;

        let running = ps
            .iter()
            .find(|p| channel_status(&core, p.thread_id).unwrap() == "thinking")
            .unwrap();
        cancel_channel(&core, running.thread_id).unwrap();
        eventually(|| llm.hang.load(Ordering::SeqCst) == 0).await;
        assert!(!statuses().iter().any(|s| s == "waiting"));

        cancel(&core, bot.id);
        for p in &ps {
            cancel_channel(&core, p.thread_id).unwrap();
        }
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

    /// The default conversation without `bash` in its list (design-thread-unification 3.4.3): the next turn's
    /// request has no `bash`, a new epoch began and the history is still there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_without_bash_takes_it_away_from_the_next_turn() {
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("first"),
                ScriptedLlm::text(r#"{"reconsider":false}"#),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text("second"),
                ScriptedLlm::text(r#"{"reconsider":false}"#),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        // A turn: its request, the missed action check, the update pass.
        let names =
            |c: &Context| -> Vec<String> { c.tools.iter().map(|t| t.name.clone()).collect() };
        send_user_message(&core, bot.id, "hi".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 3).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        let all = names(&llm.seen.lock().unwrap()[0]);
        assert!(all.iter().any(|n| n == "bash"));

        let epoch = thread::epoch(&core, bot.thread_id).unwrap();
        let without: Vec<String> = all.iter().filter(|n| *n != "bash").cloned().collect();
        thread::set_tools(&core, bot.thread_id, Some(&without)).unwrap();
        assert_eq!(thread::epoch(&core, bot.thread_id).unwrap(), epoch + 1);

        send_user_message(&core, bot.id, "again".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 6).await;
        let seen = llm.seen.lock().unwrap();
        let turn = seen
            .iter()
            .rev()
            .find(|c| names(c).iter().any(|n| n == "read"))
            .unwrap();
        let mut got = names(turn);
        got.sort();
        let mut want = without.clone();
        want.sort();
        assert_eq!(got, want);
        let said: Vec<String> = turn.messages.iter().map(thread::visible_text).collect();
        assert!(said.iter().any(|t| t == "hi") && said.iter().any(|t| t == "first"));
    }

    /// The list narrows MCP tools by their `<server>__<tool>` names like any other (design-thread-unification
    /// 3.4.2).
    #[tokio::test]
    async fn the_list_narrows_mcp_tools_by_name() {
        struct Named(&'static str);
        impl Tool for Named {
            fn def(&self) -> ioti_router::ToolDef {
                ioti_router::ToolDef {
                    name: self.0.into(),
                    description: String::new(),
                    parameters: serde_json::json!({}),
                }
            }
            fn call<'a>(
                &'a self,
                _: serde_json::Value,
                _: &'a ToolCx,
            ) -> futures::future::BoxFuture<'a, agent::ToolOutput> {
                Box::pin(async { agent::ToolOutput::error("") })
            }
        }
        struct Gh;
        impl tools::ToolSource for Gh {
            fn tools<'a>(
                &'a self,
                _: &'a Arc<Core>,
                _: &'a tools::Turn<'a>,
            ) -> futures::future::BoxFuture<'a, tools::Sourced> {
                Box::pin(async {
                    let tools: Vec<Arc<dyn Tool>> =
                        vec![Arc::new(Named("gh__issues")), Arc::new(Named("gh__push"))];
                    (tools, Some("gh".into()))
                })
            }
        }
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        core.tools.register_source(Arc::new(Gh));
        let turn = tools::Turn {
            thread_id: 1,
            channel: None,
            speakers: &[],
        };
        let sourced = async |list: Option<Vec<&str>>| {
            let list =
                tools::lists::Allowed(list.map(|l| l.into_iter().map(String::from).collect()));
            let (tools, texts) = core.tools.from_sources(&core, &turn, &list).await;
            (
                tools.iter().map(|t| t.def().name).collect::<Vec<_>>(),
                texts,
            )
        };
        assert_eq!(
            sourced(Some(vec!["gh__issues", "skill"])).await,
            (vec!["gh__issues".to_string()], vec!["gh".to_string()])
        );
        assert_eq!(sourced(None).await.0, ["gh__issues", "gh__push"]);
        // A list naming registered tools only asks no source.
        assert_eq!(sourced(Some(vec!["skill"])).await, (vec![], vec![]));
    }

    /// In a channel `web_fetch` refuses internal addresses whatever the list (design-thread-unification 3.4.6),
    /// in the default conversation it does not.
    #[tokio::test]
    async fn a_channels_web_fetch_reads_public_addresses_only() {
        let (core, _llm, dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        let fetch = |conv: &Conversation| {
            tools_for(&core, &bot, conv)
                .unwrap()
                .into_iter()
                .find(|t| t.def().name == "web_fetch")
                .unwrap()
        };
        let cx = ToolCx {
            thread_id: 0,
            cwd: dir.path().to_path_buf(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
        };
        let url = serde_json::json!({"url": "http://127.0.0.1:9/"});
        for full in [false, true] {
            let out = fetch(&channel_conv(&core, &bot, &format!("c{full}"), full))
                .call(url.clone(), &cx)
                .await;
            let text = format!("{:?}", out.content);
            assert!(out.is_error && text.contains("refused"), "{text}");
        }
        let out = fetch(&default_conv(&core, &bot)).call(url, &cx).await;
        assert!(!format!("{:?}", out.content).contains("refused"));
    }

    /// A speaker past the hour's messages starts no turn and is not answered; another speaker still is. A bot past
    /// the day's cost of its channels closes them, saying so once (design-multi-speaker 5.4).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_speaker_past_the_limit_starts_no_turn() {
        let (core, llm, _dir) = testutil::core(
            vec![ScriptedLlm::text("hi arx"), ScriptedLlm::text(NOOP)],
            200_000,
        );
        let bot = new_bot(&core);
        let p = channel_conv(&core, &bot, "c1", false);
        let other = channel_conv(&core, &bot, "c2", false);
        // The speaker's messages of the last hour, in another channel of the bot.
        for _ in 0..channel::LIMITS.speaker_per_hour {
            thread::append_input_as(
                &core,
                other.thread_id,
                &user("spam".into()),
                "discord",
                Some(7),
            )
            .unwrap();
        }
        assert_eq!(
            send_channel_input(&core, p.thread_id, said("one more"), Some(7)).unwrap(),
            Taken::Ignored
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(llm.seen.lock().unwrap().is_empty(), "no turn started");
        assert!(texts(&core, p.thread_id).is_empty());
        assert_eq!(channel_status(&core, p.thread_id).unwrap(), "idle");

        let someone_else = vec![Content::Text {
            text: channel::mark("mei", 8, crate::now_ms(), true, "hello"),
        }];
        assert_eq!(
            send_channel_input(&core, p.thread_id, someone_else, Some(8)).unwrap(),
            Taken::Queued
        );
        // The turn and its update pass.
        eventually(|| llm.seen.lock().unwrap().len() == 2).await;
        eventually(|| channel_status(&core, p.thread_id).unwrap() == "idle").await;
        assert_eq!(texts(&core, p.thread_id).len(), 2);

        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO requests(ts, thread_id, thread_kind, scope_kind, scope_id, provider, model, api, stop_reason, duration_ms,
                       input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                       cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                     VALUES (?1, ?2, 'channel', 'bot', ?3, 'p', 'm', 'x', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, ?4, 0, 0)",
                    params![crate::now_ms(), other.thread_id, bot.id, channel::LIMITS.bot_cost_per_day],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            send_channel_input(&core, p.thread_id, said("hey"), Some(9)).unwrap(),
            Taken::Closed { tell: true }
        );
        assert_eq!(
            send_channel_input(&core, p.thread_id, said("hey?"), Some(9)).unwrap(),
            Taken::Closed { tell: false },
            "told once"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(llm.seen.lock().unwrap().len(), 2);
        assert_eq!(texts(&core, p.thread_id).len(), 2);
    }

    fn speakers(core: &Core) {
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO speakers(id, platform, external_id, name, created_at, last_seen_at)
                     VALUES (7, 'discord', '70', 'arx', 0, 0), (9, 'discord', '90', 'mio', 0, 0);",
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn memory_texts(core: &Core, scope: memory::Scope) -> Vec<String> {
        memory::list(core, scope, None)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect()
    }

    /// A channel's memory tools write the global memory and what the bot keeps about a speaker (design-multi-speaker
    /// 4.1); a scope that names no known speaker is refused. The tools are described for a channel; the main ones
    /// stay as they were.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_writes_global_and_speaker_memory() {
        let add =
            |id: &str, args: serde_json::Value| ScriptedLlm::tool_call(id, "memory_add", args);
        let (core, llm, _dir) = testutil::core(
            vec![
                add(
                    "a1",
                    serde_json::json!({ "text": "the server meets on Fridays" }),
                ),
                add(
                    "a2",
                    serde_json::json!({ "text": "call them arx-chan", "scope": {"kind": "speaker", "id": 7}, "visibility": "pinned" }),
                ),
                add(
                    "a3",
                    serde_json::json!({ "text": "mio is away", "scope": {"kind": "speaker", "id": 9} }),
                ),
                add(
                    "a4",
                    serde_json::json!({ "text": "nobody", "scope": {"kind": "speaker", "id": 42} }),
                ),
                add(
                    "a5",
                    serde_json::json!({ "text": "general is for dreams", "scope": {"kind": "place"} }),
                ),
                ScriptedLlm::text("noted"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        speakers(&core);
        let p = channel_conv(&core, &bot, "c1", false);
        send_channel_input(&core, p.thread_id, said("remember all of this"), Some(7)).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 7).await;
        eventually(|| channel_status(&core, p.thread_id).unwrap() == "idle").await;

        assert_eq!(
            memory_texts(&core, crate::bots::scope(bot.id)),
            ["the server meets on Fridays"]
        );
        let about = crate::channel::speaker_scope;
        assert_eq!(memory_texts(&core, about(7)), ["call them arx-chan"]);
        assert_eq!(memory_texts(&core, about(9)), ["mio is away"]);
        let t = texts(&core, p.thread_id);
        assert_eq!(
            t.iter()
                .filter(|t| t.contains("Unknown scope kind `place`")
                    || t.contains("You cannot store memories in speaker 42"))
                .count(),
            2,
            "{t:?}"
        );

        // The channel's memory_add offers the speakers; the main conversation's does not.
        let def = |tools: Vec<Arc<dyn Tool>>| {
            tools
                .into_iter()
                .map(|t| t.def())
                .find(|d| d.name == "memory_add")
                .unwrap()
                .parameters
        };
        let kinds = |def: &serde_json::Value| {
            def["properties"]["scope"]["properties"]["kind"]["enum"].clone()
        };
        let here = def(tools_for(&core, &bot, &p).unwrap());
        assert_eq!(kinds(&here), serde_json::json!(["bot", "all", "speaker"]));
        let main = def(tools_for(&core, &bot, &default_conv(&core, &bot)).unwrap());
        assert_eq!(kinds(&main), serde_json::json!(["bot", "all"]));
        assert_eq!(main, def(testutil::tools(&core, bot.id)));
    }

    /// The first message of a speaker in an epoch comes after their card (design-multi-speaker 4.5): what the bot
    /// keeps about them, as a harness note. One card per speaker and epoch; none for whom it keeps nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_speaker_card_comes_before_their_first_message_of_the_epoch() {
        let (core, llm, _dir) = testutil::core(
            (0..3)
                .flat_map(|_| [ScriptedLlm::text("hi"), ScriptedLlm::text(NOOP)])
                .collect(),
            200_000,
        );
        let bot = new_bot(&core);
        speakers(&core);
        let p = channel_conv(&core, &bot, "c1", false);
        let about = crate::channel::speaker_scope(7);
        memory::add(
            &core,
            about,
            &memory::NewMemory::new("pinned", "call them arx-chan", "user"),
        )
        .unwrap();
        let mio = |text: &str| -> Vec<Content> {
            vec![Content::Text {
                text: channel::mark("mio", 9, crate::now_ms(), true, text),
            }]
        };
        for (i, (content, speaker)) in [(said("first"), 7), (mio("hello"), 9), (said("second"), 7)]
            .into_iter()
            .enumerate()
        {
            send_channel_input(&core, p.thread_id, content, Some(speaker)).unwrap();
            eventually(|| llm.seen.lock().unwrap().len() == 2 * (i + 1)).await;
            eventually(|| channel_status(&core, p.thread_id).unwrap() == "idle").await;
        }
        let t = texts(&core, p.thread_id);
        assert_eq!(t.len(), 7, "{t:?}");
        assert!(
            t[0].starts_with("<harness-note kind=\"speaker\" speaker=\"s7\">")
                && t[0].contains("about s7 (arx)")
                && t[0].contains("call them arx-chan"),
            "{t:?}"
        );
        assert!(t[1].contains("first") && t[3].contains("hello") && t[5].contains("second"));
        // The card went into the turn's request, before the message.
        let first = llm.seen.lock().unwrap()[0].clone();
        assert!(thread::visible_text(&first.messages[0]).contains("call them arx-chan"));
    }
}

/// Design-thread-unification 4.4: the prefix and tools of a default conversation, and of a channel with the
/// Discord default list, are what they were before U1 (`testdata/u1_golden.json`, written by `prefix::for_bot`,
/// `prefix::for_place` and `tools_for` of ac5d5c5, the data directory as `<data>`; tools as their names and
/// `prefix::tools_hash`). The skill there is the bot's own, so the end of `own_only` changes nothing.
#[cfg(test)]
mod u1_golden {
    use super::*;
    use crate::agent::testutil;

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
            let main = thread::conversation(&core, bot.thread_id).unwrap().unwrap();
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
    use crate::agent::testutil;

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
            let main = thread::conversation(&core, bot.thread_id).unwrap().unwrap();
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
            let main = thread::conversation(&core, bot.thread_id).unwrap().unwrap();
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
