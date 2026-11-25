//! OWNER: TaskCore. Sub-agent tasks a bot (the orchestrator) delegates, and their runtime.
//!
//! Each task has one `task` thread (`threads.bot_id` = owner) and one queue. Messages (from the human in the
//! UI or from the orchestrator) interrupt the running turn and run next, reopening a finished task. At most
//! `max_concurrent_tasks` (default 4) turns run at once; the rest stay `queued`. When a turn ends (done or
//! failed, not cancelled or interrupted), the report step asks the sub-agent for a structured report
//! (`task_report`). A report without decisions goes to the owner bot as system input and starts its turn; one
//! with decisions goes into the report queue (`reports.rs`) and starts nothing.
//!
//! Status: `queued` → `thinking` (request streaming) / `working` (tools running) → `done` | `failed` | `cancelled`.
//! A turn refused by a usage limit stays `thinking` with `limit_wait` set until the window resets (`limits.rs`).
//! It gives its concurrency slot back while it waits and takes one again before the request (`queued` while all
//! slots are in use). `max_concurrent_tasks` applies when saved (`apply_concurrency`).
//!
//! A task with a project works in its own git worktree (`worktree.rs`): made when its first turn starts,
//! and after the report step the harness rebases its branch and fast-forwards the default branch to it
//! (`integrate_turn`), before the handover. A rebase conflict sends the task back into another turn, at most
//! `MERGE_RETRIES` times. The line about the integration is added to the handover.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use router::{Content, Context, Event, Message, StopReason, StreamOptions};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx};
use crate::slots::{Slots, TurnSlot};
use crate::{
    Core, CoreEvent, bots, compaction, now_ms, prefix, projects, reports, roles, thread, tools,
    worktree,
};

const MAX_STEPS: usize = 200;
const DEFAULT_CONCURRENCY: usize = 4;
/// Longer results are cut in the owner's report (the full text stays readable via `task_get`).
const REPORT_CHARS: usize = 4_000;
/// How often the report step asks for `task_report` before the turn's final message is passed on as it is.
const REPORT_REMINDERS: usize = 2;
/// How often a turn is sent back to its task because the integration failed (rebase conflict, `pre_merge`).
const MERGE_RETRIES: usize = 2;
/// First line of the report step's input; `hydrate` skips the replies to it when it looks for the result.
const REPORT_STEP: &str = "<system-input>\n[report step]";
const ACTIVE: &str = "('queued','thinking','working')";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub bot_id: i64,
    pub thread_id: i64,
    pub project_id: Option<i64>,
    pub title: String,
    pub model: String,
    /// Model role named at creation (`roles.rs`); None for tasks from before roles.
    pub role: Option<String>,
    /// low|medium|high; None = no reasoning request.
    pub effort: Option<String>,
    /// queued|thinking|working|done|failed|cancelled
    pub status: String,
    pub note: String,
    pub percent: Option<i64>,
    /// First user message text of the thread.
    pub instruction: String,
    /// Last assistant visible text, once a turn has ended (status done|failed|cancelled).
    pub result: Option<String>,
    /// Tool the sub-agent is running right now (None unless status == "working").
    pub activity: Option<String>,
    /// The turn waits for a usage limit to reset and then resumes by itself (`limits.rs`); active tasks only.
    pub limit_wait: Option<crate::limits::LimitWait>,
    /// worktree | none (works in the project's main checkout and does not change it).
    pub isolation: String,
    /// The task's git worktree; None before the first turn and after the clean-up.
    pub worktree: Option<String>,
    /// `harness/task-<id>`, while it exists.
    pub branch: Option<String>,
    /// Commit of the base the branch sits on.
    pub base_sha: Option<String>,
    /// none|pending|merged|held|conflict|hook_failed|blocked|pr_open|stacked|pr_closed
    pub merge_state: String,
    /// local|pr for this task only; None = the project's.
    pub integrate: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskInput {
    pub title: String,
    pub instruction: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Model role (`roles.rs`): sets model and effort. An explicit `model` overrides the role's model.
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub project_id: Option<i64>,
}

const SELECT: &str = "SELECT id, bot_id, thread_id, project_id, title, model, status, note, percent, created_at, updated_at, finished_at, role, effort, isolation, worktree, branch, base_sha, merge_state, integrate FROM tasks";

fn row(r: &Row) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        thread_id: r.get(2)?,
        project_id: r.get(3)?,
        title: r.get(4)?,
        model: r.get(5)?,
        role: r.get(12)?,
        effort: r.get(13)?,
        status: r.get(6)?,
        note: r.get(7)?,
        percent: r.get(8)?,
        instruction: String::new(),
        result: None,
        activity: None,
        limit_wait: None,
        isolation: r.get(14)?,
        worktree: r.get(15)?,
        branch: r.get(16)?,
        base_sha: r.get(17)?,
        merge_state: r.get(18)?,
        integrate: r.get(19)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        finished_at: r.get(11)?,
    })
}

fn is_active(status: &str) -> bool {
    matches!(status, "queued" | "thinking" | "working")
}

/// Fills `instruction`, `result`, `activity` and `limit_wait`.
fn hydrate(core: &Core, c: &Connection, mut t: Task) -> anyhow::Result<Task> {
    let mut stmt = c.prepare_cached(
        "SELECT body FROM events WHERE thread_id = ?1 AND kind = 'message' ORDER BY id LIMIT 1",
    )?;
    let first: Option<String> = stmt.query_row([t.thread_id], |r| r.get(0)).optional()?;
    t.instruction = first
        .and_then(|b| serde_json::from_str::<Message>(&b).ok())
        .map(|m| thread::visible_text(&m))
        .unwrap_or_default();
    if !is_active(&t.status) {
        let mut stmt = c.prepare_cached(
            "SELECT body FROM events WHERE thread_id = ?1 AND kind = 'message' ORDER BY id DESC LIMIT 50",
        )?;
        let mut rows = stmt.query([t.thread_id])?;
        // The newest assistant message, unless it answers the report step: then the one before that step.
        // ponytail: looks 8 messages past a candidate for the step's input (a step is 4 messages).
        let mut past = None;
        while let Some(r) = rows.next()? {
            match serde_json::from_str::<Message>(&r.get::<_, String>(0)?) {
                Ok(m @ Message::Assistant { .. }) if past.is_none() => {
                    let text = thread::visible_text(&m);
                    let Message::Assistant { error, .. } = m else {
                        unreachable!()
                    };
                    t.result = if text.trim().is_empty() {
                        error.map(|e| format!("error: {e}"))
                    } else {
                        Some(text)
                    };
                    past = Some(0);
                }
                Ok(m @ Message::User { .. }) if past.is_some() => {
                    if !thread::visible_text(&m).starts_with(REPORT_STEP) {
                        break;
                    }
                    (t.result, past) = (None, None);
                }
                _ => {}
            }
            match &mut past {
                Some(n) if *n >= 8 => break,
                Some(n) => *n += 1,
                None => {}
            }
        }
    }
    if t.status == "working" {
        t.activity = lookup(core, t.id).and_then(|h| h.activity.lock().unwrap().clone());
    }
    // A turn whose wait has passed and that queues for a slot shows as queued, not as waiting for the limit.
    if is_active(&t.status) && t.status != "queued" {
        t.limit_wait = crate::limits::get_in(c, t.thread_id)?;
    }
    Ok(t)
}

