//! OWNER: Core. The turns of the conversations (design-crate-split 5.6): every thread the host runs turns in has a queue task of
//! its own (`Handle`, keyed by thread id). A user message cancels the running turn and runs next; other inputs
//! (routines, task reports, letters from other bots) wait and are batched into one turn; a message queued with
//! `queue_user_message` waits for the running turn and gets one of its own. The memory work after turns (update
//! pass, compaction, consolidation) runs one at a time for the conversations with the same own memory
//! (`memory::own_scope`, the bot's in the ioti app; `Lane`), whichever of them it comes from, since it writes the
//! same memory.
//!
//! A conversation with a channel (`thread::channel`, `channel.rs`): its messages never cancel the running turn but
//! wait and are batched into the next one (`send_channel_input`), its turns take one of the `CHANNEL_TURNS` slots of
//! the Core (design-crate-split 5.6.4), and a channel's turn never writes USER.md. A conversation's tools are those
//! of the tool registry its tool lists allow (`tools::lists`), less those its setup takes away (`TurnSetup::without`).
//!
//! Status (`CoreEvent::ThreadStatus`): `thinking` while a request streams, `working` while tools run, `waiting` while
//! input is queued behind an interrupt or the current turn, `limited` while a usage limit waits, `blocked` on error,
//! else `idle`. The end of a turn goes out as `CoreEvent::TurnEnded`. What the host adds to a turn comes through
//! `TurnHooks`, and what the turn runs with through `Setup` (`hooks.rs`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use ioti_router::{Content, Context, Event, Message, StopReason, StreamOptions};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx};
use crate::memory;
use crate::scopes::ScopeRef;
use crate::slots::{Slots, TurnSlot};
use crate::thread::Channel;
use crate::{
    AfterTurn, Core, CoreEvent, TurnSetup, channel, compaction, consolidate, now_ms, persona,
    prefix, recall, roles, skills, thread, tools,
};

const MAX_STEPS: usize = 100;
/// Skip a prewarm when the cache was touched this recently (Anthropic short TTL is 5 minutes).
const PREWARM_INTERVAL: Duration = Duration::from_secs(240);
/// How often idle conversations are checked for a due consolidation.
const IDLE_CHECK: Duration = Duration::from_secs(300);
/// Turns the Core runs at once in conversations with a channel (design-multi-speaker 2.3, design-crate-split 5.6.4).
const CHANNEL_TURNS: usize = 2;

pub enum Input {
    /// A user message: `origin` is `human` (typed in the app) or `discord`.
    User {
        content: Vec<Content>,
        origin: &'static str,
        /// The number of who wrote it (the entrance's, `events.speaker_id`); `None` is the owner.
        speaker: Option<i64>,
    },
    /// `chain`: how many inputs led here, one starting the next, without a user message in between (the ioti app's
    /// letters between bots, `tools::letters`; 0 = none).
    System {
        text: String,
        reply: Option<oneshot::Sender<String>>,
        chain: u32,
    },
    /// Continue a turn interrupted by a restart.
    Resume,
    /// A message waits in `queued_inputs` (`queue_user_message`): wakes the loop, which takes one per turn. Not
    /// counted in `Handle::pending` (the table is), so a message taken back leaves no stale count.
    Queued,
    /// Run a consolidation pass (idle or on request), then re-render the prefixes at the next turns.
    Consolidate(Option<oneshot::Sender<Result<consolidate::Report, String>>>),
    /// Run `TurnHooks::between_turns` for this idle conversation, under its memory work (`Lane::maint`).
    BetweenTurns,
    /// Compact the conversation now (`/compact`); the reply says whether there was anything to compact.
    Compact {
        focus: Option<String>,
        reply: oneshot::Sender<Result<bool, String>>,
    },
}

/// The queue of one conversation and the task that runs its turns one at a time.
pub struct Handle {
    thread_id: i64,
    /// The conversation has a channel: its memory pass never writes USER.md.
    channel: bool,
    /// Shared by the conversations with the same own memory.
    lane: Arc<Lane>,
    /// The Core's slots for the turns of conversations with a channel.
    channel_turns: Arc<Slots>,
    tx: mpsc::UnboundedSender<Input>,
    /// Inputs sent but not yet taken into a turn.
    pending: AtomicUsize,
    /// Token of the running (or next) turn.
    turn: Mutex<CancellationToken>,
    busy: AtomicBool,
    last_request: Mutex<Option<Instant>>,
    /// Last status written; the lock orders concurrent updates.
    status: Mutex<String>,
    /// `chain` of the inputs that started the current (or last) turn; 0 when a user message or none did.
    chain: AtomicU32,
}

/// What the conversations with the same own memory share: their memory work writes it.
#[derive(Default)]
struct Lane {
    /// Held by the update pass, compaction and consolidation so they never overlap, whichever thread runs them.
    maint: tokio::sync::Mutex<()>,
    /// When this process last started a consolidation pass (failed passes leave no log memory).
    last_consolidation: Mutex<Option<i64>>,
    /// Its conversations, in the order they were first used.
    threads: Mutex<Vec<i64>>,
}

impl Handle {
    pub fn send(&self, input: Input) -> anyhow::Result<()> {
        if !matches!(input, Input::Queued) {
            self.pending.fetch_add(1, Ordering::SeqCst);
        }
        self.tx
            .send(input)
            .map_err(|_| anyhow::anyhow!("turn runtime stopped"))
    }

    /// Sets `status` when it differs from the current one and `when(current)` holds, and tells it
    /// (`CoreEvent::ThreadStatus`).
    fn set_status_if(&self, core: &Core, status: &str, when: impl FnOnce(&str) -> bool) {
        {
            let mut cur = self.status.lock().unwrap();
            if *cur == status || !when(&cur) {
                return;
            }
            *cur = status.to_string();
            core.emit(CoreEvent::ThreadStatus {
                thread_id: self.thread_id,
                status: status.into(),
            });
        }
        crate::platform::status_changed(core, self.thread_id, status);
    }

    fn set_status(&self, core: &Core, status: &str) {
        self.set_status_if(core, status, |_| true);
    }
}

struct Runtime {
    core: Weak<Core>,
    /// Keyed by thread id.
    threads: HashMap<i64, Arc<Handle>>,
    /// Keyed by the own memory of their conversations.
    lanes: HashMap<ScopeRef, Arc<Lane>>,
    channel_turns: Arc<Slots>,
}

/// Keyed by Core address so several Cores (tests) never share queues.
static RUNTIMES: LazyLock<Mutex<HashMap<usize, Runtime>>> = LazyLock::new(Mutex::default);

fn core_key(core: &Core) -> usize {
    core as *const Core as usize
}