/// Creates the task (thread + instruction as its first message) and starts its sub-agent.
pub fn create(core: &Arc<Core>, bot_id: i64, input: &TaskInput) -> anyhow::Result<Task> {
    let bot = bots::get(core, bot_id)?;
    let title = input.title.trim();
    anyhow::ensure!(!title.is_empty(), "task title is empty");
    anyhow::ensure!(
        !input.instruction.trim().is_empty(),
        "task instruction is empty"
    );
    let role = input
        .role
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or(roles::DEFAULT);
    let resolved = roles::for_bot(&bot, role)?;
    let model = input.model.clone().unwrap_or(resolved.model);
    let effort = resolved.effort.map(roles::effort_name);
    let found = core.catalog.get(&model);
    anyhow::ensure!(found.is_some(), "unknown model `{model}`");
    anyhow::ensure!(
        !found.is_some_and(|m| m.is_image()),
        "`{model}` is an image model; tasks need a chat role (generate images with `image_generate`)"
    );
    if let Some(pid) = input.project_id {
        projects::get(core, pid)?;
    }
    let (id, thread_id) = core.db.with(|c| {
        let tx = c.transaction()?;
        let now = now_ms();
        tx.execute(
            "INSERT INTO threads(kind, bot_id, created_at) VALUES ('task', ?1, ?2)",
            params![bot_id, now],
        )?;
        let thread_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO tasks(bot_id, thread_id, project_id, title, model, role, effort, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![bot_id, thread_id, input.project_id, title, model, role, effort, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok((id, thread_id))
    })?;
    thread::append_input(
        core,
        thread_id,
        &user(input.instruction.trim().into()),
        "bot",
    )?;
    emit(core, id, bot_id, "queued");
    handle(core, id, bot_id).send(Input::Start)?;
    get(core, id)
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Task> {
    core.db.with(|c| {
        let t = c
            .query_row(&format!("{SELECT} WHERE id = ?1"), [id], row)
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("task {id} does not exist"))?;
        hydrate(core, c, t)
    })
}

/// include_finished=false: queued/thinking/working only. true: all, active first then newest, max 200.
pub fn list(core: &Core, bot_id: Option<i64>, include_finished: bool) -> anyhow::Result<Vec<Task>> {
    core.db.with(|c| {
        let sql = format!(
            "{SELECT} WHERE (?1 IS NULL OR bot_id = ?1) AND (?2 OR status IN {ACTIVE})
             ORDER BY status IN {ACTIVE} DESC, id DESC LIMIT 200"
        );
        let tasks: Vec<Task> = c
            .prepare(&sql)?
            .query_map(params![bot_id, include_finished], row)?
            .collect::<rusqlite::Result<_>>()?;
        tasks.into_iter().map(|t| hydrate(core, c, t)).collect()
    })
}

/// Direct instruction from the human (UI): interrupts the running turn, reopens a finished task.
pub fn send(core: &Arc<Core>, id: i64, text: String) -> anyhow::Result<()> {
    send_as(core, id, text, true)
}

/// `send` with the source: `human` = from the UI, else from the orchestrator (`task_message`).
pub(crate) fn send_as(core: &Arc<Core>, id: i64, text: String, human: bool) -> anyhow::Result<()> {
    anyhow::ensure!(!text.trim().is_empty(), "message is empty");
    let t = get(core, id)?;
    let h = handle(core, id, t.bot_id);
    let turn = h.turn.lock().unwrap();
    turn.cancel();
    let origin = if human { "human" } else { "bot" };
    h.send(Input::Message { text, origin })
}

/// `task_report`: keeps the structured report of the running turn until the turn ends (`report`).
pub(crate) fn file_report(core: &Core, id: i64, body: reports::Body) -> anyhow::Result<()> {
    let h = lookup(core, id).ok_or_else(|| anyhow::anyhow!("task {id} is not running"))?;
    *h.filed.lock().unwrap() = Some(body);
    Ok(())
}

/// Stops the running (or queued) turn and marks the task cancelled. No-op on a finished task.
pub fn cancel(core: &Arc<Core>, id: i64) -> anyhow::Result<()> {
    let t = get(core, id)?;
    let h = lookup(core, id);
    // The turn lock orders this against status writes of the running turn.
    let _turn = h.as_ref().map(|h| {
        let turn = h.turn.lock().unwrap();
        turn.cancel();
        turn
    });
    if is_active(&status(core, id)?) {
        set_status(core, id, t.bot_id, "cancelled")?;
    }
    Ok(())
}

/// App start: resumes tasks interrupted by the last shutdown; active tasks with nothing to resume fail.
pub fn start(core: Arc<Core>) {
    let swept = core.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = worktree::sweep(&swept) {
            tracing::warn!("worktree sweep: {e:#}");
        }
    });
    let tasks = match list(&core, None, false) {
        Ok(t) => t,
        Err(e) => return tracing::error!("tasks runtime: {e:#}"),
    };
    let journaled: Vec<i64> = agent::journaled(&core)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for t in tasks {
        let unfinished = thread::load_live(&core, t.thread_id)
            .map(|(_, m)| bots::needs_model(&m))
            .unwrap_or(false);
        let r = if journaled.contains(&t.thread_id) || unfinished {
            handle(&core, t.id, t.bot_id).send(Input::Start)
        } else {
            set_status(&core, t.id, t.bot_id, "failed").map(drop)
        };
        if let Err(e) = r {
            tracing::warn!("task {} resume failed: {e:#}", t.id);
        }
    }
}

/// `task_progress`: the sub-agent's latest note and optional percent.
pub(crate) fn progress(
    core: &Core,
    id: i64,
    note: &str,
    percent: Option<i64>,
) -> anyhow::Result<()> {
    let (bot_id, status): (i64, String) = core.db.with(|c| {
        c.execute(
            "UPDATE tasks SET note = ?2, percent = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, note.trim(), percent.map(|p| p.clamp(0, 100)), now_ms()],
        )?;
        Ok(c.query_row(
            "SELECT bot_id, status FROM tasks WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })?;
    emit(core, id, bot_id, &status);
    Ok(())
}

/// Cancels the turns of a bot's tasks and drops their queues (bot deletion).
pub(crate) fn abort_bot(core: &Core, bot_id: i64) {
    if let Some(rt) = runtimes().lock().unwrap().get_mut(&core_key(core)) {
        rt.tasks.retain(|_, h| {
            if h.bot_id == bot_id {
                h.turn.lock().unwrap().cancel();
            }
            h.bot_id != bot_id
        });
    }
}

fn status(core: &Core, id: i64) -> anyhow::Result<String> {
    core.db
        .with(|c| Ok(c.query_row("SELECT status FROM tasks WHERE id = ?1", [id], |r| r.get(0))?))
}

/// Writes `status` (and `finished_at`, `started_at` on the first run); emits TaskChanged and returns true when it changed.
fn set_status(core: &Core, id: i64, bot_id: i64, status: &str) -> anyhow::Result<bool> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE tasks SET status = ?2, updated_at = ?3,
               finished_at = CASE WHEN ?2 IN ('done','failed','cancelled') THEN ?3 END,
               started_at = COALESCE(started_at, CASE WHEN ?2 IN ('thinking','working') THEN ?3 END)
             WHERE id = ?1 AND status != ?2",
            params![id, status, now_ms()],
        )?)
    })?;
    if n > 0 {
        emit(core, id, bot_id, status);
        let events: &[&str] = match status {
            "done" => &["done", "ended"],
            "failed" => &["failed", "ended"],
            "cancelled" => &["ended"],
            _ => &[],
        };
        crate::memory::fire_logged(core, "task", id, events);
    }
    Ok(n > 0)
}

fn emit(core: &Core, task_id: i64, bot_id: i64, status: &str) {
    core.emit(CoreEvent::TaskChanged {
        task_id,
        bot_id,
        status: status.into(),
    });
}

// ---- runtime -------------------------------------------------------------------------------------------

enum Input {
    Message {
        text: String,
        /// human (UI) | bot (orchestrator)
        origin: &'static str,
    },
    /// Run the thread as it is (new task, or a turn interrupted by an app restart).
    Start,
}

struct Handle {
    id: i64,
    bot_id: i64,
    tx: mpsc::UnboundedSender<Input>,
    /// Token of the running (or next) turn. Held while writing turn statuses so `cancel`/`send` order with them.
    turn: Mutex<CancellationToken>,
    /// Tools of the current step while `working` (memory only, never in the DB).
    activity: Mutex<Option<String>>,
    /// The latest message came from the human (UI), not the orchestrator.
    human: AtomicBool,
    /// What `task_report` filed in the running turn (memory only: a restart makes the report step ask again).
    filed: Mutex<Option<reports::Body>>,
}

impl Handle {
    fn send(&self, input: Input) -> anyhow::Result<()> {
        self.tx
            .send(input)
            .map_err(|_| anyhow::anyhow!("task runtime stopped"))
    }
}

struct Runtime {
    core: Weak<Core>,
    /// Sized from `max_concurrent_tasks`; `apply_concurrency` resizes it when the setting changes.
    slots: Arc<Slots>,
    tasks: HashMap<i64, Arc<Handle>>,
}

/// Keyed by Core address so several Cores (tests) never share queues.
static RUNTIMES: LazyLock<Mutex<HashMap<usize, Runtime>>> = LazyLock::new(Mutex::default);

fn runtimes() -> &'static Mutex<HashMap<usize, Runtime>> {
    &RUNTIMES
}

fn core_key(core: &Core) -> usize {
    core as *const Core as usize
}

fn lookup(core: &Core, id: i64) -> Option<Arc<Handle>> {
    let all = runtimes().lock().unwrap();
    let rt = all.get(&core_key(core))?;
    rt.core.upgrade()?;
    rt.tasks.get(&id).cloned()
}

fn handle(core: &Arc<Core>, id: i64, bot_id: i64) -> Arc<Handle> {
    let mut all = runtimes().lock().unwrap();
    let rt = all
        .entry(core_key(core))
        .or_insert_with(|| new_runtime(core));
    if rt.core.upgrade().is_none() {
        // A dropped Core's address was reused.
        *rt = new_runtime(core);
    }
    let slots = rt.slots.clone();
    rt.tasks
        .entry(id)
        .or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            let h = Arc::new(Handle {
                id,
                bot_id,
                tx,
                turn: Mutex::new(CancellationToken::new()),
                activity: Mutex::default(),
                human: AtomicBool::new(false),
                filed: Mutex::default(),
            });
            tokio::spawn(queue(Arc::downgrade(core), id, h.clone(), slots, rx));
            h
        })
        .clone()
}

fn max_concurrent(core: &Core) -> usize {
    core.db
        .setting::<usize>("max_concurrent_tasks")
        .ok()
        .flatten()
        .unwrap_or(DEFAULT_CONCURRENCY)
        .max(1)
}

fn new_runtime(core: &Arc<Core>) -> Runtime {
    Runtime {
        core: Arc::downgrade(core),
        slots: Slots::new(max_concurrent(core)),
        tasks: HashMap::new(),
    }
}

/// Applies a changed `max_concurrent_tasks` at once: more slots start queued turns now; fewer let the running
/// turns finish and hold back new ones until the running count is under the new size.
pub fn apply_concurrency(core: &Core) {
    let max = max_concurrent(core);
    let all = runtimes().lock().unwrap();
    if let Some(rt) = all.get(&core_key(core))
        && rt.core.upgrade().is_some()
    {
        rt.slots.resize(max);
    }
}

async fn queue(
    core: Weak<Core>,
    id: i64,
    h: Arc<Handle>,
    slots: Arc<Slots>,
    mut rx: mpsc::UnboundedReceiver<Input>,
) {
    while let Some(first) = rx.recv().await {
        let Some(core) = core.upgrade() else { break };
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        if let Err(e) = run_turn(&core, id, &h, &slots, batch).await {
            tracing::error!("task {id} turn failed: {e:#}");
        }
    }
}

async fn run_turn(
    core: &Arc<Core>,
    id: i64,
    h: &Arc<Handle>,
    slots: &Arc<Slots>,
    batch: Vec<Input>,
) -> anyhow::Result<()> {
    let task = get(core, id)?;
    let mut messages = false;
    for input in batch {
        if let Input::Message { text, origin } = input {
            thread::append_input(core, task.thread_id, &user(text), origin)?;
            h.human.store(origin == "human", Ordering::SeqCst);
            messages = true;
        }
    }
    // A usage limit wait left by the last run (restart): the turn waits without a slot and takes one after.
    let limited = crate::limits::get(core, task.thread_id)?.is_some();
    let cancel = {
        let mut turn = h.turn.lock().unwrap();
        // A cancelled task only reopens on a new message.
        if !messages && status(core, id)? == "cancelled" {
            return Ok(());
        }
        *turn = CancellationToken::new();
        set_status(
            core,
            id,
            h.bot_id,
            if limited { "thinking" } else { "queued" },
        )?;
        turn.clone()
    };
    let held = if limited {
        None
    } else {
        let Some(p) = slots.acquire(&cancel).await else {
            return Ok(());
        };
        Some(p)
    };
    let slot = {
        let (core, h, cancel) = (core.clone(), h.clone(), cancel.clone());
        Arc::new(TurnSlot::new(
            slots.clone(),
            held,
            Box::new(move |queued| {
                let status = if queued { "queued" } else { "thinking" };
                if let Err(e) = set_turn_status(&core, &h, &cancel, status, None) {
                    tracing::warn!("task status update failed: {e:#}");
                }
            }),
        ))
    };

    // The worktree is made here, not at creation: a task that waited in the queue starts from the newest base.
    let ready = {
        let core = core.clone();
        tokio::task::spawn_blocking(move || worktree::ensure(&core, id)).await?
    };
    let prepared = match ready {
        Ok(ready) => {
            if let Some(ready) = &ready {
                started_in(core, &task, ready).await;
            }
            // Read again: `ensure` wrote the worktree.
            get(core, id).and_then(|task| prepare(core, &task, &cancel))
        }
        Err(e) => Err(e.context("worktree")),
    };
    let mut merge = None;
    let (result, ran) = match prepared {
        Ok((mut ctx, mut params, needs_model)) => {
            params.slot = Some(slot.clone());
            // ponytail: a turn that had already ended when the app restarted (`!needs_model`) is not
            // integrated (its `hold_merge` is gone with the filed report); the next turn's end does it.
            let result = if needs_model {
                set_turn_status(core, h, &cancel, "thinking", None)?;
                let watcher = watch_status(core, h, task.thread_id, &cancel);
                let mut sent_back = 0;
                let r = loop {
                    *h.filed.lock().unwrap() = None;
                    let r = agent::run(core, task.thread_id, &mut ctx, &params).await;
                    if !matches!(r, Ok(StopReason::Stop | StopReason::Length)) {
                        break r;
                    }
                    report_step(core, h, &task, &mut ctx, &params).await;
                    if cancel.is_cancelled() {
                        break r;
                    }
                    let hold = h
                        .filed
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|b| b.hold_merge);
                    match integrate_turn(core, id, hold, sent_back).await {
                        Merge::Done(line) => {
                            merge = line;
                            break r;
                        }
                        Merge::Back(text) => {
                            sent_back += 1;
                            let msg = user(format!("<system-input>\n{text}\n</system-input>"));
                            if let Err(e) =
                                thread::append_input(core, task.thread_id, &msg, "system")
                            {
                                break Err(e);
                            }
                            ctx.messages.push(msg);
                        }
                    }
                };
                watcher.abort();
                let _ = watcher.await;
                r
            } else {
                Ok(StopReason::Stop)
            };
            (result, needs_model.then_some((ctx, params)))
        }
        Err(e) => (Err(e), None),
    };

    let status = match &result {
        Ok(StopReason::Error) | Err(_) => "failed",
        Ok(_) => "done",
    };
    {
        let _turn = h.turn.lock().unwrap();
        // Interrupted (the next message owns the status) or cancelled (`cancel` set it).
        if cancel.is_cancelled() {
            return Ok(());
        }
        *h.activity.lock().unwrap() = None;
        if let Err(e) = &result {
            core.db.with(|c| {
                c.execute(
                    "UPDATE tasks SET note = ?2 WHERE id = ?1",
                    params![id, format!("error: {e:#}")],
                )?;
                Ok(())
            })?;
        }
        set_status(core, id, h.bot_id, status)?;
    }
    if status == "failed"
        && let Err(e) = worktree::mark_pending(core, id)
    {
        tracing::warn!("task {id} merge state: {e:#}");
    }
    if ran.is_some() || result.is_err() {
        let filed = h.filed.lock().unwrap().take();
        report(core, id, h.human.load(Ordering::SeqCst), filed, merge)?;
    }
    if let Err(e) = worktree::settle(core, id).and_then(|_| worktree::sweep_stale(core)) {
        tracing::warn!("task {id} worktree clean-up: {e:#}");
    }
    if let Some((ctx, p)) = ran {
        compaction::maybe_compact(core, task.thread_id, &p.model, &ctx, &p.attribution).await?;
    }
    Ok(())
}