/// The Core's runtime, new when the Core is new or a dropped Core's address was reused.
fn runtime<'a>(all: &'a mut HashMap<usize, Runtime>, core: &Arc<Core>) -> &'a mut Runtime {
    let fresh = || Runtime {
        core: Arc::downgrade(core),
        threads: HashMap::new(),
        lanes: HashMap::new(),
        channel_turns: Slots::new(CHANNEL_TURNS),
    };
    let rt = all.entry(core_key(core)).or_insert_with(fresh);
    if rt.core.upgrade().is_none() {
        *rt = fresh();
    }
    rt
}

/// The turn of the conversation on `thread_id` its memory and its tool definitions are seen in (no speakers).
pub fn turn_of(thread_id: i64, channel: Option<&Channel>) -> tools::Turn<'_> {
    tools::Turn {
        thread_id,
        channel,
        speakers: &[],
    }
}

/// The queue of the conversation on `thread_id`, started on first use; an error for no thread.
pub fn handle(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<Arc<Handle>> {
    if let Some(h) = runtime(&mut RUNTIMES.lock().unwrap(), core)
        .threads
        .get(&thread_id)
    {
        return Ok(h.clone());
    }
    let channel = thread::channel(core, thread_id)?.is_some();
    // A conversation that sees no memory of its own has a lane of its own.
    let own = memory::own_scope(core, &turn_of(thread_id, None))?
        .unwrap_or(ScopeRef::new(crate::scopes::THREAD, thread_id));
    let mut all = RUNTIMES.lock().unwrap();
    let rt = runtime(&mut all, core);
    if let Some(h) = rt.threads.get(&thread_id) {
        return Ok(h.clone());
    }
    let lane = rt.lanes.entry(own).or_default().clone();
    lane.threads.lock().unwrap().push(thread_id);
    let (tx, rx) = mpsc::unbounded_channel();
    let h = Arc::new(Handle {
        thread_id,
        channel,
        lane,
        channel_turns: rt.channel_turns.clone(),
        tx,
        pending: AtomicUsize::new(0),
        turn: Mutex::new(CancellationToken::new()),
        busy: AtomicBool::new(false),
        last_request: Mutex::new(None),
        status: Mutex::new("idle".into()),
        chain: AtomicU32::new(0),
    });
    rt.threads.insert(thread_id, h.clone());
    core.spawn(queue(Arc::downgrade(core), h.clone(), rx));
    Ok(h)
}

/// Stops the conversations on `threads` (their thread goes): their running turns are cancelled and their queues
/// dropped.
pub fn drop_threads(core: &Core, threads: &[i64]) {
    if let Some(rt) = RUNTIMES.lock().unwrap().get_mut(&core_key(core)) {
        rt.threads.retain(|id, h| {
            let gone = threads.contains(id);
            if gone {
                h.turn.lock().unwrap().cancel();
            }
            !gone
        });
        for lane in rt.lanes.values() {
            lane.threads
                .lock()
                .unwrap()
                .retain(|t| !threads.contains(t));
        }
        rt.lanes
            .retain(|_, lane| !lane.threads.lock().unwrap().is_empty());
    }
}

/// Demotes expired memories, drops usage limit waits whose turn is gone, resumes the turns of the host's
/// conversations (`Setup::conversations`) interrupted by the last shutdown, gives them the messages queued before it,
/// and starts the idle check (`queue_idle_consolidations`).
pub fn start(core: Arc<Core>) {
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
    let threads = match core.conversations() {
        Ok(t) => t,
        Err(e) => return tracing::error!("turn runtime: {e:#}"),
    };
    let journaled: Vec<i64> = agent::journaled(&core)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for thread_id in threads {
        let unfinished = thread::load_live(&core, thread_id)
            .map(|(_, m)| needs_model(&m))
            .unwrap_or(false);
        let queued = has_queued(&core, thread_id).unwrap_or(false);
        if !(journaled.contains(&thread_id) || unfinished || queued) {
            continue;
        }
        let Ok(h) = handle(&core, thread_id) else {
            continue;
        };
        if journaled.contains(&thread_id) || unfinished {
            let _ = h.send(Input::Resume);
        }
        // Messages queued before the restart run after the resumed turn, as they would have.
        if queued {
            let _ = h.send(Input::Queued);
        }
    }
}

/// Interrupts the running turn (if any) of the conversation on `thread_id`; `content` (text and images, from
/// `origin`: `human` or `discord`) runs in the next turn. A text that invokes a skill (`/skill:<name>`, `slash.rs`)
/// gets the skill in front of it; an unknown or switched-off skill is an error and nothing is sent. Output arrives as
/// CoreEvents.
pub fn send_user_input(
    core: &Arc<Core>,
    thread_id: i64,
    content: Vec<Content>,
    origin: &'static str,
) -> anyhow::Result<()> {
    let h = handle(core, thread_id)?;
    let content = expand(core, thread_id, content)?;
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

/// `content` with the skill a text invokes put in front of it, by the skills the conversation sees.
fn expand(core: &Core, thread_id: i64, content: Vec<Content>) -> anyhow::Result<Vec<Content>> {
    let view = skills::View::of_turn(core, &turn_of(thread_id, None))?;
    crate::slash::expand_content(core, view, Some(thread_id), content).map_err(anyhow::Error::msg)
}

/// The conversation with a channel on `thread_id`; an error for any other thread.
fn channel_of(core: &Core, thread_id: i64) -> anyhow::Result<Channel> {
    thread::channel(core, thread_id)?
        .ok_or_else(|| anyhow::anyhow!("thread {thread_id} has no channel"))
}

/// What became of a message sent to a channel (`send_channel_input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// It waits for the conversation's next turn.
    Queued,
}

/// A message in a channel to the conversation on `thread_id`.
pub fn send_channel_input(
    core: &Arc<Core>,
    thread_id: i64,
    content: Vec<Content>,
    speaker: Option<i64>,
) -> anyhow::Result<Taken> {
    let origin = crate::scopes::intern(&channel_of(core, thread_id)?.platform);
    let h = handle(core, thread_id)?;
    h.send(Input::User {
        content,
        origin,
        speaker,
    })?;
    Ok(Taken::Queued)
}

/// Compacts the conversation on `thread_id` now (`/compact`, `focus`: what the summary should keep). Queued behind
/// the running turn and its memory work. Ok(false): nothing to compact.
pub async fn compact(
    core: &Arc<Core>,
    thread_id: i64,
    focus: Option<String>,
) -> anyhow::Result<bool> {
    let (tx, rx) = oneshot::channel();
    handle(core, thread_id)?.send(Input::Compact { focus, reply: tx })?;
    rx.await
        .map_err(|_| anyhow::anyhow!("turn runtime stopped"))?
        .map_err(anyhow::Error::msg)
}

/// Consolidates the memory of the conversation on `thread_id` now (the "consolidate now" button, `/memory sync`).
/// Queued behind the running turn and its memory work; the next turns of the conversations sharing the memory
/// re-render their prefixes, so the result shows at once.
pub async fn consolidate(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<consolidate::Report> {
    let (tx, rx) = oneshot::channel();
    handle(core, thread_id)?.send(Input::Consolidate(Some(tx)))?;
    rx.await
        .map_err(|_| anyhow::anyhow!("turn runtime stopped"))?
        .map_err(anyhow::Error::msg)
}

/// Stops the running turn of the conversation on `thread_id` (UI stop button).
pub fn cancel(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<()> {
    handle(core, thread_id)?.turn.lock().unwrap().cancel();
    Ok(())
}

/// The status of the conversation on `thread_id` (see the module); `idle` before its first turn.
pub fn status(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<String> {
    Ok(handle(core, thread_id)?.status.lock().unwrap().clone())
}

/// Queues a non-user input (routine prompt, task report, `chain`: see `Input::System`); `reply` receives the
/// turn's final assistant text. Pending inputs are batched into one turn.
pub fn enqueue(
    core: &Arc<Core>,
    thread_id: i64,
    text: String,
    reply: Option<oneshot::Sender<String>>,
    chain: u32,
) -> anyhow::Result<()> {
    handle(core, thread_id)?.send(Input::System { text, reply, chain })
}

/// The `chain` of the inputs that started the current (or last) turn of the conversation on `thread_id`.
pub fn chain(core: &Arc<Core>, thread_id: i64) -> u32 {
    handle(core, thread_id).map_or(0, |h| h.chain.load(Ordering::SeqCst))
}

/// A message queued while the conversation was busy (`queue_user_message`), as the app shows it until its turn.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Queued {
    pub id: i64,
    /// As typed.
    pub text: String,
    pub created_at: i64,
}

/// Cmd+Enter in the app (omp's follow-up, beside the interrupt of `send_user_input`): a busy conversation is not
/// interrupted; the message waits in `queued_inputs` and starts a turn of its own once the running one ends.
/// Queued messages go one per turn, oldest first (omp's default follow-up mode, `one-at-a-time`), after any
/// message that interrupted meanwhile. An idle conversation gets the message at once, as `send_user_input`. The queue
/// survives a restart (`start`). A skill invocation is expanded now, so an unknown skill fails here.
pub fn queue_user_message(core: &Arc<Core>, thread_id: i64, text: String) -> anyhow::Result<()> {
    let h = handle(core, thread_id)?;
    if !h.busy.load(Ordering::SeqCst)
        && h.pending.load(Ordering::SeqCst) == 0
        && !has_queued(core, thread_id)?
    {
        return send_user_input(core, thread_id, vec![Content::Text { text }], "human");
    }
    let content = expand(core, thread_id, vec![Content::Text { text: text.clone() }])?;
    let content = serde_json::to_string(&content)?;
    core.db.with(|c| {
        c.execute(
            "INSERT INTO queued_inputs(thread_id, text, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![thread_id, text, content, now_ms()],
        )?;
        Ok(())
    })?;
    core.emit(CoreEvent::ThreadQueueChanged { thread_id });
    // The loop may have looked at the table just before the insert and be waiting for input.
    h.send(Input::Queued)
}

/// The messages queued on `thread_id`, oldest first.
pub fn queued(core: &Core, thread_id: i64) -> anyhow::Result<Vec<Queued>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, text, created_at FROM queued_inputs WHERE thread_id = ?1 ORDER BY id",
        )?;
        let rows = st.query_map([thread_id], |r| {
            Ok(Queued {
                id: r.get(0)?,
                text: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

fn has_queued(core: &Core, thread_id: i64) -> anyhow::Result<bool> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM queued_inputs WHERE thread_id = ?1)",
            [thread_id],
            |r| r.get(0),
        )?)
    })
}