/// Context, loop params and whether the history needs a model turn.
fn prepare(
    core: &Arc<Core>,
    task: &Task,
    cancel: &CancellationToken,
) -> anyhow::Result<(Context, LoopParams, bool)> {
    let bot = bots::get(core, task.bot_id)?;
    let model = core
        .catalog
        .get(&task.model)
        .ok_or_else(|| anyhow::anyhow!("unknown model `{}`", task.model))?;
    let project = task
        .project_id
        .map(|pid| projects::get(core, pid))
        .transpose()?;
    let cwd = match (&project, &task.worktree) {
        (Some(_), Some(tree)) if task.isolation == "worktree" => PathBuf::from(tree),
        (Some(p), _) if task.isolation == "worktree" => {
            anyhow::bail!("task {} has no worktree in project {}", task.id, p.name)
        }
        (Some(p), _) => PathBuf::from(&p.path),
        (None, _) => core.data_dir.join("bots").join(task.bot_id.to_string()),
    };
    std::fs::create_dir_all(&cwd)?;
    let prefix = prefix::for_task(core, &bot, task, &cwd)?;
    let (_, messages) = thread::load_live(core, task.thread_id)?;
    let mut tools = task_tools(core, &bot, task.id);
    if let (Some(p), Some(_)) = (&project, &task.worktree) {
        // The task's `bash` refuses commands that name the main checkout (design 5.3).
        let bash: Arc<dyn Tool> = Arc::new(tools::shell::WorktreeBash {
            main: PathBuf::from(&p.path),
            worktree: cwd.clone(),
        });
        let name = bash.def().name;
        for t in tools.iter_mut().filter(|t| t.def().name == name) {
            *t = bash.clone();
        }
    }
    let needs_model = bots::needs_model(&messages);
    let ctx = Context {
        system: prefix.blocks,
        messages,
        tools: agent::tool_defs(&tools),
    };
    let params = LoopParams {
        llm: core.llm.clone(),
        model,
        tools,
        opts: StreamOptions {
            session_id: Some(format!("thread-{}", task.thread_id)),
            message_cache: Some(router::CacheTtl::Short),
            reasoning: task.effort.as_deref().and_then(roles::parse_effort),
            ..Default::default()
        },
        max_steps: MAX_STEPS,
        tool_cx: ToolCx {
            thread_id: task.thread_id,
            cwd,
            cancel: cancel.clone(),
            spill_dir: None,
            web: None,
        },
        attribution: Attribution {
            thread_kind: "task".into(),
            bot_id: Some(task.bot_id),
            project_id: task.project_id,
        },
        slot: None,
    };
    Ok((ctx, params, needs_model))
}

/// Coding tools (filtered by `bot.tools` when non-empty), `memory_search`, `memory_get` and `task_progress`.
fn task_tools(core: &Arc<Core>, bot: &bots::Bot, task_id: i64) -> Vec<Arc<dyn Tool>> {
    let mut all = tools::configured(core, bot.id, &bot.tools);
    all.extend(tools::sub_agent_tools(core, bot.id, task_id));
    all
}

/// Writes a turn status unless the turn was cancelled (an interrupt or `cancel` owns the status then).
fn set_turn_status(
    core: &Core,
    h: &Handle,
    cancel: &CancellationToken,
    status: &str,
    activity: Option<String>,
) -> anyhow::Result<()> {
    let _turn = h.turn.lock().unwrap();
    if cancel.is_cancelled() {
        return Ok(());
    }
    let changed = std::mem::replace(&mut *h.activity.lock().unwrap(), activity.clone()) != activity;
    if !set_status(core, h.id, h.bot_id, status)? && changed {
        emit(core, h.id, h.bot_id, status);
    }
    Ok(())
}

/// Mirrors the turn's stream into the status: `thinking` per request, `working` (+ activity) while tools run.
fn watch_status(
    core: &Arc<Core>,
    h: &Arc<Handle>,
    thread: i64,
    cancel: &CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let mut rx = core.events.subscribe();
    let (core, h, cancel) = (core.clone(), h.clone(), cancel.clone());
    tokio::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(CoreEvent::Stream { thread_id, event }) if thread_id == thread => event,
                // The task screen and tray re-read the task for its `limit_wait`.
                Ok(CoreEvent::LimitWait { thread_id, .. }) if thread_id == thread => {
                    if !cancel.is_cancelled() {
                        let status = status(&core, h.id).unwrap_or_default();
                        emit(&core, h.id, h.bot_id, &status);
                    }
                    continue;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let (status, activity) = match event {
                Event::Start => ("thinking", None),
                Event::Done {
                    message:
                        Message::Assistant {
                            stop_reason: StopReason::ToolUse,
                            content,
                            ..
                        },
                    ..
                } => {
                    let names: Vec<&str> = content
                        .iter()
                        .filter_map(|c| match c {
                            Content::ToolCall { name, .. } => Some(name.as_str()),
                            _ => None,
                        })
                        .collect();
                    ("working", Some(names.join(", ")))
                }
                _ => continue,
            };
            if let Err(e) = set_turn_status(&core, &h, &cancel, status, activity) {
                tracing::warn!("task status update failed: {e:#}");
            }
        }
    })
}

/// The hook after a work turn (omp's yield reminder ladder): asks, in the same thread, for `task_report` until
/// the sub-agent has filed one, at most `REPORT_REMINDERS` times. Same model, effort and tools as the work turn,
/// so the request reads the turn from the prompt cache. A failing step never fails the task: `report` then
/// passes the final message on as it is.
/// ponytail: no forced `tool_choice` (the router has none, and Anthropic rejects it with thinking on); the
/// reminder plus the fallback cover a model that does not call the tool.
async fn report_step(
    core: &Arc<Core>,
    h: &Handle,
    task: &Task,
    ctx: &mut Context,
    params: &LoopParams,
) {
    for n in 1..=REPORT_REMINDERS {
        if params.tool_cx.cancel.is_cancelled() || h.filed.lock().unwrap().is_some() {
            return;
        }
        let ask = if n == 1 {
            "Your work turn has ended. Now file its report: call `task_report` with what this turn did (outcome, \
             commits, files, checks, risks) and every decision only the user can make that is still open. Do no \
             further work and do not repeat the report as text."
        } else {
            "`task_report` was not called. Call it now; without it your final message is passed on unstructured."
        };
        let msg = user(format!("{REPORT_STEP} {ask}\n</system-input>"));
        if let Err(e) = thread::append_input(core, task.thread_id, &msg, "system") {
            return tracing::warn!("task {} report step: {e:#}", task.id);
        }
        ctx.messages.push(msg);
        match agent::run(core, task.thread_id, ctx, params).await {
            Ok(StopReason::Stop | StopReason::Length) => {}
            Ok(_) => return,
            Err(e) => return tracing::warn!("task {} report step: {e:#}", task.id),
        }
    }
}

/// What a new worktree could not carry over goes into the progress note; the output of a failed
/// `post_create` hook goes into the thread, ahead of the turn.
async fn started_in(core: &Arc<Core>, task: &Task, ready: &worktree::Ready) {
    if !ready.created {
        return;
    }
    if !ready.notes.is_empty()
        && let Err(e) = progress(core, task.id, &ready.notes.join("; "), None)
    {
        tracing::warn!("task {} note: {e:#}", task.id);
    }
    if let Some(output) = worktree::post_create(core, task.id, &ready.path).await {
        let msg = user(format!(
            "<system-input>\n[post_create] A hook failed after your worktree was made:\n{output}\n</system-input>"
        ));
        if let Err(e) = thread::append_input(core, task.thread_id, &msg, "system") {
            tracing::warn!("task {} post_create: {e:#}", task.id);
        }
    }
}

enum Merge {
    /// The integration is over for this turn; the line (if any) goes into the handover.
    Done(Option<String>),
    /// The task gets this as system input and another turn.
    Back(String),
}

/// Integrates the turn's commits (`worktree::integrate`) and words the result. `sent_back` = how often this
/// turn has gone back to the task already.
async fn integrate_turn(core: &Arc<Core>, id: i64, hold: bool, sent_back: usize) -> Merge {
    use worktree::Outcome;
    let r = match worktree::integrate(core, id, hold).await {
        Ok(Some(r)) => r,
        Ok(None) => return Merge::Done(None),
        Err(e) => return Merge::Done(Some(format!("Not merged: {e:#}."))),
    };
    let (branch, default) = (&r.branch, &r.default_branch);
    let kept = format!("Branch `{branch}` and its worktree are kept");
    let give_up = |state: &str| {
        if let Err(e) = worktree::give_up(core, id, state) {
            tracing::warn!("task {id} merge state: {e:#}");
        }
    };
    let mut line = match r.outcome {
        Outcome::None => String::new(),
        Outcome::Held => format!(
            "Not merged: the sub-agent held the merge (`hold_merge`). Branch `{branch}` has the commits."
        ),
        Outcome::Merged { range, note } => {
            let mut s = format!("Merged into `{default}`: {range}.");
            if let Some(note) = note {
                s.push_str(&format!(
                    " A post_merge hook failed (the merge stays):\n{note}"
                ));
            }
            s
        }
        Outcome::Conflict { files } if sent_back < MERGE_RETRIES => {
            return Merge::Back(format!(
                "[merge] `{default}` has moved, and rebasing your branch onto it conflicts in: {}. Run \
                 `git rebase {default}`, resolve the conflicts, run your checks again, then end your turn.",
                files.join(", ")
            ));
        }
        Outcome::Conflict { files } => {
            give_up("conflict");
            format!(
                "Not merged: rebasing onto `{default}` still conflicts after {MERGE_RETRIES} retries ({}). {kept}.",
                files.join(", ")
            )
        }
        Outcome::HookFailed { name, output } if sent_back < MERGE_RETRIES => {
            return Merge::Back(format!(
                "[merge] The pre_merge hook `{name}` failed:\n{output}\nFix it, commit, then end your turn."
            ));
        }
        Outcome::HookFailed { name, output } => {
            give_up("hook_failed");
            format!(
                "Not merged: the pre_merge hook `{name}` still fails after {MERGE_RETRIES} retries. {kept}.\n{output}"
            )
        }
        Outcome::Blocked(reason) => format!(
            "Not merged (blocked): {reason}. Branch `{branch}` is kept; the end of the task's next turn tries again."
        ),
        Outcome::Stacked => format!(
            "Not merged yet: branch `{branch}` is stacked on a task that waits for its pull request."
        ),
    };
    if r.dirty {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(
            "Uncommitted changes are left in the task's worktree (only commits are merged).",
        );
    }
    Merge::Done((!line.is_empty()).then_some(line))
}

/// Passes the ended turn on. A filed report with decisions goes into the report queue: the owner bot gets
/// nothing and no turn starts. Otherwise the owner bot gets `Task #id "title" status` plus the structured report
/// (or, when none was filed, the truncated final message) as system input. `merge` is the harness's line about
/// the integration of the turn's commits.
fn report(
    core: &Arc<Core>,
    id: i64,
    human: bool,
    filed: Option<reports::Body>,
    merge: Option<String>,
) -> anyhow::Result<()> {
    let t = get(core, id)?;
    let mut text = format!("Task #{} \"{}\" {}", t.id, t.title, t.status);
    if human {
        text.push_str(" (this turn followed a direct instruction from the human)");
    }
    let result = t.result.unwrap_or_else(|| "(no result text)".into());
    match filed {
        Some(mut body) if !body.decisions.is_empty() => {
            if human {
                body.outcome = format!(
                    "(this turn followed a direct instruction from the human) {}",
                    body.outcome
                );
            }
            if let Some(merge) = &merge {
                body.outcome = format!("{}\n(harness) {merge}", body.outcome);
            }
            reports::enqueue(core, id, "report", &body, &result)?;
            return Ok(());
        }
        Some(body) => text.push_str(&format!(
            ".\n{}\nFull final message: task_get {{\"id\": {id}}}.",
            reports::render_body(&body)
        )),
        None if result.chars().count() > REPORT_CHARS => {
            let cut: String = result.chars().take(REPORT_CHARS).collect();
            text.push_str(&format!(
                ".\nResult (truncated; call task_get {{\"id\": {id}}} for the full text):\n{cut}…"
            ));
        }
        None => text.push_str(&format!(".\nResult:\n{result}")),
    }
    if let Some(merge) = merge {
        text.push_str(&format!("\n{merge}"));
    }
    bots::enqueue_system_input(core, t.bot_id, text)
}