/// Takes back messages queued on `thread_id` before their turn (omp puts them back in the editor): `id` one of
/// them, `None` all of them. Returns their typed texts, oldest first; a message whose turn already started is not
/// among them.
pub fn unqueue(core: &Core, thread_id: i64, id: Option<i64>) -> anyhow::Result<Vec<String>> {
    let texts = core.db.with(|c| {
        let mut st = c.prepare(
            "DELETE FROM queued_inputs WHERE thread_id = ?1 AND (?2 IS NULL OR id = ?2) RETURNING id, text",
        )?;
        let mut rows = st
            .query_map(params![thread_id, id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.sort_by_key(|(id, _)| *id);
        Ok(rows.into_iter().map(|(_, t)| t).collect::<Vec<_>>())
    })?;
    if !texts.is_empty() {
        core.emit(CoreEvent::ThreadQueueChanged { thread_id });
    }
    Ok(texts)
}

/// Takes the oldest message queued on `thread_id` for its turn. A row that does not decode is dropped (logged).
fn take_queued(core: &Core, thread_id: i64) -> Option<Vec<Content>> {
    let taken = core.db.with(|c| {
        Ok(c.query_row(
            "DELETE FROM queued_inputs WHERE id = (SELECT MIN(id) FROM queued_inputs WHERE thread_id = ?1)
             RETURNING content",
            [thread_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?)
    });
    let content = match taken {
        Ok(Some(c)) => c,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("thread {thread_id} queued message: {e:#}");
            return None;
        }
    };
    core.emit(CoreEvent::ThreadQueueChanged { thread_id });
    serde_json::from_str(&content)
        .inspect_err(|e| tracing::warn!("thread {thread_id} queued message does not decode: {e}"))
        .ok()
}

/// Warms the provider cache for the next request of the conversation on `thread_id`: same prefix, tools (MCP
/// ones included) and history, `max_tokens` 1. No-op while a turn runs, when the cache was touched within the
/// last 4 minutes, and on agy (`antigravity-acp`), where a warm-up would spend a whole CLI request.
pub async fn prewarm(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<()> {
    let h = handle(core, thread_id)?;
    let setup = core.turn_setup(thread_id)?;
    let model = turn_model(core, &setup)?;
    if model.api == "antigravity-acp" {
        return Ok(());
    }
    {
        let mut last = h.last_request.lock().unwrap();
        if h.busy.load(Ordering::SeqCst) || last.is_some_and(|t| t.elapsed() < PREWARM_INTERVAL) {
            return Ok(());
        }
        *last = Some(Instant::now());
    }
    let channel = thread::channel(core, thread_id)?;
    let turn = turn_of(thread_id, channel.as_ref());
    let (mut ctx, _) = build_context(core, &setup, &turn)?;
    // The turn's MCP tools after the registered ones, as `run_turn` adds them.
    let allowed = tools::lists::allowed(core, &turn)?;
    let (extra, _) = core.tools.from_sources(core, &turn, &allowed).await;
    ctx.tools.extend(agent::tool_defs(&extra));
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
        ..turn_opts(&setup, thread_id)
    };
    let attribution = attribution(core, &turn)?;
    agent::complete(
        core,
        core.llm.as_ref(),
        Some(thread_id),
        &model,
        &ctx,
        &opts,
        &attribution,
    )
    .await?;
    Ok(())
}

/// The loop of one conversation's queue.
async fn queue(core: Weak<Core>, h: Arc<Handle>, mut rx: mpsc::UnboundedReceiver<Input>) {
    let thread_id = h.thread_id;
    loop {
        // A queued message waits in the table: take it without waiting for input (`Input::Queued` only wakes).
        let waiting = match core.upgrade() {
            Some(core) => has_queued(&core, thread_id).unwrap_or(false),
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
                        let _ = reply.send(compact_between_turns(&core, &h, focus).await);
                    }
                    Input::Consolidate(reply) => consolidations.push(reply),
                    Input::BetweenTurns => {
                        let _serial = h.lane.maint.lock().await;
                        core.hooks().between_turns(&core, thread_id).await;
                    }
                    _ => {}
                }
            }
            if !consolidations.is_empty() {
                let result = consolidate_between_turns(&core, &h).await;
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
            && let Some(content) = take_queued(&core, thread_id)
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
        if let Err(e) = run_turn(&core, &h, batch, cancel).await {
            tracing::error!("thread {thread_id} turn failed: {e:#}");
            h.set_status(&core, "blocked");
            core.hooks().turn_ended(&core, thread_id, None, &[]);
            if thread::has_channel(&core, thread_id).unwrap_or(false) {
                crate::platform::channel_turn_ended(&core, thread_id, None, &[]);
            }
        }
        crate::platform::discard_delivery(&core, thread_id);
        *h.last_request.lock().unwrap() = Some(Instant::now());
        h.busy.store(false, Ordering::SeqCst);
    }
}

/// Consolidation queued between turns. The provider cache is cold (idle) or the user asked, so the frozen
/// prefixes of the conversations sharing the memory are dropped and their next turns render them again from the
/// consolidated memory, in the same epoch.
async fn consolidate_between_turns(
    core: &Arc<Core>,
    h: &Handle,
) -> Result<consolidate::Report, String> {
    let _serial = h.lane.maint.lock().await;
    let result = run_consolidation(core, &h.lane, h.thread_id)
        .await
        .and_then(|r| {
            let threads = serde_json::to_string(&*h.lane.threads.lock().unwrap())?;
            core.db.with(|c| {
                c.execute(
                    "DELETE FROM prefix_snapshots WHERE thread_id IN (SELECT value FROM json_each(?1))",
                    [threads],
                )?;
                Ok(())
            })?;
            Ok(r)
        });
    result.map_err(|e| {
        tracing::warn!("thread {} memory consolidation failed: {e:#}", h.thread_id);
        format!("{e:#}")
    })
}

/// `/compact` between turns: the same request as the compaction after a turn (prefix, history, tools and
/// options of the conversation's turns, so it reads the conversation from the cache), then consolidation, as after
/// an automatic compaction. Ok(false): the live history has nothing to summarize.
async fn compact_between_turns(
    core: &Arc<Core>,
    h: &Handle,
    focus: Option<String>,
) -> Result<bool, String> {
    let _serial = h.lane.maint.lock().await;
    let result: anyhow::Result<bool> = async {
        let setup = core.turn_setup(h.thread_id)?;
        let model = turn_model(core, &setup)?;
        let channel = thread::channel(core, h.thread_id)?;
        let turn = turn_of(h.thread_id, channel.as_ref());
        let (ctx, _) = build_context(core, &setup, &turn)?;
        if !ctx
            .messages
            .iter()
            .any(|m| !thread::visible_text(m).trim().is_empty())
        {
            return Ok(false);
        }
        let attribution = attribution(core, &turn)?;
        let opts = turn_opts(&setup, h.thread_id);
        compaction::compact(
            core,
            h.thread_id,
            &model,
            &ctx,
            &opts,
            &attribution,
            focus.as_deref(),
        )
        .await?;
        if let Err(e) = run_consolidation(core, &h.lane, h.thread_id).await {
            tracing::warn!("thread {} memory consolidation failed: {e:#}", h.thread_id);
        }
        Ok(true)
    }
    .await;
    result.map_err(|e| {
        tracing::warn!("thread {} compaction failed: {e:#}", h.thread_id);
        format!("{e:#}")
    })
}

/// The `StreamOptions::session_id` of a conversation's requests.
pub fn session_id(thread_id: i64) -> String {
    format!("thread-{thread_id}")
}

pub fn turn_opts(setup: &TurnSetup, thread_id: i64) -> StreamOptions {
    StreamOptions {
        session_id: Some(session_id(thread_id)),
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

/// The tools of a conversation (design-crate-split 5.4): those of the tool registry that the tool lists of the
/// scopes its definitions see allow (`tools::lists::allowed`, no speakers: 5.4.3), less those its setup takes away.
pub fn tools_for(
    core: &Arc<Core>,
    setup: &TurnSetup,
    turn: &tools::Turn<'_>,
) -> anyhow::Result<Vec<Arc<dyn Tool>>> {
    let allowed = tools::lists::allowed(core, turn)?;
    let mut all = core.tools.for_turn(core, turn, &allowed);
    all.retain(|t| !setup.without.contains(&t.def().name));
    Ok(all)
}

/// The names of the tools the conversation on `thread_id` defines (`tools_for` and the sources' tools), sorted.
pub async fn tool_names(core: &Arc<Core>, thread_id: i64) -> anyhow::Result<Vec<String>> {
    let setup = core.turn_setup(thread_id)?;
    let channel = thread::channel(core, thread_id)?;
    let turn = turn_of(thread_id, channel.as_ref());
    let allowed = tools::lists::allowed(core, &turn)?;
    let mut names: Vec<String> = tools_for(core, &setup, &turn)?
        .iter()
        .chain(&core.tools.from_sources(core, &turn, &allowed).await.0)
        .map(|t| t.def().name)
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// The attribution of a conversation's requests (`channel` for one with a channel): its own memory's scope.
fn attribution(core: &Core, turn: &tools::Turn<'_>) -> anyhow::Result<Attribution> {
    Ok(Attribution {
        thread_kind: if turn.channel.is_some() {
            "channel"
        } else {
            "bot"
        }
        .into(),
        scope: memory::own_scope(core, &turn_of(turn.thread_id, None))?,
    })
}

/// Frozen prefix + live history of the conversation. Returns the context and the tools it was built with.
pub fn build_context(
    core: &Arc<Core>,
    setup: &TurnSetup,
    turn: &tools::Turn<'_>,
) -> anyhow::Result<(Context, Vec<Arc<dyn Tool>>)> {
    let tools = tools_for(core, setup, turn)?;
    let skills = tools.iter().any(|t| t.def().name == "skill");
    let prefix = prefix::for_thread(core, setup, turn.thread_id, turn.channel, skills)?;
    let (_, messages) = thread::load_live(core, turn.thread_id)?;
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
pub fn needs_model(messages: &[Message]) -> bool {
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
pub fn tell_skills(core: &Core, thread_id: i64, view: skills::View, messages: &mut Vec<Message>) {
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

pub async fn run_turn(
    core: &Arc<Core>,
    h: &Arc<Handle>,
    batch: Vec<Input>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let thread_id = h.thread_id;
    let setup = core.turn_setup(thread_id)?;
    let channel = thread::channel(core, thread_id)?;
    let in_channel = channel.is_some();
    if in_channel {
        crate::platform::turn_began(core, thread_id);
    }
    let turn = turn_of(thread_id, channel.as_ref());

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
    // A user message ends the chain; otherwise the turn continues the longest one in the batch.
    let (mut by_user, mut chain) = (false, 0);
    // What the user wrote in this batch: the query of the memory recall (`recall.rs`).
    let mut said = Vec::new();
    // Who wrote the batch's messages: the speakers whose tool lists the turn's calls meet (design-crate-split 5.4.2).
    let mut speakers: Vec<i64> = Vec::new();
    // In a channel, who already has a speaker card in this epoch (design-multi-speaker 4.5).
    let mut carded = match in_channel {
        true => recall::card_speakers(&thread::load_live(core, thread_id)?.1),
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
                            thread::append_input(core, thread_id, &card, "note")?;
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
                thread::append_input_as(core, thread_id, &msg, origin, speaker)?;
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
        thread::append_input(core, thread_id, &user(system.join("\n\n")), "system")?;
    }
    crate::platform::capture_turn(core, thread_id, channel.as_ref());
    // Inputs are stored first so a misconfigured model never loses them.
    let model = turn_model(core, &setup)?;

    let (mut ctx, mut tools) = build_context(core, &setup, &turn)?;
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
                ..turn_of(thread_id, channel.as_ref())
            },
        )?;
        for t in &mut tools {
            if let Some(narrowed) = t.restrict(&runs) {
                *t = narrowed;
            } else if !runs.permits(&t.def().name) {
                *t = Arc::new(tools::Refused {
                    inner: t.clone(),
                    why: "This tool is not available to the people who wrote this turn's messages.",
                });
            }
        }
    }
    // Only a batch with a message from the user gets a recall, after its inputs (before the skills notice; `recall.rs`).
    if by_user {
        recall::attach(core, thread_id, &said.join("\n"), &mut ctx.messages);
    }
    if tools.iter().any(|t| t.def().name == "skill") {
        tell_skills(
            core,
            thread_id,
            skills::View::of_turn(core, &turn)?,
            &mut ctx.messages,
        );
    }
    // The turn = the trailing user inputs plus everything the loop appends.
    let turn_start = ctx
        .messages
        .iter()
        .rposition(|m| !matches!(m, Message::User { .. }))
        .map_or(0, |i| i + 1);
    // A conversation with a channel waits for one of the Core's `CHANNEL_TURNS` slots (design-multi-speaker
    // 2.3); a usage limit wait gives it back meanwhile (`TurnSlot`).
    let slot = if !in_channel {
        None
    } else {
        let turns = h.channel_turns.clone();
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
    let attribution = attribution(core, &turn)?;
    let params = LoopParams {
        llm: core.llm.clone(),
        model: model.clone(),
        tools,
        opts: turn_opts(&setup, thread_id),
        max_steps: MAX_STEPS,
        tool_cx: ToolCx {
            thread_id,
            cwd: setup.cwd.clone(),
            cancel: cancel.clone(),
            spill_dir: None,
            model: None,
            writable: setup.writable.clone(),
        },
        attribution: attribution.clone(),
        slot,
    };
    let watcher = watch_status(core, h, &cancel);
    let result = async {
        let mut stop = agent::run(core, thread_id, &mut ctx, &params).await?;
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
            thread::append_input(core, thread_id, &reminder, "system")?;
            ctx.messages.push(reminder);
            stop = agent::run(core, thread_id, &mut ctx, &params).await?;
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
    // A conversation that keeps quiet in a channel answers nothing (3.5); the mark stays in the thread.
    let answer = match in_channel && channel::is_no_reply(&answer) {
        true => String::new(),
        false => answer,
    };
    // A routine tells its own result (`routines::fire`).
    let awaited = !replies.is_empty();
    for r in replies {
        let _ = r.send(answer.clone());
    }
    let status =
        if h.pending.load(Ordering::SeqCst) > 0 || has_queued(core, thread_id).unwrap_or(false) {
            "waiting"
        } else if stop == StopReason::Error {
            "blocked"
        } else {
            "idle"
        };
    h.set_status(core, status);
    core.hooks()
        .turn_ended(core, thread_id, Some((&answer, stop)), &messages);
    if in_channel {
        crate::platform::channel_turn_ended(core, thread_id, Some((&answer, stop)), &messages);
    }
    core.emit(CoreEvent::TurnEnded {
        thread_id,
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
    let work = maintain(core.clone(), h.clone(), setup, model, update, compact);
    if wait {
        work.await;
    } else {
        // Polled once here, so the work holds the lane before any job queued after this turn.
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

/// Post-turn memory work, serialized by `Lane::maint` with that of every conversation sharing the own memory: the
/// update pass of the turn's conversation (and the invalidate_note check), then compaction of the turn's thread,
/// then consolidation when the compaction started a new epoch (before that epoch's prefix is rendered, so the next
/// turn sees the consolidated memory).
async fn maintain(
    core: Arc<Core>,
    h: Arc<Handle>,
    setup: TurnSetup,
    model: ioti_router::Model,
    turn: Option<Vec<Message>>,
    compact: Option<Compact>,
) {
    let _serial = h.lane.maint.lock().await;
    let thread_id = h.thread_id;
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
        match memory::own_scope(&core, &turn_of(thread_id, None)) {
            Ok(Some(own)) => {
                if let Err(e) =
                    memory::update_pass_in(&core, own, h.channel, &smol, effort, &turn).await
                {
                    tracing::warn!("thread {thread_id} memory update failed: {e:#}");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("thread {thread_id} memory update: {e:#}"),
        }
        crate::invalidate::check_logged(&core, thread_id, &smol, effort, &turn).await;
    }
    let Some(Compact {
        ctx,
        opts,
        attribution,
    }) = compact
    else {
        return;
    };
    if let Err(e) =
        compaction::compact(&core, thread_id, &model, &ctx, &opts, &attribution, None).await
    {
        return tracing::warn!("thread {thread_id} compaction failed: {e:#}");
    }
    if let Err(e) = run_consolidation(&core, &h.lane, thread_id).await {
        tracing::warn!("thread {thread_id} memory consolidation failed: {e:#}");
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

/// For every own memory of the host's conversations (`Setup::conversations`), with the first of its conversations:
/// `TurnHooks::between_turns` when they have all been idle for an hour (`consolidate::IDLE_MS`), and an idle
/// consolidation when it is due (`consolidate::due`).
fn queue_idle_consolidations(core: &Arc<Core>) -> anyhow::Result<()> {
    let now = now_ms();
    let mut lanes: Vec<Arc<Lane>> = Vec::new();
    for thread_id in core.conversations()? {
        match handle(core, thread_id) {
            Ok(h) if !lanes.iter().any(|l| Arc::ptr_eq(l, &h.lane)) => lanes.push(h.lane.clone()),
            Ok(_) => {}
            Err(e) => tracing::warn!("idle check of thread {thread_id}: {e:#}"),
        }
    }
    for lane in lanes {
        let threads = lane.threads.lock().unwrap().clone();
        let Some(&first) = threads.first() else {
            continue;
        };
        let h = handle(core, first)?;
        if h.busy.load(Ordering::SeqCst) || h.pending.load(Ordering::SeqCst) > 0 {
            continue;
        }
        let activity = consolidate::last_activity(core, &threads)?;
        if activity.is_none_or(|a| now - a >= consolidate::IDLE_MS) {
            h.send(Input::BetweenTurns)?;
        }
        let last = *lane.last_consolidation.lock().unwrap();
        if consolidate::due(core, first, activity, now, last)? {
            // Set now so the next check does not queue it again while it waits.
            *lane.last_consolidation.lock().unwrap() = Some(now);
            h.send(Input::Consolidate(None))?;
        }
    }
    Ok(())
}

pub fn user(text: String) -> Message {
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::memory::Scope;

    const NOOP: &str = r#"{"ops":[]}"#;

    /// A conversation of a core-only test, as the tests of the ioti app's bots call it: `id` and `thread_id` are its
    /// thread.
    #[derive(Clone)]
    struct Bot {
        id: i64,
        thread_id: i64,
    }

    fn new_bot(core: &Core) -> Bot {
        let t = testutil::conversation(core);
        Bot {
            id: t,
            thread_id: t,
        }
    }

    /// The conversation's status (`status`).
    struct Shown {
        status: String,
    }

    fn get(core: &Arc<Core>, t: i64) -> anyhow::Result<Shown> {
        Ok(Shown {
            status: status(core, t)?,
        })
    }

    fn live(core: &Core, bot: &Bot) -> Vec<Message> {
        thread::load_live(core, bot.thread_id).unwrap().1
    }

    fn setup(core: &Core) -> TurnSetup {
        core.turn_setup(0).unwrap()
    }

    fn send_user_message(core: &Arc<Core>, t: i64, text: String) -> anyhow::Result<()> {
        send_user_input(core, t, vec![Content::Text { text }], "human")
    }

    fn enqueue_system_input(core: &Arc<Core>, t: i64, text: String) -> anyhow::Result<()> {
        super::enqueue(core, t, text, None, 0)
    }

    fn enqueue(
        core: &Arc<Core>,
        t: i64,
        text: String,
        reply: Option<oneshot::Sender<String>>,
    ) -> anyhow::Result<()> {
        super::enqueue(core, t, text, reply, 0)
    }

    fn cancel(core: &Arc<Core>, t: i64) {
        super::cancel(core, t).unwrap();
    }

    fn channel_status(core: &Arc<Core>, t: i64) -> anyhow::Result<String> {
        status(core, t)
    }

    /// A conversation in Discord channel `channel` (`1/<channel>`) with the tools a Discord channel starts with;
    /// `full`: without a tool list.
    struct Conv {
        thread_id: i64,
        channel: Option<Channel>,
    }

    fn channel_conv(core: &Core, _: &Bot, channel: &str, full: bool) -> Conv {
        let t = testutil::channel_thread(core, &format!("1/{channel}"));
        if full {
            thread::set_tools(core, t, None).unwrap();
        }
        Conv {
            thread_id: t,
            channel: thread::channel(core, t).unwrap(),
        }
    }

    type Conversation = Conv;

    fn cancel_channel(core: &Arc<Core>, t: i64) -> anyhow::Result<()> {
        super::cancel(core, t)
    }

    /// The tools of the conversation.
    fn tools_for(core: &Arc<Core>, _: &Bot, conv: &Conv) -> anyhow::Result<Vec<Arc<dyn Tool>>> {
        super::tools_for(
            core,
            &setup(core),
            &turn_of(conv.thread_id, conv.channel.as_ref()),
        )
    }

    fn default_conv(_: &Core, bot: &Bot) -> Conv {
        Conv {
            thread_id: bot.thread_id,
            channel: None,
        }
    }

    fn core_with(llm: Arc<dyn ioti_router::Llm>) -> (Arc<Core>, tempfile::TempDir) {
        testutil::core_only_on(llm)
    }

    fn core_hanging(
        turns: Vec<Vec<Content>>,
        hang: usize,
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        let inner = Arc::new(ScriptedLlm::new(turns));
        let (core, dir) = core_with(Arc::new(testutil::Hanging {
            inner: inner.clone(),
            hang: AtomicUsize::new(hang),
        }));
        (core, inner, dir)
    }

    fn core_limited(
        turns: Vec<Vec<Content>>,
        refuse: usize,
        resets_at: Option<i64>,
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        let inner = Arc::new(ScriptedLlm::new(turns));
        let (core, dir) = core_with(Arc::new(testutil::Limited {
            inner: inner.clone(),
            refuse: AtomicUsize::new(refuse),
            resets_at,
        }));
        (core, inner, dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn user_message_interrupts_running_turn() {
        let (core, llm, _dir) = core_hanging((0..3).map(|_| ScriptedLlm::text(NOOP)).collect(), 1);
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
        eventually(|| llm.seen.lock().unwrap().len() == 2).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        assert_eq!(
            statuses(&mut events),
            vec!["thinking", "waiting", "thinking", "idle"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn usage_limit_shows_limited_then_resumes() {
        let (core, _llm, _dir) = core_limited(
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
            if let CoreEvent::ThreadStatus { status, .. } = ev {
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
        let (core, _llm, _dir) = testutil::core_only(turns, 200_000);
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

        let cwd = core.data_dir.join("work");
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
            core_hanging((0..12).map(|_| ScriptedLlm::text(NOOP)).collect(), 2);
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

        let (core, _llm, _dir) = core_hanging((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 1);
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
            testutil::core_only((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let content = serde_json::to_string(&[Content::Text {
            text: "after restart".into(),
        }])
        .unwrap();
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO queued_inputs(thread_id, text, content, created_at) VALUES (?1, ?2, ?3, 0)",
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
        let (core, llm, _dir) = core_hanging((0..3).map(|_| ScriptedLlm::text(NOOP)).collect(), 1);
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

    /// Prewarm sends what the turn sent: the same prefix and tools, MCP ones included.
    #[tokio::test(flavor = "multi_thread")]
    async fn start_resumes_journaled_turn_and_prewarm_reuses_prefix() {
        let (core, llm, _dir) =
            testutil::core_only((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        core.tools.register_source(Arc::new(Gh));
        let bot = new_bot(&core);
        // Simulate a crash right after the user message was stored.
        thread::append_message(&core, bot.thread_id, &user("pending".into())).unwrap();
        start(core.clone());
        eventually(|| live(&core, &bot).len() == 2).await;
        eventually(|| llm.seen.lock().unwrap().len() == 2).await; // turn + memory pass
        *handle(&core, bot.thread_id)
            .unwrap()
            .last_request
            .lock()
            .unwrap() = None;
        prewarm(&core, bot.id).await.unwrap();
        let seen = llm.seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "turn, memory pass and warm-up");
        let (turn, warm) = (&seen[0], seen.last().unwrap());
        assert_eq!(turn.system, warm.system);
        assert!(turn.tools.iter().any(|t| t.name == "gh__issues"));
        assert_eq!(turn.tools, warm.tools);
        assert_eq!(
            live(&core, &bot).len(),
            2,
            "prewarm must not write to the thread"
        );
    }

    /// On agy (`antigravity-acp`) prewarm sends nothing.
    #[tokio::test]
    async fn prewarm_sends_nothing_on_agy() {
        let dir = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(vec![ScriptedLlm::text(NOOP)]));
        let model = ioti_router::Model {
            api: "antigravity-acp".into(),
            ..testutil::model(200_000)
        };
        let catalog = Arc::new(ioti_router::Catalog::from_models(vec![model]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm.clone(), catalog).unwrap();
        core.set_setup(Arc::new(testutil::Fixed(testutil::turn_setup(dir.path()))))
            .unwrap();
        let bot = new_bot(&core);
        thread::append_message(&core, bot.thread_id, &user("hi".into())).unwrap();
        prewarm(&core, bot.id).await.unwrap();
        assert!(llm.seen.lock().unwrap().is_empty());
    }

    /// A skill put down mid-epoch is told once at the next turn's head; the frozen prefix stays as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_added_mid_epoch_is_told_once_without_touching_the_prefix() {
        let (core, llm, _dir) =
            testutil::core_only((0..9).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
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
        // Each turn and its update pass.
        turn("one", 2).await;
        put("second");
        turn("two", 4).await;
        turn("three", 6).await;
        let seen = llm.seen.lock().unwrap();
        let (a, b, c) = (&seen[0], &seen[2], &seen[4]);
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
        let (core, llm, _data) = testutil::core_only(turns, 200_000);
        let bot = new_bot(&core);
        send_user_message(&core, bot.id, "notes.md を見せて".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 2).await;
        send_user_message(&core, bot.id, "ありがとう".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 4).await;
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
        let next = serde_json::to_string(&seen[2]).unwrap();
        assert!(next.contains(&serde_json::to_string(&reply).unwrap()));
    }

    /// The end of a turn goes out as `CoreEvent::TurnEnded`: its answer, the tools it called, and that someone waited
    /// for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_tells_its_end() {
        let mut turns = vec![
            ScriptedLlm::tool_call("c1", "bash", serde_json::json!({"command": "echo hi"})),
            ScriptedLlm::text("done"),
        ];
        turns.extend((0..5).map(|_| ScriptedLlm::text(NOOP)));
        let (core, _llm, _dir) = testutil::core_only(turns, 200_000);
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
    }

    /// The conversation's `write` and `edit` may write the directories of `TurnSetup::writable` besides the working
    /// directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_writes_the_directories_its_setup_allows() {
        let proj = tempfile::tempdir().unwrap();
        let file = proj.path().join("new.txt");
        let mut turns = vec![
            ScriptedLlm::tool_call(
                "c1",
                "write",
                serde_json::json!({"path": file.display().to_string(), "content": "hi\n"}),
            ),
            ScriptedLlm::text("done"),
        ];
        turns.extend((0..5).map(|_| ScriptedLlm::text(NOOP)));
        let (core, _llm, _dir) = testutil::core_only_as(turns, 200_000, |s| {
            s.writable = vec![proj.path().to_path_buf()];
        });
        let bot = new_bot(&core);
        let (tx, rx) = oneshot::channel();
        enqueue(&core, bot.id, "go".into(), Some(tx)).unwrap();
        assert_eq!(rx.await.unwrap(), "done");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hi\n");
    }

    fn system_input(text: &str) -> Input {
        Input::System {
            text: text.into(),
            reply: None,
            chain: 0,
        }
    }

    fn texts(core: &Core, thread_id: i64) -> Vec<String> {
        let (_, messages) = thread::load_live(core, thread_id).unwrap();
        messages.iter().map(thread::visible_text).collect()
    }

    /// The memory work after a turn takes the lane before a consolidation asked for after the turn.
    #[tokio::test]
    async fn post_turn_memory_work_queues_before_requested_consolidation() {
        let script = ["hello back", NOOP, NOOP].map(ScriptedLlm::text);
        let (core, llm, _dir) = testutil::core_only(script.into(), 200_000);
        let bot = new_bot(&core);
        memory::add(
            &core,
            Scope::ALL,
            &memory::NewMemory::new("pinned", "Likes tea", "user"),
        )
        .unwrap();
        let h = handle(&core, bot.thread_id).unwrap();
        let guard = h.lane.maint.lock().await;
        run_turn(
            &core,
            &h,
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
        let mut consolidation = Box::pin(consolidate_between_turns(&core, &h));
        assert!(futures::poll!(consolidation.as_mut()).is_pending());
        drop(guard);
        consolidation.await.unwrap();
        let seen = llm.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[1].system[0].text.starts_with("You maintain"));
        assert!(seen[2].system[0].text.starts_with("You consolidate"));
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
        let other = channel_conv(&core, &bot, "c9", false).thread_id;

        let main = handle(&core, bot.thread_id).unwrap();
        main.send(system_input("to main")).unwrap();
        eventually(|| llm.hang.load(Ordering::SeqCst) == 0).await;

        let side = handle(&core, other).unwrap();
        assert!(!Arc::ptr_eq(&main, &side));
        assert!(Arc::ptr_eq(&main.lane, &side.lane));
        assert!(Arc::ptr_eq(&main, &handle(&core, bot.thread_id).unwrap()));
        assert!(Arc::ptr_eq(&side, &handle(&core, other).unwrap()));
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
        let other = channel_conv(&core, &bot, "c9", false).thread_id;

        handle(&core, bot.thread_id)
            .unwrap()
            .send(system_input("to main"))
            .unwrap();
        handle(&core, other)
            .unwrap()
            .send(system_input("to other"))
            .unwrap();
        eventually(|| llm.done.load(Ordering::SeqCst) == 2).await;
        assert_eq!(llm.max.load(Ordering::SeqCst), 1);
        assert_eq!(llm.inner.seen.lock().unwrap().len(), 4);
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
                ScriptedLlm::tool_call(
                    "c1",
                    "memory",
                    serde_json::json!({"action": "search", "args": {"query": "x"}}),
                ),
                ScriptedLlm::text("done"),
            ]
            .into_iter()
            .chain((0..4).map(|_| ScriptedLlm::text(NOOP)))
            .collect::<Vec<_>>(),
        ));
        let (core, _dir) = core_with(llm.clone());
        testutil::speakers(&core, &[7]);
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
            defined.contains(&"memory") && defined.contains(&"skill"),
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

    /// The default conversation without `bash` in its list (design-thread-unification 3.4.3): the next turn's
    /// request has no `bash`, a new epoch began and the history is still there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_without_bash_takes_it_away_from_the_next_turn() {
        let (core, llm, _dir) = testutil::core_only(
            vec![
                ScriptedLlm::text("first"),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text("second"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        // A turn: its request and the update pass.
        let names =
            |c: &Context| -> Vec<String> { c.tools.iter().map(|t| t.name.clone()).collect() };
        send_user_message(&core, bot.id, "hi".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 2).await;
        eventually(|| get(&core, bot.id).unwrap().status == "idle").await;
        let all = names(&llm.seen.lock().unwrap()[0]);
        assert!(all.iter().any(|n| n == "bash"));

        let epoch = thread::epoch(&core, bot.thread_id).unwrap();
        let without: Vec<String> = all.iter().filter(|n| *n != "bash").cloned().collect();
        thread::set_tools(&core, bot.thread_id, Some(&without)).unwrap();
        assert_eq!(thread::epoch(&core, bot.thread_id).unwrap(), epoch + 1);

        send_user_message(&core, bot.id, "again".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() == 4).await;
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

    /// A tool that only has a name.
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

    /// A stand-in for an MCP server `gh` with two tools.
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

    /// The list narrows MCP tools by their `<server>__<tool>` names like any other (design-thread-unification
    /// 3.4.2).
    #[tokio::test]
    async fn the_list_narrows_mcp_tools_by_name() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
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
        // So does one naming members of a registered group (the old memory tool names).
        assert_eq!(
            sourced(Some(vec!["memory_search", "skill"])).await,
            (vec![], vec![])
        );
    }

    /// In a channel `web_fetch` refuses internal addresses whatever the list (design-thread-unification 3.4.6),
    /// in the default conversation it does not.
    #[tokio::test]
    async fn a_channels_web_fetch_reads_public_addresses_only() {
        let (core, _llm, dir) = testutil::core_only(vec![], 200_000);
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
            writable: Vec::new(),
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

    #[tokio::test(flavor = "multi_thread")]
    async fn channel_input_is_accepted_after_former_daily_limits() {
        let (core, llm, _dir) = testutil::core_only(
            vec![ScriptedLlm::text("hello"), ScriptedLlm::text(NOOP)],
            200_000,
        );
        let bot = new_bot(&core);
        let p = channel_conv(&core, &bot, "c1", false);
        let message = ioti_router::Message::User {
            content: said("earlier"),
            timestamp: 0,
        };
        for _ in 0..200 {
            thread::append_input_as(&core, p.thread_id, &message, "discord", Some(7)).unwrap();
        }
        core.db.with(|c| {
            c.execute(
                "INSERT INTO requests(ts, thread_id, thread_kind, scope_kind, scope_id, provider, model, api, stop_reason, duration_ms,
                   input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                   cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window, cost_known)
                 VALUES (?1, ?2, 'channel', 'bot', ?3, 'p', 'm', 'x', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 5.0, 0, 0, 16)",
                params![crate::now_ms(), p.thread_id, bot.id],
            )?;
            Ok(())
        }).unwrap();
        assert_eq!(
            send_channel_input(&core, p.thread_id, said("hello"), Some(7)).unwrap(),
            Taken::Queued
        );
        eventually(|| !llm.seen.lock().unwrap().is_empty()).await;
    }

    /// The speakers 7 and 9 (`testutil::speakers`, without names).
    fn speakers(core: &Core) {
        testutil::speakers(core, &[7, 9]);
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
        let add = |id: &str, args: serde_json::Value| {
            ScriptedLlm::tool_call(
                id,
                "memory",
                serde_json::json!({"action": "add", "args": args}),
            )
        };
        let (core, llm, _dir) = testutil::core_only(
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
            memory_texts(&core, Scope::ALL),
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
            let group = tools
                .into_iter()
                .find(|t| t.def().name == "memory")
                .unwrap();
            let cx = agent::ToolCx {
                thread_id: 0,
                cwd: std::env::temp_dir(),
                cancel: Default::default(),
                spill_dir: None,
                model: None,
                writable: Vec::new(),
            };
            let out = futures::executor::block_on(group.call(serde_json::json!({}), &cx));
            let ioti_router::Content::Text { text } = &out.content[0] else {
                panic!("no text");
            };
            let defs: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
            let add = defs.into_iter().find(|d| d["action"] == "add").unwrap();
            add["parameters"].clone()
        };
        let kinds = |def: &serde_json::Value| {
            def["properties"]["scope"]["properties"]["kind"]["enum"].clone()
        };
        let here = def(tools_for(&core, &bot, &p).unwrap());
        assert_eq!(kinds(&here), serde_json::json!(["all", "speaker"]));
        let main = def(tools_for(&core, &bot, &default_conv(&core, &bot)).unwrap());
        assert_eq!(kinds(&main), serde_json::json!(["all"]));
    }

    /// The first message of a speaker in an epoch comes after their card (design-multi-speaker 4.5): what the bot
    /// keeps about them, as a harness note. One card per speaker and epoch; none for whom it keeps nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_speaker_card_comes_before_their_first_message_of_the_epoch() {
        let (core, llm, _dir) = testutil::core_only(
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
                && t[0].contains("about s7:")
                && t[0].contains("call them arx-chan"),
            "{t:?}"
        );
        assert!(t[1].contains("first") && t[3].contains("hello") && t[5].contains("second"));
        // The card went into the turn's request, before the message.
        let first = llm.seen.lock().unwrap()[0].clone();
        assert!(thread::visible_text(&first.messages[0]).contains("call them arx-chan"));
    }
}