fn user(text: String) -> Message {
    Message::User {
        content: vec![Content::Text { text }],
        timestamp: now_ms(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use router::ScriptedLlm;
    use serde_json::json;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::bots::{Bot, BotInput};

    const NOOP: &str = r#"{"ops":[]}"#;

    fn new_bot(core: &Core) -> Bot {
        bots::create(
            core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn new_task(core: &Arc<Core>, bot: &Bot, title: &str) -> Task {
        let input = TaskInput {
            title: title.into(),
            instruction: format!("instruction for {title}"),
            ..Default::default()
        };
        create(core, bot.id, &input).unwrap()
    }

    /// The report step's `task_report` call without decisions; the script needs a closing text after it.
    fn filed(outcome: &str) -> Vec<Content> {
        ScriptedLlm::tool_call(
            "report",
            "task_report",
            json!({"outcome": outcome, "decisions": []}),
        )
    }

    fn status_is(core: &Core, id: i64, want: &str) -> bool {
        get(core, id).unwrap().status == want
    }

    fn bot_inputs(core: &Core, bot: &Bot) -> Vec<String> {
        thread::load_live(core, bot.thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .map(thread::visible_text)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn role_sets_model_and_effort() {
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let make = |role: Option<&str>, model: Option<&str>| {
            let input = TaskInput {
                title: "t".into(),
                instruction: "i".into(),
                role: role.map(Into::into),
                model: model.map(Into::into),
                ..Default::default()
            };
            create(&core, bot.id, &input)
        };
        let t = make(None, None).unwrap();
        assert_eq!(
            (t.role.as_deref(), t.model.as_str(), t.effort),
            (Some("default"), "test/m", None)
        );
        bots::update(
            &core,
            bot.id,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                model_roles: serde_json::from_value(
                    json!({"default": {"effort": "high"}, "fast": {"model": "test/m", "effort": "low"}}),
                )
                .unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let t = make(Some("slow"), None).unwrap();
        assert_eq!(
            (t.role.as_deref(), t.effort.as_deref()),
            (Some("slow"), Some("high"))
        );
        let t = make(Some("fast"), None).unwrap();
        assert_eq!(t.effort.as_deref(), Some("low"));
        let (_, params, _) = prepare(&core, &t, &CancellationToken::new()).unwrap();
        assert_eq!(params.opts.reasoning, Some(router::Effort::Low));
        assert!(make(Some("nope"), None).is_err());
        assert!(make(Some("fast"), Some("test/missing")).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_done_fires_memory_triggers() {
        use crate::memory::{self, NewMemory, Scope, TriggerSpec};
        // Plain text replies only, so it does not matter which turn (task, owner, memory pass) takes which.
        let (core, _llm, _dir) =
            testutil::core((0..12).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Deploy");
        eventually(|| status_is(&core, t.id, "done")).await;
        let trig = |event: &str, action: &str| TriggerSpec {
            target: format!("task:{}", t.id),
            event: event.into(),
            action: action.into(),
        };
        let add = |text: &str, triggers: Vec<TriggerSpec>| {
            memory::add(
                &core,
                Scope::Bot(bot.id),
                &NewMemory {
                    triggers,
                    ..NewMemory::new("pinned", text, "self")
                },
            )
            .unwrap()
        };
        let expire = add("deploy in progress", vec![trig("done", "expire")]);
        let review = add("deploy plan", vec![trig("ended", "review")]);
        let untouched = add("deploy failure notes", vec![trig("failed", "expire")]);

        send(&core, t.id, "once more".into()).unwrap();
        eventually(|| memory::get(&core, expire).unwrap().visibility == "search").await;
        eventually(|| memory::get(&core, review).unwrap().stale).await;
        let m = memory::get(&core, untouched).unwrap();
        assert_eq!((m.visibility.as_str(), m.stale), ("pinned", false));
        assert_eq!(memory::triggers(&core, untouched).unwrap().len(), 1);
        assert!(memory::triggers(&core, expire).unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn usage_limit_holds_the_task_until_the_reset() {
        let (core, _llm, _dir) = testutil::core_limited(
            vec![
                ScriptedLlm::text("Did it"),
                filed("ok"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            1,
            Some(now_ms() + 1_000),
        );
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Write");
        eventually(|| get(&core, t.id).unwrap().limit_wait.is_some()).await;
        let waiting = get(&core, t.id).unwrap();
        assert_eq!(waiting.status, "thinking");
        assert_eq!(waiting.limit_wait.unwrap().window, "5h");
        eventually(|| status_is(&core, t.id, "done")).await;
        let t = get(&core, t.id).unwrap();
        assert_eq!((t.result.as_deref(), t.limit_wait), (Some("Did it"), None));
    }

    fn slots_of(core: &Core) -> Arc<Slots> {
        runtimes().lock().unwrap()[&core_key(core)].slots.clone()
    }

    fn noops(n: usize) -> Vec<Vec<Content>> {
        (0..n).map(|_| ScriptedLlm::text(NOOP)).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn limit_wait_gives_the_slot_back() {
        let (core, _llm, _dir) = testutil::core_limited(noops(40), 1, Some(now_ms() + 1_500));
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        let a = new_task(&core, &bot, "A");
        eventually(|| get(&core, a.id).unwrap().limit_wait.is_some()).await;
        // A waits without its slot, so B runs meanwhile.
        let b = new_task(&core, &bot, "B");
        eventually(|| status_is(&core, b.id, "done")).await;
        assert!(get(&core, a.id).unwrap().limit_wait.is_some());
        eventually(|| status_is(&core, a.id, "done")).await;
        assert_eq!(get(&core, a.id).unwrap().limit_wait, None);
        eventually(|| slots_of(&core).available() == 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn limit_wait_queues_for_a_slot_after_the_reset() {
        let (core, _llm, _dir) = testutil::core_limited(noops(20), 1, Some(now_ms() + 300));
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        let a = new_task(&core, &bot, "A");
        eventually(|| get(&core, a.id).unwrap().limit_wait.is_some()).await;
        let slots = slots_of(&core);
        let none = CancellationToken::new();
        let held = slots.acquire(&none).await.unwrap();
        // The reset passed and every slot is taken: queued, the wait no longer shown.
        eventually(|| status_is(&core, a.id, "queued")).await;
        assert_eq!(get(&core, a.id).unwrap().limit_wait, None);
        assert!(crate::limits::get(&core, a.thread_id).unwrap().is_some());
        drop(held);
        eventually(|| status_is(&core, a.id, "done")).await;
        assert!(crate::limits::get(&core, a.thread_id).unwrap().is_none());
        eventually(|| slots.available() == 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_while_limited_or_requeued_frees_the_slot() {
        // Cancelled during the wait.
        let (core, _llm, _dir) = testutil::core_limited(noops(10), 1, Some(now_ms() + 60_000));
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        let a = new_task(&core, &bot, "A");
        eventually(|| get(&core, a.id).unwrap().limit_wait.is_some()).await;
        let slots = slots_of(&core);
        assert_eq!(slots.available(), 1);
        cancel(&core, a.id).unwrap();
        eventually(|| status_is(&core, a.id, "cancelled")).await;
        eventually(|| crate::limits::get(&core, a.thread_id).unwrap().is_none()).await;
        assert_eq!(slots.available(), 1);

        // Cancelled while queued for the slot after the reset.
        let (core, _llm, _dir) = testutil::core_limited(noops(10), 1, Some(now_ms() + 300));
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        let a = new_task(&core, &bot, "A");
        eventually(|| get(&core, a.id).unwrap().limit_wait.is_some()).await;
        let slots = slots_of(&core);
        let held = slots.acquire(&CancellationToken::new()).await.unwrap();
        eventually(|| status_is(&core, a.id, "queued")).await;
        cancel(&core, a.id).unwrap();
        eventually(|| status_is(&core, a.id, "cancelled")).await;
        eventually(|| crate::limits::get(&core, a.thread_id).unwrap().is_none()).await;
        drop(held);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(slots.available(), 1);
        assert!(status_is(&core, a.id, "cancelled"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resumed_limit_wait_holds_no_slot() {
        let (core, _llm, _dir) = testutil::core(noops(10), 200_000);
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        // Simulate a shutdown while the turn waited for a usage limit.
        let thread_id = thread::create(&core, "task", Some(bot.id)).unwrap();
        thread::append_message(&core, thread_id, &user("go".into())).unwrap();
        let until = now_ms() + 500;
        let id = core
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO tasks(bot_id, thread_id, title, model, status, created_at, updated_at) VALUES (?1, ?2, 't', 'test/m', 'thinking', 1, 1)",
                    params![bot.id, thread_id],
                )?;
                let id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO journal(thread_id, state, updated_at) VALUES (?1, '{}', 1)",
                    [thread_id],
                )?;
                c.execute(
                    "INSERT INTO limit_waits(thread_id, provider, window, resets_at, until, since, error) VALUES (?1, 'test', '5h', ?2, ?2, 1, '')",
                    params![thread_id, until],
                )?;
                Ok(id)
            })
            .unwrap();
        start(core.clone());
        eventually(|| get(&core, id).unwrap().limit_wait.is_some()).await;
        assert!(status_is(&core, id, "thinking"));
        assert_eq!(slots_of(&core).available(), 1);
        eventually(|| status_is(&core, id, "done")).await;
        assert!(crate::limits::get(&core, thread_id).unwrap().is_none());
        eventually(|| slots_of(&core).available() == 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrency_setting_applies_when_saved() {
        let (core, _llm, _dir) = testutil::core_hanging(noops(20), 2);
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        let a = new_task(&core, &bot, "A");
        eventually(|| status_is(&core, a.id, "thinking")).await;
        let b = new_task(&core, &bot, "B");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(status_is(&core, b.id, "queued"));
        // Raised: B starts without a restart.
        core.db.set_setting("max_concurrent_tasks", &2).unwrap();
        apply_concurrency(&core);
        eventually(|| status_is(&core, b.id, "thinking")).await;
        // Lowered below the running count: both keep running, a third one waits for both to end.
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        apply_concurrency(&core);
        let c = new_task(&core, &bot, "C");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(status_is(&core, c.id, "queued"));
        cancel(&core, a.id).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(status_is(&core, c.id, "queued"));
        cancel(&core, b.id).unwrap();
        eventually(|| status_is(&core, c.id, "done")).await;
        assert_eq!(slots_of(&core).max(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sub_agent_runs_and_reports_to_owner() {
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::tool_call(
                    "c1",
                    "task_progress",
                    json!({"note": "halfway", "percent": 50}),
                ),
                ScriptedLlm::text("Did it"),
                // The report step.
                ScriptedLlm::tool_call(
                    "c2",
                    "task_report",
                    json!({"outcome": "Wrote it", "checks": ["tests: 3 passed"], "decisions": []}),
                ),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"), // owner bot turn
                ScriptedLlm::text(NOOP),      // its memory pass
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let mut events = core.events.subscribe();
        let t = new_task(&core, &bot, "Write");
        assert_eq!(t.instruction, "instruction for Write");
        eventually(|| status_is(&core, t.id, "done")).await;

        let t = get(&core, t.id).unwrap();
        assert_eq!((t.note.as_str(), t.percent), ("halfway", Some(50)));
        assert_eq!(t.result.as_deref(), Some("Did it"));
        assert!(t.finished_at.is_some() && t.activity.is_none());
        assert_eq!(list(&core, Some(bot.id), false).unwrap().len(), 0);
        assert_eq!(list(&core, Some(bot.id), true).unwrap().len(), 1);

        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        let report = &bot_inputs(&core, &bot)[0];
        assert!(
            report.contains(&format!("Task #{} \"Write\" done", t.id))
                && report.contains("outcome: Wrote it\nchecks:\n- tests: 3 passed")
                && !report.contains("Did it")
                && !report.contains("human"),
            "{report}"
        );
        eventually(|| llm.seen.lock().unwrap().len() == 6).await;

        let seen = llm.seen.lock().unwrap();
        let system: String = seen[0].system.iter().map(|b| b.text.as_str()).collect();
        assert!(system.contains("sub-agent of Ann"), "{system}");
        let tools: Vec<&str> = seen[0].tools.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            tools,
            [
                "ask",
                "bash",
                "edit",
                "glob",
                "grep",
                "image_generate",
                "memory_get",
                "memory_search",
                "read",
                "task_progress",
                "task_report",
                "web_fetch",
                "web_search",
                "write"
            ]
        );
        let mut changes = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let CoreEvent::TaskChanged { status, .. } = ev {
                changes.push(status);
            }
        }
        assert_eq!(changes.first().map(String::as_str), Some("queued"));
        assert_eq!(changes.last().map(String::as_str), Some("done"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn send_interrupts_and_reopens_finished_task() {
        let (core, llm, _dir) = testutil::core_hanging(
            vec![
                ScriptedLlm::text("second answer"),
                filed("second report"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("ok"),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text("third answer"),
                filed("third report"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("ok"),
                ScriptedLlm::text(NOOP),
            ],
            1,
        );
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Fix");
        eventually(|| status_is(&core, t.id, "thinking")).await;
        send(&core, t.id, "second".into()).unwrap();
        eventually(|| status_is(&core, t.id, "done")).await;
        assert_eq!(
            get(&core, t.id).unwrap().result.as_deref(),
            Some("second answer")
        );
        let texts: Vec<String> = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .map(thread::visible_text)
            .collect();
        // Then the report step: its input, the `task_report` call, the tool result and the closing text.
        assert_eq!(
            texts[..3],
            ["instruction for Fix", "second", "second answer"]
        );
        assert!(texts[3].starts_with(REPORT_STEP), "{}", texts[3]);
        assert_eq!((texts.len(), texts[6].as_str()), (7, "Reported."));
        eventually(|| llm.seen.lock().unwrap().len() == 5).await;
        assert!(bot_inputs(&core, &bot)[0].contains("direct instruction from the human"));

        // The orchestrator reopens the finished task.
        send_as(&core, t.id, "third".into(), false).unwrap();
        eventually(|| bot_inputs(&core, &bot).len() == 2).await;
        let t = get(&core, t.id).unwrap();
        assert_eq!(
            (t.status.as_str(), t.result.as_deref()),
            ("done", Some("third answer"))
        );
        let report = &bot_inputs(&core, &bot)[1];
        assert!(
            report.contains("outcome: third report") && !report.contains("human"),
            "{report}"
        );
        eventually(|| llm.seen.lock().unwrap().len() == 10).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn report_with_decisions_waits_in_the_queue() {
        let decide = |call: &str, outcome: &str| {
            ScriptedLlm::tool_call(
                call,
                "task_report",
                json!({"outcome": outcome, "decisions": [
                    {"id": "db", "question": "Which DB?", "options": ["sqlite", "pg"], "recommended": "sqlite", "reason": "one file"}
                ]}),
            )
        };
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("Need a decision"),
                decide("r1", "Compared stores"),
                ScriptedLlm::text("Reported."),
                // Handed over by the user: the owner bot's turn and its memory pass.
                ScriptedLlm::text("Explained"),
                ScriptedLlm::text(NOOP),
                // The answer reopens the task; it reports again with a decision.
                ScriptedLlm::text("Half done"),
                decide("r2", "Used sqlite"),
                ScriptedLlm::text("Reported."),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Store");
        eventually(|| status_is(&core, t.id, "done")).await;
        let queue = reports::list(&core, Some(bot.id), 0).unwrap();
        assert_eq!(queue.len(), 1);
        let e = &queue[0];
        assert_eq!(
            (
                e.status.as_str(),
                e.kind.as_str(),
                e.task_id,
                e.raw.as_str()
            ),
            ("queued", "report", Some(t.id), "Need a decision")
        );
        assert_eq!(reports::queued_counts(&core).unwrap()[&bot.id], 1);
        // Queuing tells the owner bot nothing and starts no turn.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(bot_inputs(&core, &bot).is_empty());
        assert_eq!(llm.seen.lock().unwrap().len(), 3);

        let taken = reports::hand_over(&core, bot.id, None).unwrap().unwrap();
        assert_eq!((taken.id, taken.status.as_str()), (e.id, "taken"));
        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        let input = &bot_inputs(&core, &bot)[0];
        assert!(
            input.contains("outcome: Compared stores")
                && input.contains("- [db] Which DB?\n  options: sqlite | pg\n  recommended: sqlite\n  reason: one file")
                && input.contains(&format!("task_message {{\"id\": {}", t.id)),
            "{input}"
        );
        assert!(reports::queued_counts(&core).unwrap().is_empty());
        assert!(reports::hand_over(&core, bot.id, None).unwrap().is_none());
        eventually(|| llm.seen.lock().unwrap().len() == 5).await;

        // The task's next report supersedes the taken entry.
        send_as(&core, t.id, "[db] sqlite".into(), false).unwrap();
        eventually(|| reports::queued_counts(&core).unwrap().get(&bot.id) == Some(&1)).await;
        let all = reports::list(&core, Some(bot.id), 5).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].status.as_str(), all[0].raw.as_str()),
            ("queued", "Half done")
        );
        assert_eq!(
            (all[1].id, all[1].status.as_str(), all[1].note.as_str()),
            (
                e.id,
                "resolved",
                format!("superseded by #{}", all[0].id).as_str()
            )
        );
        assert_eq!(bot_inputs(&core, &bot).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_without_task_report_passes_the_final_message_on() {
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("Did it"),
                // Both reminders of the report step go unanswered.
                ScriptedLlm::text("It is done."),
                ScriptedLlm::text("As I said."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Write");
        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        let report = &bot_inputs(&core, &bot)[0];
        assert!(report.contains("done.\nResult:\nDid it\n"), "{report}");
        assert_eq!(get(&core, t.id).unwrap().result.as_deref(), Some("Did it"));
        assert!(reports::list(&core, None, 5).unwrap().is_empty());
        eventually(|| llm.seen.lock().unwrap().len() == 5).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_stops_without_report() {
        let (core, _llm, _dir) = testutil::core_hanging(vec![], 1);
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Slow");
        eventually(|| status_is(&core, t.id, "thinking")).await;
        cancel(&core, t.id).unwrap();
        eventually(|| status_is(&core, t.id, "cancelled")).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let t = get(&core, t.id).unwrap();
        assert!(t.status == "cancelled" && t.finished_at.is_some());
        assert!(bot_inputs(&core, &bot).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrency_cap_keeps_extra_tasks_queued() {
        let (core, _llm, _dir) = testutil::core_hanging(
            vec![
                ScriptedLlm::text("B done"),
                filed("B"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("ok"),
                ScriptedLlm::text(NOOP),
            ],
            1,
        );
        core.db.set_setting("max_concurrent_tasks", &1).unwrap();
        let bot = new_bot(&core);
        let a = new_task(&core, &bot, "A");
        eventually(|| status_is(&core, a.id, "thinking")).await;
        let b = new_task(&core, &bot, "B");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(status_is(&core, b.id, "queued"));
        assert_eq!(list(&core, None, false).unwrap().len(), 2);
        cancel(&core, a.id).unwrap();
        eventually(|| status_is(&core, b.id, "done")).await;
        assert!(status_is(&core, a.id, "cancelled"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_resumes_unfinished_and_fails_stale_tasks() {
        let (core, _llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("resumed"),
                filed("resumed"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("ok"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        // Simulate a shutdown: one task with an unanswered instruction, one `working` with nothing to resume.
        let insert = |status: &str, msgs: &[Message]| {
            let thread_id = thread::create(&core, "task", Some(bot.id)).unwrap();
            for m in msgs {
                thread::append_message(&core, thread_id, m).unwrap();
            }
            core.db
                .with(|c| {
                    c.execute(
                        "INSERT INTO tasks(bot_id, thread_id, title, model, status, created_at, updated_at) VALUES (?1, ?2, 't', 'test/m', ?3, 1, 1)",
                        params![bot.id, thread_id, status],
                    )?;
                    Ok(c.last_insert_rowid())
                })
                .unwrap()
        };
        let pending = insert("thinking", &[user("go".into())]);
        let answered = Message::Assistant {
            content: ScriptedLlm::text("partial"),
            provider: "test".into(),
            model: "m".into(),
            api: "x".into(),
            usage: Default::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 1,
        };
        let stale = insert("working", &[user("go".into()), answered]);
        start(core.clone());
        eventually(|| status_is(&core, pending, "done")).await;
        assert_eq!(
            get(&core, pending).unwrap().result.as_deref(),
            Some("resumed")
        );
        assert!(status_is(&core, stale, "failed"));
    }

    /// A project on a temp repository and a task in it.
    fn project_task(core: &Arc<Core>, bot: &Bot) -> (tempfile::TempDir, Task) {
        let repo = crate::worktree::tests::temp_repo();
        let project = projects::create(core, repo.path().to_str().unwrap(), None, None)
            .unwrap()
            .project;
        let input = TaskInput {
            title: "Edit".into(),
            instruction: "edit the readme".into(),
            project_id: Some(project.id),
            ..Default::default()
        };
        (repo, create(core, bot.id, &input).unwrap())
    }

    fn bash(id: &str, command: &str) -> Vec<Content> {
        ScriptedLlm::tool_call(id, "bash", json!({ "command": command }))
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        worktree::git(dir, args).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conflict_sends_the_task_back_and_then_merges() {
        let (core, llm, _dir) = testutil::core(
            vec![
                // Commits, then waits until the test has moved `main` under it.
                bash(
                    "c1",
                    "echo task > README.md && git commit -qam task && while [ ! -f ../go ]; do sleep 0.05; done",
                ),
                ScriptedLlm::text("Edited"),
                filed("edited the readme"),
                ScriptedLlm::text("Reported."),
                // Sent back with the conflict: resolves it and reports again.
                bash(
                    "c2",
                    "git rebase main; echo both > README.md && git add -A && GIT_EDITOR=true git rebase --continue",
                ),
                ScriptedLlm::text("Resolved"),
                filed("resolved the conflict"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (repo, t) = project_task(&core, &bot);
        let main = repo.path();
        let branch = worktree::branch_name(t.id);
        eventually(|| {
            worktree::git(main, &["rev-list", "--count", &format!("main..{branch}")])
                .is_ok_and(|n| n == "1")
        })
        .await;
        let tree = PathBuf::from(get(&core, t.id).unwrap().worktree.unwrap());
        crate::worktree::tests::sh(main, "echo main > README.md && git commit -qam main");
        std::fs::write(tree.parent().unwrap().join("go"), "").unwrap();

        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        let texts: Vec<String> = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .map(thread::visible_text)
            .collect();
        let back = texts
            .iter()
            .find(|t| t.contains("[merge]"))
            .expect("no conflict input");
        assert!(
            back.starts_with("<system-input>\n[merge] `main` has moved")
                && back.contains("conflicts in: README.md. Run `git rebase main`"),
            "{back}"
        );
        // One handover, after the second try, with the range the harness merged.
        let report = &bot_inputs(&core, &bot)[0];
        let tip = git(main, &["rev-parse", "--short=7", "main"]);
        assert!(
            report.contains("outcome: resolved the conflict")
                && report.contains("\nMerged into `main`: ")
                && report.contains(&format!("..{tip}.")),
            "{report}"
        );
        assert_eq!(
            std::fs::read_to_string(main.join("README.md")).unwrap(),
            "both\n"
        );
        assert_eq!(
            git(main, &["log", "--format=%s", "main"]),
            "task\nmain\ninit"
        );
        // Done, merged, nothing open: the worktree and the branch are gone.
        eventually(|| get(&core, t.id).unwrap().worktree.is_none()).await;
        let t = get(&core, t.id).unwrap();
        assert_eq!(
            (t.status.as_str(), t.merge_state.as_str(), t.branch),
            ("done", "merged", None)
        );
        assert!(!tree.exists());
        eventually(|| llm.seen.lock().unwrap().len() == 10).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conflict_left_unresolved_ends_as_conflict() {
        let mut script = vec![bash(
            "c1",
            "echo task > README.md && git commit -qam task && while [ ! -f ../go ]; do sleep 0.05; done",
        )];
        // The first turn and both retries end without resolving anything.
        for n in 0..=MERGE_RETRIES {
            script.extend([
                ScriptedLlm::text(&format!("Try {n}")),
                filed("gave up"),
                ScriptedLlm::text("Reported."),
            ]);
        }
        script.extend([ScriptedLlm::text("Relayed"), ScriptedLlm::text(NOOP)]);
        let (core, _llm, _dir) = testutil::core(script, 200_000);
        let bot = new_bot(&core);
        let (repo, t) = project_task(&core, &bot);
        let main = repo.path();
        let branch = worktree::branch_name(t.id);
        eventually(|| {
            worktree::git(main, &["rev-list", "--count", &format!("main..{branch}")])
                .is_ok_and(|n| n == "1")
        })
        .await;
        let tree = PathBuf::from(get(&core, t.id).unwrap().worktree.unwrap());
        crate::worktree::tests::sh(main, "echo main > README.md && git commit -qam main");
        std::fs::write(tree.parent().unwrap().join("go"), "").unwrap();

        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        let report = &bot_inputs(&core, &bot)[0];
        assert!(
            report.contains(
                "Not merged: rebasing onto `main` still conflicts after 2 retries (README.md)."
            ) && report.contains(&format!("Branch `{branch}` and its worktree are kept")),
            "{report}"
        );
        let t = get(&core, t.id).unwrap();
        assert_eq!(
            (t.status.as_str(), t.merge_state.as_str()),
            ("done", "conflict")
        );
        assert!(tree.exists());
        assert_eq!(git(main, &["log", "--format=%s", "main"]), "main\ninit");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hold_merge_and_the_main_checkout_guard() {
        let repo = crate::worktree::tests::temp_repo();
        let main = repo.path().canonicalize().unwrap();
        let (core, llm, _dir) = testutil::core(
            vec![
                bash(
                    "c1",
                    "echo x > a.txt && git add -A && git commit -qm a && pwd",
                ),
                bash("c2", &format!("cat {}/README.md", main.display())),
                ScriptedLlm::text("Done"),
                ScriptedLlm::tool_call(
                    "report",
                    "task_report",
                    json!({"outcome": "experiment, do not merge", "decisions": [], "hold_merge": true}),
                ),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let project = projects::create(&core, main.to_str().unwrap(), None, None)
            .unwrap()
            .project;
        let input = TaskInput {
            title: "Try".into(),
            instruction: "try it".into(),
            project_id: Some(project.id),
            ..Default::default()
        };
        let t = create(&core, bot.id, &input).unwrap();
        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        let branch = worktree::branch_name(t.id);
        let report = &bot_inputs(&core, &bot)[0];
        assert!(
            report.contains(&format!(
                "Not merged: the sub-agent held the merge (`hold_merge`). Branch `{branch}` has the commits."
            )),
            "{report}"
        );
        let t = get(&core, t.id).unwrap();
        assert_eq!(
            (t.merge_state.as_str(), t.branch.as_deref()),
            ("held", Some(branch.as_str()))
        );
        assert!(!main.join("a.txt").exists());
        assert_eq!(git(&main, &["log", "--format=%s", &branch]), "a\ninit");
        // Held: the worktree stays for the next turn.
        let tree = t.worktree.unwrap();
        assert!(std::path::Path::new(&tree).join("a.txt").exists());

        let seen = llm.seen.lock().unwrap();
        // The prompt names the worktree, the branch and the rules.
        let system: String = seen[0].system.iter().map(|b| b.text.clone()).collect();
        assert!(
            system.contains(&format!("Your working directory is {tree}."))
                && system.contains(&format!(
                    "a git worktree of project {}, on branch `{branch}`, cut from `main` at ",
                    project.name
                ))
                && system.contains(&format!(
                    "Do not touch the main checkout {}",
                    main.display()
                ))
                && system.contains("fast-forwards `main` to it")
                && system.contains("`hold_merge`"),
            "{system}"
        );
        // `bash` ran in the worktree and refused the command that names the main checkout.
        let results = serde_json::to_string(&seen[2].messages).unwrap();
        assert!(results.contains(&format!("{tree}\\n")), "{results}");
        assert!(
            results.contains(&format!(
                "Not run: the command names the main checkout {}",
                main.display()
            )),
            "{results}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_without_isolation_reads_the_main_checkout() {
        let (core, llm, _dir) = testutil::core(noops(6), 200_000);
        let bot = new_bot(&core);
        let repo = crate::worktree::tests::temp_repo();
        let project = projects::create(&core, repo.path().to_str().unwrap(), None, None)
            .unwrap()
            .project;
        // ponytail: `task_create` has no `worktree: false` yet (T1), so the row is written here and resumed.
        let thread_id = thread::create(&core, "task", Some(bot.id)).unwrap();
        thread::append_message(&core, thread_id, &user("read it".into())).unwrap();
        let id = core
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO tasks(bot_id, thread_id, project_id, isolation, title, model, status, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'none', 'Read', 'test/m', 'queued', 1, 1)",
                    params![bot.id, thread_id, project.id],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();
        start(core.clone());
        let t = get(&core, id).unwrap();
        eventually(|| status_is(&core, t.id, "done")).await;
        let t = get(&core, t.id).unwrap();
        assert_eq!(
            (t.worktree, t.branch, t.merge_state.as_str()),
            (None, None, "none")
        );
        let seen = llm.seen.lock().unwrap();
        let system: String = seen[0].system.iter().map(|b| b.text.clone()).collect();
        assert!(
            system.contains(&format!("Your working directory is {}.", project.path))
                && system.contains("do not change files in it"),
            "{system}"
        );
    }
}
