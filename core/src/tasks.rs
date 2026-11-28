//! OWNER: TaskCore. Sub-agent tasks a bot (the orchestrator) delegates, and their runtime.
//!
//! Each task has one `task` thread (`threads.bot_id` = owner) and one queue. Messages (from the human in the
//! UI or from the orchestrator) interrupt the running turn and run next, reopening a finished task. At most
//! `max_concurrent_tasks` (default 4) turns run at once; the rest stay `queued`. When a turn ends (done or
//! failed, not cancelled or interrupted), the report step asks the sub-agent for a structured report
//! (`task_report`). A report without decisions goes to the owner bot as system input and starts its turn; one
//! with decisions becomes a report card in the owner bot's chat (`reports.rs`) and starts nothing.
//!
//! Status: `queued` → `thinking` (request streaming) / `working` (tools running) → `done` | `failed` | `cancelled`.
//! A turn refused by a usage limit stays `thinking` with `limit_wait` set until the window resets (`limits.rs`).
//! It gives its concurrency slot back while it waits and takes one again before the request (`queued` while all
//! slots are in use). `max_concurrent_tasks` applies when saved (`apply_concurrency`).
//!
//! A task with a project works in its own git worktree (`worktree.rs`): made when its first turn starts,
//! and after the report step the harness rebases its branch and fast-forwards the default branch to it
//! (`integrate_turn`), before the handover. A rebase conflict sends the task back into another turn, at most
//! `MERGE_RETRIES` times. With the scope check on (`scope::CHECK_KEY`), a branch that changes files outside
//! the task's scope (`scope.rs`) is not merged: the turn's report becomes a report card that asks the user
//! (`reports::hold_for_scope`); off (the default), it is merged and the handover lists those files. The line
//! about the integration is added to the handover.
//! `worktree: false` (`isolation = none`) runs it in the project's main checkout instead. `move_to`
//! (`task_move`) moves a task to another project or out of one; `merge` (`task_merge`) integrates a finished
//! task's branch again.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use ioti_router::{Content, Context, Event, Message, StopReason, StreamOptions};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx};
use crate::scope::{Change, Scope};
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
    /// Branch the task is rebased onto when it is not the default one (stacked on a task's branch, 8.3).
    pub base_ref: Option<String>,
    /// Tip of the default branch after the last integration.
    pub merged_sha: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskInput {
    pub title: String,
    /// What the work is for and what it is.
    pub goal: String,
    /// What the task may change and what must stay as it is.
    pub scope: Scope,
    /// The observable results that make the work done.
    pub acceptance: String,
    /// How open the problem is: the fix or design is given, or which choices are left to the sub-agent.
    pub solution_space: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Model role (`roles.rs`): sets model and effort. An explicit `model` overrides the role's model.
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub project_id: Option<i64>,
    /// With a project: false works in its main checkout (`isolation = none`, read-only work). Default true.
    #[serde(default)]
    pub worktree: Option<bool>,
    /// Skills the sub-agent is told to read before it starts (design-skills 5.3): names it sees.
    #[serde(default)]
    pub skills: Vec<String>,
}

impl TaskInput {
    /// Err: one of the four parts of the instruction is empty, or a scope glob cannot be used. `worktree`:
    /// the task's commits are merged, so the scope must name the files it may change.
    fn validate(&self, worktree: bool) -> anyhow::Result<()> {
        for (name, text) in [
            ("goal", &self.goal),
            ("scope.invariants", &self.scope.invariants),
            ("acceptance", &self.acceptance),
            ("solution_space", &self.solution_space),
        ] {
            anyhow::ensure!(!text.trim().is_empty(), "`{name}` is empty");
        }
        anyhow::ensure!(
            !worktree || !self.scope.paths.is_empty(),
            "`scope.paths` is empty: name the files the task may change as globs (the harness checks the \
             task's branch against them before it merges)"
        );
        self.scope.validate()
    }

    /// The instruction as the sub-agent gets it: the four parts under their headings. `checked`: the scope
    /// check is on (`scope::CHECK_KEY`), so a change outside the globs holds the merge.
    pub fn instruction(&self, checked: bool) -> String {
        let scope = &self.scope;
        let list = |globs: &[String]| {
            globs
                .iter()
                .map(|g| format!("- `{}`\n", g.trim()))
                .collect::<String>()
        };
        let mut s = format!("# Goal\n{}\n\n# Scope and invariants\n", self.goal.trim());
        if !scope.paths.is_empty() || !scope.may_delete.is_empty() {
            s.push_str(&format!(
                "You may add or change only files that match these globs (relative to the repository root):\n{}",
                list(&scope.paths)
            ));
            if scope.may_delete.is_empty() {
                s.push_str("You may delete no file.\n");
            } else {
                s.push_str(&format!(
                    "You may delete only files that match:\n{}",
                    list(&scope.may_delete)
                ));
            }
            s.push_str(if checked {
                "The harness checks your branch against these globs before it merges: a change outside them \
                 holds the merge until the user decides. When the work needs a file outside them, leave the \
                 file alone and report it as a decision.\n\n"
            } else {
                "The harness merges your branch and tells the orchestrator which files it changes outside \
                 these globs. When the work needs a file outside them, leave the file alone and report it as a \
                 decision.\n\n"
            });
        }
        s.push_str(&format!(
            "Invariants:\n{}\n\n# Acceptance\n{}\n\n# Solution space\n{}",
            scope.invariants.trim(),
            self.acceptance.trim(),
            self.solution_space.trim()
        ));
        s
    }
}

#[cfg(test)]
impl TaskInput {
    /// A complete instruction whose scope allows every change (no deletion).
    pub(crate) fn brief(title: &str, goal: &str) -> TaskInput {
        TaskInput {
            title: title.into(),
            goal: goal.into(),
            scope: Scope {
                paths: vec!["**".into()],
                may_delete: Vec::new(),
                invariants: "none".into(),
            },
            acceptance: "done".into(),
            solution_space: "one fix".into(),
            ..Default::default()
        }
    }
}

const SELECT: &str = "SELECT id, bot_id, thread_id, project_id, title, model, status, note, percent, created_at, updated_at, finished_at, role, effort, isolation, worktree, branch, base_sha, merge_state, integrate, base_ref, merged_sha, pr_number, pr_url FROM tasks";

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
        base_ref: r.get(20)?,
        merged_sha: r.get(21)?,
        pr_number: r.get(22)?,
        pr_url: r.get(23)?,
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
    input.validate(input.project_id.is_some() && input.worktree != Some(false))?;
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
        !found.as_ref().is_some_and(|m| m.is_judge()),
        "`{model}` is a judge-only model (typed judgements, no text); tasks need a chat role"
    );
    anyhow::ensure!(
        !found.is_some_and(|m| m.is_image()),
        "`{model}` is an image model; tasks need a chat role (generate images with `image_generate`)"
    );
    if let Some(pid) = input.project_id {
        projects::get(core, pid)?;
    }
    anyhow::ensure!(
        input.project_id.is_some() || input.worktree != Some(false),
        "`worktree: false` needs a project: without one the task works in your workspace"
    );
    let instruction = with_skills(
        core,
        crate::skills::View {
            bot: Some(bot_id),
            project: input.project_id,
        },
        &input.skills,
        &input.instruction(crate::scope::checked(core)),
    )?;
    let isolation = if input.worktree == Some(false) {
        "none"
    } else {
        "worktree"
    };
    let (id, thread_id) = core.db.with(|c| {
        let tx = c.transaction()?;
        let now = now_ms();
        tx.execute(
            "INSERT INTO threads(bot_id, created_at) VALUES (?1, ?2)",
            params![bot_id, now],
        )?;
        let thread_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO tasks(bot_id, thread_id, project_id, isolation, title, model, role, effort, scope, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![bot_id, thread_id, input.project_id, isolation, title, model, role, effort, serde_json::to_string(&input.scope)?, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok((id, thread_id))
    })?;
    thread::append_input(core, thread_id, &user(instruction), "bot")?;
    emit(core, id, bot_id, "queued");
    handle(core, id, bot_id).send(Input::Start)?;
    get(core, id)
}

/// The first message of a task given `skills`: a line naming them to read first, then the instruction. Only
/// the names: the sub-agent reads them with `skill`, so the reads are counted. An unknown or switched-off name
/// is refused.
fn with_skills(
    core: &Core,
    view: crate::skills::View,
    names: &[String],
    instruction: &str,
) -> anyhow::Result<String> {
    let mut names: Vec<&str> = names
        .iter()
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .collect();
    names.dedup();
    if names.is_empty() {
        return Ok(instruction.to_string());
    }
    let mut list = Vec::new();
    for name in &names {
        let s = crate::skills::find(core, view, name).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            !s.disabled,
            "the skill `{name}` is switched off by the user"
        );
        // The name the skill has now, when it was asked for by one it had before (design-skills 7.8).
        list.push(format!("`{}`", s.name));
    }
    Ok(format!(
        "{SKILLS_LEAD}{}.\n\n{instruction}",
        list.join(", ")
    ))
}

const SKILLS_LEAD: &str = "Before you start, read these skills with `skill`: ";

/// A skill was renamed (design-skills 7.8): the tasks that have not started yet and were told to read it under
/// its old name `old` (`task_create`'s `skills`) are told the new one. Only the line `with_skills` wrote.
pub(crate) fn skill_renamed(
    core: &Core,
    renamed: &crate::skills::Skill,
    old: &str,
) -> anyhow::Result<()> {
    use crate::skills::Scope;
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT e.id, e.body, t.bot_id, t.project_id FROM tasks t
               JOIN events e ON e.id = (SELECT MIN(id) FROM events WHERE thread_id = t.thread_id AND kind = 'message')
              WHERE t.status = 'queued' AND t.started_at IS NULL",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (event, body, bot, project) in rows {
            let seen = match renamed.scope() {
                Scope::All => true,
                Scope::Bot(id) => id == bot,
                Scope::Project(id) => Some(id) == project,
            };
            let Ok(Message::User { mut content, timestamp }) = serde_json::from_str::<Message>(&body)
            else {
                continue;
            };
            let Some(Content::Text { text }) = content.first_mut() else {
                continue;
            };
            let Some((line, rest)) = text
                .strip_prefix(SKILLS_LEAD)
                .and_then(|t| t.split_once('\n'))
            else {
                continue;
            };
            let (was, now) = (format!("`{old}`"), format!("`{}`", renamed.name));
            if !seen || !line.contains(&was) {
                continue;
            }
            *text = format!("{SKILLS_LEAD}{}\n{rest}", line.replace(&was, &now));
            c.execute(
                "UPDATE events SET body = ?2 WHERE id = ?1",
                params![event, serde_json::to_string(&Message::User { content, timestamp })?],
            )?;
        }
        Ok(())
    })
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

/// The skills a task sees: its bot's, plus its project's (design-skills 5.2).
fn skill_view(t: &Task) -> crate::skills::View {
    crate::skills::View {
        bot: Some(t.bot_id),
        project: t.project_id,
    }
}

/// `send` with the source: `human` = from the UI, else from the orchestrator (`task_message`).
///
/// A finished task is `queued` again before this returns, not when its next turn picks the message up: the
/// clean-up (`worktree::settle`, `sweep_stale`) only takes a finished task's worktree, so a worktree the task
/// is about to use again is never removed and made again (task #77: the message and the queue entry's
/// resolve came in the same millisecond).
///
/// A human message that invokes a skill (`/skill:<name>`, `slash.rs`) gets the skill in front of it.
pub(crate) fn send_as(core: &Arc<Core>, id: i64, text: String, human: bool) -> anyhow::Result<()> {
    anyhow::ensure!(!text.trim().is_empty(), "message is empty");
    let t = get(core, id)?;
    let text = match human.then(|| crate::slash::parse_in(core, skill_view(&t), &text, false)) {
        Some(Some(crate::slash::Command::Skill(name, _))) => {
            crate::slash::expand(core, skill_view(&t), Some(t.thread_id), name, &text)
                .map_err(anyhow::Error::msg)?
        }
        _ => text,
    };
    let h = handle(core, id, t.bot_id);
    // The turn lock orders this against the status writes of the running turn: before its end writes
    // `done`, the cancel below keeps it from writing; after, the status read here is the finished one.
    let turn = h.turn.lock().unwrap();
    turn.cancel();
    let origin = if human { "human" } else { "bot" };
    h.send(Input::Message { text, origin })?;
    if !is_active(&status(core, id)?) {
        set_status(core, id, t.bot_id, "queued")?;
    }
    Ok(())
}

/// `task_report`: keeps the structured report of the running turn until the turn ends (`report`). The local
/// images it shows are copied into the app's data folder now, while they still exist (`report_images`).
pub(crate) fn file_report(core: &Core, id: i64, body: reports::Body) -> anyhow::Result<()> {
    let h = lookup(core, id).ok_or_else(|| anyhow::anyhow!("task {id} is not running"))?;
    // Only the harness says what is out of scope.
    let mut body = reports::Body {
        out_of_scope: Vec::new(),
        ..body
    };
    crate::report_images::localize(core, get(core, id)?.thread_id, &mut body)?;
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

/// Where `task_move` sends a task.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Move {
    /// None: the owner bot's workspace.
    pub project_id: Option<i64>,
    /// With a project: false works in its main checkout. None keeps the task's setting.
    pub worktree: Option<bool>,
}

/// The owner bot's workspace, where a task without a project works.
fn workspace(core: &Core, bot_id: i64) -> PathBuf {
    core.data_dir.join("bots").join(bot_id.to_string())
}

/// Where the task's next turn works (its worktree is made then, at `worktree::path_for`).
fn cwd_of(core: &Core, t: &Task) -> anyhow::Result<PathBuf> {
    Ok(match t.project_id {
        Some(pid) if t.isolation == "worktree" => t
            .worktree
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| worktree::path_for(core, pid, t.id)),
        Some(pid) => PathBuf::from(projects::get(core, pid)?.path),
        None => workspace(core, t.bot_id),
    })
}

/// `task_move` (design 4.2): moves the task to another project or, with `project_id` None, to the owner
/// bot's workspace. Refused while its worktree has uncommitted changes or its branch unmerged commits.
/// A running turn is interrupted and the task goes on in the new place; a finished task moves now and
/// works there when it reopens. Returns the new working directory and whether a turn was interrupted.
pub(crate) fn move_to(core: &Arc<Core>, id: i64, to: Move) -> anyhow::Result<(PathBuf, bool)> {
    let t = get(core, id)?;
    if let Some(pid) = to.project_id {
        let p = projects::get(core, pid)?;
        anyhow::ensure!(
            p.archived_at.is_none(),
            "project {} is archived (project_update archived false brings it back)",
            p.name
        );
    }
    anyhow::ensure!(
        to.project_id.is_some() || to.worktree != Some(false),
        "`worktree: false` needs a project"
    );
    let isolation = isolation_after(&t, &to);
    anyhow::ensure!(
        to.project_id != t.project_id || isolation != t.isolation,
        "task #{id} already works there"
    );
    // Checked before the turn is interrupted, so a refused move leaves a running task alone.
    worktree::check_release(core, id)?;
    if let Some(h) = lookup(core, id) {
        let turn = h.turn.lock().unwrap();
        if is_active(&status(core, id)?) {
            turn.cancel();
            h.send(Input::Move(to.clone()))?;
            let planned = Task {
                project_id: to.project_id,
                isolation: isolation.into(),
                worktree: None,
                ..t
            };
            return Ok((cwd_of(core, &planned)?, true));
        }
    }
    let text = apply_move(core, id, &to)?;
    thread::append_input(core, t.thread_id, &user(text), "system")?;
    Ok((cwd_of(core, &get(core, id)?)?, false))
}

fn isolation_after(t: &Task, to: &Move) -> &'static str {
    match to.worktree {
        Some(false) => "none",
        Some(true) => "worktree",
        None if t.isolation == "none" && to.project_id.is_some() => "none",
        None => "worktree",
    }
}

/// Gives up the old worktree, rewrites the task's place and drops its frozen prefix (it names the working
/// directory, so the next request renders it again and misses the prompt cache once). Returns the system
/// input that tells the task.
fn apply_move(core: &Core, id: i64, to: &Move) -> anyhow::Result<String> {
    worktree::release(core, id)?;
    let t = get(core, id)?;
    let isolation = isolation_after(&t, to);
    core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE tasks SET project_id = ?2, isolation = ?3, worktree = NULL, branch = NULL, base_sha = NULL,
               base_ref = NULL, merge_state = 'none', merged_sha = NULL, integrate = NULL, pr_number = NULL,
               pr_url = NULL, updated_at = ?4
             WHERE id = ?1",
            params![id, to.project_id, isolation, now_ms()],
        )?;
        tx.execute(
            "DELETE FROM prefix_snapshots WHERE thread_id = ?1",
            [t.thread_id],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    emit(core, id, t.bot_id, &t.status);
    let t = get(core, id)?;
    let cwd = cwd_of(core, &t)?;
    let place = match t.project_id {
        Some(pid) => {
            let p = projects::get(core, pid)?;
            if isolation == "worktree" {
                format!(
                    "project {}, in a new git worktree of its own (made when your next turn starts)",
                    p.name
                )
            } else {
                format!(
                    "the main checkout of project {} (read it, do not change it)",
                    p.name
                )
            }
        }
        None => "no project (the workspace of the bot that owns this task)".into(),
    };
    Ok(format!(
        "<system-input>\n[task_move] This task was moved to {place}. Your working directory is now {}; \
         paths from before the move no longer apply, and the rules for the new place are in your system \
         prompt.\n</system-input>",
        cwd.display()
    ))
}

/// `task_merge`: integrates a finished task's branch again (held, conflict, hook_failed, blocked, or the
/// commits of a failed turn). `integrate` (`local` or `pr`) first changes how this task integrates.
/// Returns the line for the bot.
pub(crate) async fn merge(
    core: &Arc<Core>,
    id: i64,
    integrate: Option<&str>,
) -> anyhow::Result<String> {
    let t = get(core, id)?;
    anyhow::ensure!(
        t.project_id.is_some(),
        "task #{id} has no project, so it has nothing to merge"
    );
    anyhow::ensure!(
        t.isolation == "worktree",
        "task #{id} works in the main checkout without a branch, so it has nothing to merge"
    );
    anyhow::ensure!(
        !is_active(&t.status),
        "task #{id} is running; the end of its turn merges it"
    );
    if let Some(way) = integrate {
        anyhow::ensure!(
            projects::INTEGRATE.contains(&way),
            "integrate must be one of {:?}",
            projects::INTEGRATE
        );
        core.db.with(|c| {
            c.execute(
                "UPDATE tasks SET integrate = ?2 WHERE id = ?1",
                params![id, way],
            )?;
            Ok(())
        })?;
    }
    // ponytail: GH1 re-requests the auto-merge of an open pull request, GH2 restacks; call sites only.
    match t.merge_state.as_str() {
        "pr_open" => {
            return Ok(format!(
                "Task #{id} waits for its pull request; asking for its auto-merge again is not available yet."
            ));
        }
        "stacked" => {
            return Ok(format!(
                "Task #{id} is stacked on a task that waits for its pull request; restacking is not available yet."
            ));
        }
        _ => {}
    }
    anyhow::ensure!(
        t.worktree.is_some() || t.branch.is_some(),
        "task #{id} has no branch left, so it has nothing to merge"
    );
    // A worktree removed with its branch kept (a stale task's) is made again from the branch.
    // ponytail: that clones `target` again just to rebase; a rebase without a worktree would do.
    {
        let core = core.clone();
        tokio::task::spawn_blocking(move || worktree::ensure(&core, id)).await??;
    }
    let line = match worktree::integrate(core, id, false).await? {
        Some(r) => match describe(core, id, r, None) {
            Merge::Done(Some(line)) => line,
            Merge::Done(None) => {
                format!("Nothing to merge: the branch of task #{id} has no new commits.")
            }
            Merge::OutOfScope(line, files) => {
                reports::ask_scope(core, id, files)?;
                line
            }
            Merge::Back(_) => unreachable!("describe never sends a task_merge back"),
        },
        None => anyhow::bail!("task #{id} has no worktree"),
    };
    if let Err(e) = worktree::settle(core, id) {
        tracing::warn!("task {id} worktree clean-up: {e:#}");
    }
    Ok(line)
}

/// App start: resumes tasks interrupted by the last shutdown; active tasks with nothing to resume fail.
pub fn start(core: Arc<Core>) {
    if let Err(e) = crate::skills_review::sweep(&core) {
        tracing::warn!("skill review sweep: {e:#}");
    }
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
            .map(|(_, m)| crate::turns::needs_model(&m))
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
    /// `task_move` of a running task: applied here, once the interrupted turn has ended.
    Move(Move),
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
            core.spawn(queue(Arc::downgrade(core), id, h.clone(), slots, rx));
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
    let thread_id = get(core, id)?.thread_id;
    let mut messages = false;
    for input in batch {
        match input {
            Input::Message { text, origin } => {
                thread::append_input(core, thread_id, &user(text), origin)?;
                h.human.store(origin == "human", Ordering::SeqCst);
                messages = true;
            }
            Input::Move(to) => {
                let text = apply_move(core, id, &to).unwrap_or_else(|e| {
                    format!(
                        "<system-input>\n[task_move] The task was to move, but that was refused: {e:#}. \
                         You keep working where you were.\n</system-input>"
                    )
                });
                thread::append_input(core, thread_id, &user(text), "system")?;
                messages = true;
            }
            Input::Start => {}
        }
    }
    let task = get(core, id)?;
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
        Err(e) => Err(e.context("the turn did not start: the task's worktree could not be made")),
    };
    let mut merge = None;
    let mut out_of_scope = None;
    // The difficulty judgement of a turn that ends done (design-skills 6.2, 6.3) and whether its integration
    // stumbled; both go into `task_turns` at the end.
    let mut judged = None;
    let mut merge_trouble = false;
    let (result, ran) = match prepared {
        Ok((mut ctx, mut params, needs_model)) => {
            if needs_model {
                let (extra, vault) = tokio::select! {
                    _ = cancel.cancelled() => (Vec::new(), None),
                    extra = crate::mcp_config::configured(core, task.bot_id, task.project_id) => extra,
                };
                if let Some(text) = vault {
                    ctx.system
                        .push(ioti_router::SystemBlock { text, cache: None });
                }
                ctx.tools.extend(agent::tool_defs(&extra));
                params.tools.extend(extra);
            }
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
                    let filed = h.filed.lock().unwrap().clone();
                    // Once per turn, on its first report: after the report, before the integration (7.7) and
                    // so before the compaction at the turn's end, which would take the conversation away.
                    if sent_back == 0 {
                        judged = crate::skills::judge(core, &task, filed.as_ref())
                            .inspect_err(|e| tracing::warn!("task {id} skill judgement: {e:#}"))
                            .ok()
                            .flatten();
                        if let Some(j) = judged.as_ref().filter(|j| j.review) {
                            let _ = set_turn_status(
                                core,
                                h,
                                &cancel,
                                "working",
                                Some("skill review".into()),
                            );
                            let turn = crate::skills_review::Turn {
                                task: &task,
                                ctx: &ctx,
                                params: &params,
                                report: filed.as_ref(),
                                judgement: j,
                            };
                            crate::skills_review::after_turn(core, turn).await;
                            if cancel.is_cancelled() {
                                break r;
                            }
                        }
                    }
                    let hold = filed.as_ref().is_some_and(|b| b.hold_merge);
                    let integrated = integrate_turn(core, id, hold, sent_back).await;
                    merge_trouble |= matches!(integrated, Merge::Back(_))
                        || get(core, id).is_ok_and(|t| {
                            matches!(t.merge_state.as_str(), "conflict" | "hook_failed")
                        });
                    match integrated {
                        Merge::Done(line) => {
                            merge = line;
                            break r;
                        }
                        Merge::OutOfScope(line, files) => {
                            merge = Some(line);
                            out_of_scope = Some(files);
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
        // A turn that went on and failed after its report is not reviewed (6.2).
        let judged = judged.filter(|_| status == "done");
        if let Err(e) =
            crate::skills::record_turn(core, &task, status, merge_trouble, judged.as_ref())
        {
            tracing::warn!("task {id} turn record: {e:#}");
        }
        let filed = h.filed.lock().unwrap().take();
        report(
            core,
            id,
            status,
            h.human.load(Ordering::SeqCst),
            filed,
            merge,
            out_of_scope,
        )?;
    }
    if let Err(e) = worktree::settle(core, id).and_then(|_| worktree::sweep_stale(core)) {
        tracing::warn!("task {id} worktree clean-up: {e:#}");
    }
    if let Some((ctx, p)) = ran
        && let Err(e) = compaction::maybe_compact(
            core,
            task.thread_id,
            &p.model,
            &ctx,
            &p.opts,
            &p.attribution,
        )
        .await
    {
        tracing::warn!("task {id} compaction failed: {e:#}");
    }
    Ok(())
}

/// Sub-agent prefix: whom it works for and how to report, USER.md (the report card is written for the user),
/// the owner's role, and the epoch's summary. No SOUL.md: that is the bot's own.
fn task_prefix(
    core: &Core,
    bot: &bots::Bot,
    task: &Task,
    cwd: &std::path::Path,
) -> anyhow::Result<prefix::Prefix> {
    prefix::frozen(core, task.thread_id, || {
        let (summary, _) = thread::load_live(core, task.thread_id)?;
        let name = &bot.name;
        let mut s = format!(
            "You are a sub-agent of {name}, working on task #{} \"{}\". {name} delegated this task to you; \
             work only on it. Your working directory is {}.\n\
             Messages in this thread come from {name} or directly from the user; follow the latest instruction.\n\
             Report progress with `task_progress` at meaningful milestones (a short note, optionally a percent).\n\
             Your final message is the task result {name} reads: be thorough and careful rather than terse; length is fine when it helps \
             clarity (outcome, changed files, what is left undone).\n\
             After your final message the harness asks you for a structured report (`task_report`): outcome, \
             commits, files, checks, risks, and every decision only the user can make, each with options and your \
             recommendation. With decisions, the user sees your `explanation` as a report card and the decisions as \
             its answer form, exactly as you write them, and their answers come back to you as a message (this \
             task is reopened if it has finished). So write the explanation, the questions, the options and the \
             reasons for the user, understandable without knowing your work. They MUST be written in the user's \
             language as USER.md below gives it (for example Japanese), and NEVER in English when USER.md names \
             another language, even though this prompt, the task and your work are in English; follow the writing \
             rules in USER.md. Anything that needs the user's answer (a question, a \
             choice, a confirmation, a request for their opinion) MUST be a decision; NEVER ask it or invite it in \
             the explanation, the outcome or your final message. No decisions means no question to the user at \
             all. Do not ask what USER.md or ordinary judgement already settles: decide it yourself and say why. \
             A decision you need before you can finish goes to `report` instead (the same card and the same rules); \
             it does not block, so continue with what you can do meanwhile, or end your turn if nothing is left.",
            task.id,
            task.title,
            cwd.display()
        );
        if let Some(pid) = task.project_id {
            s.push_str("\n\n");
            s.push_str(&project_rules(core, task, &projects::get(core, pid)?));
        }
        if !bot.role_prompt.trim().is_empty() {
            s.push_str(&format!("\n\n# {name}'s role (context)\n\n"));
            s.push_str(bot.role_prompt.trim());
        }
        let (skill_list, listed) = crate::skills::render_section(
            core,
            crate::skills::View {
                bot: Some(bot.id),
                project: task.project_id,
            },
        );
        let sections = vec![
            ("system".into(), s),
            (
                "user".into(),
                crate::persona::render_user(&crate::persona::read_user(core)),
            ),
            ("skills".into(), skill_list),
            (
                "history".into(),
                summary
                    .map(|s| format!("# Summary of the work so far\n\n{s}"))
                    .unwrap_or_default(),
            ),
        ];
        Ok((sections, listed))
    })
}

/// What a task in a project must know about its checkout (design-projects 5.2 and 5.3).
fn project_rules(core: &Core, task: &Task, p: &projects::Project) -> String {
    let (name, main, default) = (&p.name, &p.path, &p.default_branch);
    let Some(branch) = task.branch.as_deref().filter(|_| task.worktree.is_some()) else {
        return format!(
            "# Project {name}\n\n\
             Your working directory is the main checkout of project {name}. Other tasks and the user share it: \
             read it, do not change files in it."
        );
    };
    let sha: String = task
        .base_sha
        .iter()
        .flat_map(|s| s.chars().take(7))
        .collect();
    let how = if task.integrate.as_deref().unwrap_or(&p.integrate) == "pr" {
        format!("pushes it and opens a pull request against `{default}`")
    } else {
        format!("fast-forwards `{default}` to it")
    };
    let mut s = format!(
        "# Project {name}\n\n\
         Your working directory is a git worktree of project {name}, on branch `{branch}`, cut from `{default}` at {sha}.\n\
         - Commit your work to this branch. Do not switch branches and do not push.\n\
         - Do not touch the main checkout {main}: other tasks and the user work there. Use relative paths; \
         `bash` refuses commands that name it.\n\
         - When your turn ends, the harness rebases this branch onto `{default}` and {how}. To keep a turn's \
         commits from being integrated, set `hold_merge` to true in `task_report` and say why in the outcome.\n\
         - Before it integrates, the harness checks the files your branch changes against the scope of your \
         instruction. A change or deletion outside it holds the merge until the user decides."
    );
    let hooks = worktree::pre_merge_hooks(core, p.id);
    if !hooks.is_empty() {
        s.push_str(
            "\n- Before it integrates, the harness runs these pre_merge hooks in the worktree. A failure comes \
             back to you with the output and nothing is integrated, so run them yourself before you end:",
        );
        for (name, command) in hooks {
            s.push_str(&format!("\n  - {name}: `{command}`"));
        }
    }
    let carried = worktree::carry_paths(p);
    if !carried.is_empty() {
        s.push_str(&format!(
            "\n- Build artifacts ({}) are copy-on-write clones of the main checkout's: the first build only \
             rebuilds what belongs to this repository.",
            carried.join(", ")
        ));
    }
    s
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
        (Some(p), Some(tree)) if task.isolation == "worktree" => {
            // Never made here: an empty directory at a removed worktree's path would let the turn run
            // without git (task #77). `ensure` has just made or checked it.
            let tree = PathBuf::from(tree);
            anyhow::ensure!(
                worktree::is_tree(&tree),
                "the worktree {} of task {} in project {} is gone or not a git worktree",
                tree.display(),
                task.id,
                p.name
            );
            tree
        }
        (Some(p), _) if task.isolation == "worktree" => {
            anyhow::bail!("task {} has no worktree in project {}", task.id, p.name)
        }
        (Some(p), _) => PathBuf::from(&p.path),
        (None, _) => {
            let dir = workspace(core, task.bot_id);
            std::fs::create_dir_all(&dir)?;
            dir
        }
    };
    let prefix = task_prefix(core, &bot, task, &cwd)?;
    let (_, mut messages) = thread::load_live(core, task.thread_id)?;
    let mut tools = task_tools(core, &bot, task.thread_id, task.id, task.project_id);
    if let (Some(p), Some(_)) = (&project, &task.worktree) {
        // The task's `bash` refuses commands that name the main checkout (design 5.3).
        let bash: Arc<dyn Tool> = Arc::new(tools::shell::WorktreeBash {
            main: PathBuf::from(&p.path),
            worktree: cwd.clone(),
            core: core.clone(),
        });
        let name = bash.def().name;
        for t in tools.iter_mut().filter(|t| t.def().name == name) {
            *t = bash.clone();
        }
    }
    let needs_model = crate::turns::needs_model(&messages);
    if needs_model {
        crate::turns::tell_skills(core, task.thread_id, skill_view(task), &mut messages);
    }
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
            message_cache: Some(ioti_router::CacheTtl::Short),
            reasoning: task.effort.as_deref().and_then(roles::parse_effort),
            ..Default::default()
        },
        max_steps: MAX_STEPS,
        tool_cx: ToolCx {
            thread_id: task.thread_id,
            cwd,
            cancel: cancel.clone(),
            spill_dir: None,
            model: None,
        },
        attribution: Attribution {
            thread_kind: "task".into(),
            scope: Some(
                task.project_id
                    .map_or(crate::bots::scope(task.bot_id), crate::projects::scope),
            ),
        },
        slot: None,
    };
    Ok((ctx, params, needs_model))
}

/// Coding tools from the tool registry (filtered by `bot.tools` when non-empty), `memory_search`, `memory_get`,
/// `skill`, `task_progress` and `skill_manage` (listed, not run).
fn task_tools(
    core: &Arc<Core>,
    bot: &bots::Bot,
    thread_id: i64,
    task_id: i64,
    project_id: Option<i64>,
) -> Vec<Arc<dyn Tool>> {
    let turn = tools::Turn {
        thread_id,
        channel: None,
        speakers: &[],
    };
    let mut all: Vec<Arc<dyn Tool>> = tools::names()
        .iter()
        .filter(|n| bot.tools.is_empty() || bot.tools.contains(n))
        .filter_map(|n| core.tools.make(n, core, &turn))
        .collect();
    all.extend(tools::sub_agent_tools(core, task_id));
    all.push(tools::skill_tool(core, bot.id, project_id));
    // In the list from the start, because the list is part of the prompt cache key and the review after the
    // task sends the same one (design-skills 6.4). Only that review runs it.
    all.push(Arc::new(tools::Refused {
        inner: tools::review_manage_tool(core, bot.id, task_id, project_id),
        why: "`skill_manage` is not for a task: the skill review after the task runs it. Put what a later task \
              should know into `learned` of your `task_report`.",
    }));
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
    core.clone().spawn(async move {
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
             commits, files, checks, risks) and every decision only the user can make that is still open, with an \
             `explanation` for the user when there are decisions. The explanation and the decisions MUST be in the \
             user's language as USER.md gives it, NEVER English when USER.md names another language. Every \
             question for the user MUST be a decision; never ask one in the explanation. In `learned`, put 0 to 3 \
             short lines a later agent doing this kind of work would want and could not get from the repository \
             (none is fine). In `skill_feedback`, rate each skill you read with `skill` (helped, partial, wrong or \
             outdated, with a one-line note). Do no further work and do not repeat the report as text."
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

/// What a new worktree could not carry over goes into the progress note; that an unusable worktree was
/// deleted and the output of a failed `post_create` hook go into the thread, ahead of the turn.
async fn started_in(core: &Arc<Core>, task: &Task, ready: &worktree::Ready) {
    if !ready.created {
        return;
    }
    if !ready.notes.is_empty()
        && let Err(e) = progress(core, task.id, &ready.notes.join("; "), None)
    {
        tracing::warn!("task {} note: {e:#}", task.id);
    }
    if let Some(from) = &ready.replaced {
        let msg = user(format!(
            "<system-input>\n[worktree] What was at your worktree's path was not a usable git worktree, so it \
             was deleted and remade at {} from {from}. Only committed work survives; anything uncommitted \
             there is gone.\n</system-input>",
            ready.path.display()
        ));
        if let Err(e) = thread::append_input(core, task.thread_id, &msg, "system") {
            tracing::warn!("task {} worktree note: {e:#}", task.id);
        }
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
    /// Not merged: the branch changes these files outside the task's scope, which the user decides on a
    /// report card. The line goes into the handover.
    OutOfScope(String, Vec<Change>),
}

/// Integrates the turn's commits (`worktree::integrate`) and words the result. `sent_back` = how often this
/// turn has gone back to the task already.
async fn integrate_turn(core: &Arc<Core>, id: i64, hold: bool, sent_back: usize) -> Merge {
    match worktree::integrate(core, id, hold).await {
        Ok(Some(r)) => describe(core, id, r, Some(sent_back)),
        Ok(None) => Merge::Done(None),
        Err(e) => Merge::Done(Some(format!("Not merged: {e:#}."))),
    }
}

/// Words an integration. `sent_back`: how often the turn went back to the task already; None for
/// `task_merge`, which never sends the task back and gives up on a conflict or a failed hook at once.
fn describe(core: &Core, id: i64, r: worktree::Integration, sent_back: Option<usize>) -> Merge {
    use worktree::Outcome;
    let back = sent_back.is_some_and(|n| n < MERGE_RETRIES);
    let (still, after, retry) = match sent_back {
        Some(_) => ("still ", format!(" after {MERGE_RETRIES} retries"), ""),
        None => (
            "",
            String::new(),
            " Send the task a task_message to resolve it: the end of its turn merges again.",
        ),
    };
    let (branch, default) = (&r.branch, &r.default_branch);
    let kept = format!("Branch `{branch}` and its worktree are kept");
    let give_up = |state: &str| {
        if let Err(e) = worktree::give_up(core, id, state) {
            tracing::warn!("task {id} merge state: {e:#}");
        }
    };
    let out_of_scope = match &r.outcome {
        Outcome::OutOfScope { files } => Some(files.clone()),
        _ => None,
    };
    let listed = |files: &[Change]| {
        files
            .iter()
            .map(|c| {
                let kind = format!("{:?}", c.kind).to_lowercase();
                format!("{kind} {}", c.path)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut line = match r.outcome {
        Outcome::None => String::new(),
        Outcome::OutOfScope { files } => format!(
            "Not merged: branch `{branch}` changes files outside the task's scope ({}). The user decides on \
             the task's report card whether they are merged or the task takes them back; branch `{branch}` \
             has the commits.",
            listed(&files)
        ),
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
        Outcome::Conflict { files } if back => {
            return Merge::Back(format!(
                "[merge] `{default}` has moved, and rebasing your branch onto it conflicts in: {}. Run \
                 `git rebase {default}`, resolve the conflicts, run your checks again, then end your turn.",
                files.join(", ")
            ));
        }
        Outcome::Conflict { files } => {
            give_up("conflict");
            format!(
                "Not merged: rebasing onto `{default}` {still}conflicts{after} ({}). {kept}.{retry}",
                files.join(", ")
            )
        }
        Outcome::HookFailed { name, output } if back => {
            return Merge::Back(format!(
                "[merge] The pre_merge hook `{name}` failed:\n{output}\nFix it, commit, then end your turn."
            ));
        }
        Outcome::HookFailed { name, output } => {
            give_up("hook_failed");
            format!(
                "Not merged: the pre_merge hook `{name}` {still}fails{after}. {kept}.{retry}\n{output}"
            )
        }
        Outcome::Blocked(reason) => format!(
            "Not merged (blocked): {reason}. Branch `{branch}` is kept; the end of the task's next turn or \
             task_merge tries again."
        ),
        Outcome::Stacked => format!(
            "Not merged yet: branch `{branch}` is stacked on a task that waits for its pull request."
        ),
    };
    if !r.unchecked.is_empty() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&format!(
            "Outside the task's scope (not held: the scope check is off): {}.",
            listed(&r.unchecked)
        ));
    }
    if r.dirty {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(
            "Uncommitted changes are left in the task's worktree (only commits are merged).",
        );
    }
    match out_of_scope {
        Some(files) => Merge::OutOfScope(line, files),
        None => Merge::Done((!line.is_empty()).then_some(line)),
    }
}

/// Passes the ended turn on. A filed report with decisions goes into the report queue, which shows it to the
/// user as a report card in the owner bot's chat: the bot gets a harness note and no turn starts. Otherwise the owner bot gets `Task #id "title" status` plus the structured report
/// (or, when none was filed, the truncated final message) as system input. `merge` is the harness's line about
/// the integration of the turn's commits. `status` is what the turn ended with: a message may have queued the
/// task again since. `out_of_scope`: the files that kept the turn's commits from being merged; the report
/// then always becomes a card, with the decision about them (`reports::hold_for_scope`).
fn report(
    core: &Arc<Core>,
    id: i64,
    status: &str,
    human: bool,
    filed: Option<reports::Body>,
    merge: Option<String>,
    out_of_scope: Option<Vec<Change>>,
) -> anyhow::Result<()> {
    let t = get(core, id)?;
    let filed = match out_of_scope {
        Some(files) => {
            let mut body = filed.unwrap_or_else(|| reports::Body {
                outcome: t
                    .result
                    .iter()
                    .flat_map(|r| r.chars().take(REPORT_CHARS))
                    .collect(),
                ..Default::default()
            });
            reports::hold_for_scope(core, &mut body, files);
            Some(body)
        }
        None => filed,
    };
    let mut text = format!("Task #{} \"{}\" {status}", t.id, t.title);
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
            reports::submit(core, reports::Author::Task(id), "report", &body, &result)?;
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

/// `- task #id "title": status` lines of the bot's tasks that finished at or after `since`, oldest first, at most
/// 50 (the check of the memories' conditions, `invalidate.rs`).
pub(crate) fn finished_since(core: &Core, bot_id: i64, since: i64) -> anyhow::Result<String> {
    core.db.with(|c| {
        let mut out = String::new();
        let mut st = c.prepare(
            "SELECT id, title, status FROM tasks WHERE bot_id = ?1 AND finished_at >= ?2 ORDER BY finished_at LIMIT 50",
        )?;
        for r in st.query_map(params![bot_id, since], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, title, status) = r?;
            out.push_str(&format!("- task #{id} \"{title}\": {status}\n"));
        }
        Ok(out)
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ioti_router::ScriptedLlm;
    use serde_json::json;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::bots::{Bot, BotInput};

    const NOOP: &str = r#"{"ops":[]}"#;
    /// The legwork review's verdict that lets a request with decisions through (`legwork.rs`).
    const PASS: &str = r#"{"exempt":false,"doable":false,"tried":true}"#;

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
        let input = TaskInput::brief(title, &format!("instruction for {title}"));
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
        let dir = tempfile::tempdir().unwrap();
        let catalog = Arc::new(ioti_router::Catalog::from_models(vec![
            testutil::model(200_000),
            ioti_router::Model {
                id: "sub".into(),
                ..testutil::model(200_000)
            },
        ]));
        let llm = Arc::new(ScriptedLlm::new((0..20).map(|_| ScriptedLlm::text(NOOP))));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm, catalog).unwrap();
        let bot = new_bot(&core);
        let make = |role: Option<&str>, model: Option<&str>| {
            let input = TaskInput {
                role: role.map(Into::into),
                model: model.map(Into::into),
                ..TaskInput::brief("t", "i")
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
                effort: Some(ioti_router::Effort::Medium),
                model_roles: serde_json::from_value(
                    json!({"default": {"effort": "high"}, "fast": {"model": "test/m", "effort": "low"}}),
                )
                .unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        // No role: the `default` role, not the bot's own effort.
        let t = make(None, None).unwrap();
        assert_eq!(
            (t.role.as_deref(), t.effort.as_deref()),
            (Some("default"), Some("high"))
        );
        let t = make(Some("slow"), None).unwrap();
        assert_eq!(
            (t.role.as_deref(), t.effort.as_deref()),
            (Some("slow"), Some("high"))
        );
        let t = make(Some("fast"), None).unwrap();
        assert_eq!(t.effort.as_deref(), Some("low"));
        let (_, params, _) = prepare(&core, &t, &CancellationToken::new()).unwrap();
        assert_eq!(params.opts.reasoning, Some(ioti_router::Effort::Low));
        assert!(make(Some("nope"), None).is_err());
        assert!(make(Some("fast"), Some("test/missing")).is_err());
        // A `default` model of its own: the sub-agents move, the bot's turns stay on its model.
        let bot = bots::update(
            &core,
            bot.id,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                effort: Some(ioti_router::Effort::Medium),
                model_roles: serde_json::from_value(json!({"default": {"model": "test/sub"}}))
                    .unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let t = make(None, None).unwrap();
        assert_eq!(
            (t.model.as_str(), t.effort.as_deref()),
            ("test/sub", Some("medium"))
        );
        assert_eq!(make(Some("slow"), None).unwrap().model, "test/sub");
        let setup = core.turn_setup(bot.thread_id).unwrap();
        assert_eq!(
            (setup.model.as_str(), setup.effort),
            ("test/m", Some(ioti_router::Effort::Medium))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_done_fires_memory_triggers() {
        use crate::memory::{self, NewMemory, TriggerSpec};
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
                crate::bots::scope(bot.id),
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
    async fn a_human_skill_command_loads_the_skill_into_the_task() {
        let (core, _llm, dir) =
            testutil::core((0..12).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let d = crate::skills::shared_dir(dir.path()).join("greet");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            "---\nname: greet\ndescription: Greets\n---\nSay hello first.\n",
        )
        .unwrap();
        crate::skills::sync(&core).unwrap();
        let t = new_task(&core, &bot, "Greet");
        eventually(|| status_is(&core, t.id, "done")).await;
        let inputs = |core: &Core| -> Vec<String> {
            thread::load_live(core, t.thread_id)
                .unwrap()
                .1
                .iter()
                .filter(|m| matches!(m, Message::User { .. }))
                .map(thread::visible_text)
                .collect()
        };
        send(&core, t.id, "/skill:greet Taro".into()).unwrap();
        eventually(|| inputs(&core).iter().any(|m| m.contains("Say hello first."))).await;
        let sent = inputs(&core)
            .into_iter()
            .find(|m| m.contains("Say hello first."))
            .unwrap();
        assert!(
            sent.starts_with("<skill-invocation name=\"greet\">")
                && sent.ends_with("\n\n/skill:greet Taro"),
            "{sent}"
        );
        assert!(send(&core, t.id, "/skill:nope-xyz".into()).is_err());
        // The orchestrator's `task_message` text goes as it is.
        send_as(&core, t.id, "/skill:greet from the bot".into(), false).unwrap();
        eventually(|| {
            inputs(&core)
                .iter()
                .any(|m| m == "/skill:greet from the bot")
        })
        .await;
    }

    /// design-skills 6.2 and 6.3: a turn's report feeds `skill_feedback`, and every ended turn is judged.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_report_feeds_the_skill_judgement() {
        let (core, llm, dir) = testutil::core(
            vec![
                ScriptedLlm::tool_call("r1", "skill", json!({"name": "greet"})),
                ScriptedLlm::text("Greeted."),
                ScriptedLlm::tool_call(
                    "report",
                    "task_report",
                    json!({"outcome": "ok", "decisions": [], "learned": [" say it twice ", ""],
                        "skill_feedback": [
                            {"name": "greet", "verdict": "wrong", "note": "says hello\nsecond line"},
                            {"name": "nope", "verdict": "helped"}]}),
                ),
                ScriptedLlm::text("Reported."),
                // The review the first turn is sent to.
                ScriptedLlm::text("Nothing to keep: a one-off."),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text("Again."),
                filed("ok"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let d = crate::skills::shared_dir(dir.path()).join("greet");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            "---\nname: greet\ndescription: Greets\n---\nSay hello first.\n",
        )
        .unwrap();
        crate::skills::sync(&core).unwrap();
        let t = new_task(&core, &bot, "Greet");
        type Turn = (String, i64, Option<String>, Option<bool>);
        let turns = |core: &Core| -> Vec<Turn> {
            core.db
                .with(|c| {
                    let mut st = c.prepare(
                        "SELECT status, tool_calls, hard, review FROM task_turns WHERE task_id = ?1 ORDER BY id",
                    )?;
                    let rows = st
                        .query_map([t.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                        .collect::<rusqlite::Result<_>>()?;
                    Ok(rows)
                })
                .unwrap()
        };
        eventually(|| turns(&core).len() == 1).await;
        // The skill call and the report: not hard, but the skill was called wrong.
        assert_eq!(
            turns(&core),
            vec![("done".into(), 2, Some(String::new()), Some(true))]
        );
        let feedback: Vec<(String, String, Option<i64>)> = core
            .db
            .with(|c| {
                let mut st = c.prepare(
                    "SELECT s.name, f.verdict || ':' || f.note, f.task_id FROM skill_feedback f JOIN skills s ON s.id = f.skill_id",
                )?;
                let rows = st
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })
            .unwrap();
        assert_eq!(
            feedback,
            vec![("greet".into(), "wrong:says hello".into(), Some(t.id))]
        );
        // The report wakes the bot, whose relay turn and the memory pass after it draw on the same script as
        // the task's: wait until they have taken theirs (4 task requests, the review, the reply, the memory
        // pass), or the next turn races them for the scripted turns.
        eventually(|| llm.seen.lock().unwrap().len() == 7).await;

        // A direct message from the user makes the task hard, and it had read a skill; but it went to review
        // one tool call ago, far fewer than `again_after`.
        send(&core, t.id, "once more".into()).unwrap();
        eventually(|| turns(&core).len() == 2).await;
        assert_eq!(
            turns(&core)[1],
            ("done".into(), 3, Some("user_messages".into()), Some(false))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_given_skills_is_told_to_read_them_first() {
        let (core, _llm, dir) =
            testutil::core((0..4).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core);
        let d = crate::skills::shared_dir(dir.path()).join("greet");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            "---\nname: greet\ndescription: Greets\n---\nSay hello first.\n",
        )
        .unwrap();
        crate::skills::sync(&core).unwrap();
        let input = |skills: &[&str]| TaskInput {
            skills: skills.iter().map(|s| s.to_string()).collect(),
            ..TaskInput::brief("Greet", "Greet the user.")
        };
        assert!(create(&core, bot.id, &input(&["nope-xyz"])).is_err());
        let t = create(&core, bot.id, &input(&["greet", "greet"])).unwrap();
        let first = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .find(|m| matches!(m, Message::User { .. }))
            .map(thread::visible_text)
            .unwrap();
        assert!(
            first.starts_with(
                "Before you start, read these skills with `skill`: `greet`.\n\n# Goal\nGreet the user.\n"
            ),
            "{first}"
        );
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
        let thread_id = thread::create(&core, Some(bot.id)).unwrap();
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
    async fn configured_mcp_tool_runs_in_task_turn() {
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::tool_call("c1", "test__echo", json!({"text":"from task"})),
                ScriptedLlm::text("Done"),
                ScriptedLlm::tool_call(
                    "c2",
                    "task_report",
                    json!({"outcome":"Done", "decisions":[]}),
                ),
                ScriptedLlm::text("Reported"),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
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
        let task = new_task(&core, &bot, "MCP");
        eventually(|| status_is(&core, task.id, "done")).await;
        let seen = llm.seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|ctx| ctx.tools.iter().any(|tool| tool.name == "test__echo"))
        );
        assert!(seen.iter().any(|ctx| {
            ctx.messages
                .iter()
                .any(|m| thread::visible_text(m).contains("from task"))
        }));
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
        assert!(
            t.instruction
                .starts_with("# Goal\ninstruction for Write\n\n# Scope and invariants\n")
        );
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
                "bash",
                "edit",
                "glob",
                "grep",
                "image_generate",
                "memory_get",
                "memory_search",
                "read",
                "report",
                "skill",
                "skill_manage",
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
        assert!(texts[0].starts_with("# Goal\ninstruction for Fix\n"));
        assert_eq!(texts[1..3], ["second", "second answer"]);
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
    async fn task_report_copies_its_images_and_refuses_missing_ones() {
        let shots = tempfile::tempdir().unwrap();
        let (shot, gone) = (shots.path().join("a.png"), shots.path().join("gone.png"));
        let png = b"\x89PNG\r\n\x1a\nimage".to_vec();
        std::fs::write(&shot, &png).unwrap();
        let call = |id: &str, path: &std::path::Path| {
            ScriptedLlm::tool_call(
                id,
                "task_report",
                json!({"explanation": format!("Look ![shot]({})", path.display()), "outcome": "o",
                       "decisions": [{"id": "q", "question": "Ok?", "options": ["yes"]}]}),
            )
        };
        let (core, _llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("Done"),
                call("r1", &gone),
                ScriptedLlm::text(PASS),
                call("r2", &shot),
                ScriptedLlm::text(PASS),
                ScriptedLlm::text("Reported."),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "Shots");
        eventually(|| !reports::list(&core, Some(bot.id), 0).unwrap().is_empty()).await;
        let refused: Vec<String> = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| matches!(m, Message::ToolResult { is_error: true, .. }))
            .map(thread::visible_text)
            .collect();
        assert!(
            refused.len() == 1 && refused[0].contains(&gone.display().to_string()),
            "{refused:?}"
        );
        let e = &reports::list(&core, Some(bot.id), 0).unwrap()[0];
        let prefix = "Look ![shot](file://";
        assert!(
            e.body.explanation.starts_with(prefix),
            "{}",
            e.body.explanation
        );
        let copy =
            urlencoding::decode(&e.body.explanation[prefix.len()..e.body.explanation.len() - 1])
                .unwrap()
                .into_owned();
        let outputs = agent::spill_dir(&core, t.thread_id);
        assert!(copy.starts_with(&outputs.display().to_string()), "{copy}");
        std::fs::remove_file(&shot).unwrap();
        assert_eq!(crate::tools::image::read_output(&core, &copy).unwrap(), png);
    }

    /// A task_report the legwork review sends back reaches no one; the task files again and that one is the card.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_report_sent_back_by_the_legwork_review_is_filed_again() {
        let ask = |call: &str, question: &str| {
            ScriptedLlm::tool_call(
                call,
                "task_report",
                json!({"explanation": "DNS を見ました。", "outcome": "o",
                       "decisions": [{"id": "q", "question": question}]}),
            )
        };
        let (core, _llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("Need the user"),
                ask("r1", "管理画面で NS を確認してください"),
                ScriptedLlm::text(r#"{"exempt":false,"doable":true,"tried":false}"#),
                bash("d", "true"),
                ask("r2", "MX を切り替えますか"),
                ScriptedLlm::text(PASS),
                ScriptedLlm::text("Reported."),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let t = new_task(&core, &bot, "DNS");
        eventually(|| status_is(&core, t.id, "done")).await;
        let queue = reports::list(&core, Some(bot.id), 0).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].body.decisions[0].question, "MX を切り替えますか");
        let sent_back = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| thread::visible_text(m).starts_with(crate::legwork::SENT_BACK))
            .count();
        assert_eq!(sent_back, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_report_card_is_answered_straight_to_the_task() {
        let decide = |call: &str, outcome: &str| {
            ScriptedLlm::tool_call(
                call,
                "task_report",
                json!({"explanation": "保存先を比べました。", "outcome": outcome, "decisions": [
                    {"id": "db", "question": "Which DB?", "options": ["sqlite", "pg"], "recommended": "sqlite", "reason": "one file"}
                ]}),
            )
        };
        // Only the task's turns: the owner bot never gets one, so nothing is scripted for it.
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text("Need a decision"),
                decide("r1", "Compared stores"),
                ScriptedLlm::text(PASS),
                ScriptedLlm::text("Reported."),
                // The answer reopens the task; it reports again with a decision.
                ScriptedLlm::text("Half done"),
                decide("r2", "Used pg"),
                ScriptedLlm::text(PASS),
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
                e.raw.as_str(),
                e.body.explanation.as_str()
            ),
            (
                "queued",
                "report",
                Some(t.id),
                "Need a decision",
                "保存先を比べました。"
            )
        );
        // The card is in the bot's thread as a note, with the task's explanation and the lettered questions;
        // no bot turn starts.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let inputs = bot_inputs(&core, &bot);
        assert_eq!(inputs.len(), 1, "{inputs:?}");
        let form = e.form_id.unwrap();
        assert!(
            inputs[0].starts_with(&format!(
                "<harness-note kind=\"report\" entry=\"{}\" form=\"{form}\">\nReport card #{} from task #{} \"Store\"",
                e.id, e.id, t.id
            )) && inputs[0].contains("保存先を比べました。\n\n1. [db] Which DB? (one option)\n   A) sqlite (recommended)\n   B) pg\n   reason: one file"),
            "{}",
            inputs[0]
        );
        assert_eq!(llm.seen.lock().unwrap().len(), 4);
        let f = crate::forms::get(&core, form).unwrap();
        assert_eq!(
            (f.entry_id, f.task_id, f.questions[0].id.as_str()),
            (Some(e.id), Some(t.id), "db")
        );

        // The user answers in the card: the task gets the answer and reopens, the entry is resolved and a
        // note records it; still no bot turn.
        let answer = crate::forms::Answer {
            id: "db".into(),
            selected: vec!["pg".into()],
            other: "but keep it small".into(),
        };
        crate::forms::answer(&core, form, &[answer]).unwrap();
        let closed = reports::get(&core, e.id).unwrap();
        assert_eq!(
            (closed.status.as_str(), closed.note.as_str()),
            ("resolved", "db: pg (but keep it small)")
        );
        eventually(|| reports::queued_counts(&core).unwrap().get(&bot.id) == Some(&1)).await;
        let texts: Vec<String> = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .map(thread::visible_text)
            .collect();
        assert!(
            texts.iter().any(|x| x.contains(&format!(
                "The user answered the decisions of your report (report card #{}):\n- [db] Which DB?\n  answer: pg\n  other: but keep it small",
                e.id
            ))),
            "{texts:?}"
        );
        let inputs = bot_inputs(&core, &bot);
        assert_eq!(
            inputs.len(),
            3,
            "card, answer note, the new card: {inputs:?}"
        );
        assert!(
            inputs[1].starts_with("<harness-note kind=\"answer\""),
            "{}",
            inputs[1]
        );
        let messages = thread::load_live(&core, bot.thread_id).unwrap().1;
        assert!(messages.iter().all(thread::is_note), "the bot never spoke");
        assert!(!crate::turns::needs_model(&messages));
        let all = reports::list(&core, Some(bot.id), 5).unwrap();
        assert_eq!(
            (all[0].status.as_str(), all[0].raw.as_str()),
            ("queued", "Half done")
        );
        // A form that is already answered refuses a second answer and passes nothing on.
        assert!(crate::forms::answer(&core, form, &[]).is_err());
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
            let thread_id = thread::create(&core, Some(bot.id)).unwrap();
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
            project_id: Some(project.id),
            ..TaskInput::brief("Edit", "edit the readme")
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
    async fn reopened_task_works_in_a_worktree_made_again_after_the_clean_up() {
        let (core, llm, _dir) = testutil::core(
            vec![
                bash("c1", "echo one > a.txt && git add -A && git commit -qm one"),
                ScriptedLlm::text("Edited"),
                filed("edited a.txt"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
                // Reopened: works and commits in the worktree made again.
                bash("c2", "echo two > b.txt && git add -A && git commit -qm two"),
                ScriptedLlm::text("Edited again"),
                filed("edited b.txt"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (repo, t) = project_task(&core, &bot);
        let main = repo.path();
        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        // Merged and cleaned up: no directory is left at the worktree's path, and task_get says so.
        eventually(|| get(&core, t.id).unwrap().worktree.is_none()).await;
        let tree = worktree::path_for(&core, t.project_id.unwrap(), t.id);
        assert!(!tree.exists());
        let (out, err) = call_tool(&core, &bot, "task_get", json!({"id": t.id})).await;
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(
            !err && v["worktree_state"] == "none" && v["branch"].is_null(),
            "{out}"
        );
        eventually(|| llm.seen.lock().unwrap().len() == 6).await;
        // `main` moves on, then the orchestrator reopens the task.
        crate::worktree::tests::sh(main, "echo m > m.txt && git add -A && git commit -qm main");
        send_as(&core, t.id, "also add b.txt".into(), false).unwrap();
        eventually(|| bot_inputs(&core, &bot).len() == 2).await;
        let report = &bot_inputs(&core, &bot)[1];
        assert!(
            report.contains("outcome: edited b.txt") && report.contains("Merged into `main`: "),
            "{report}"
        );
        assert_eq!(
            git(main, &["log", "--format=%s", "main"]),
            "two\nmain\none\ninit"
        );
        eventually(|| get(&core, t.id).unwrap().worktree.is_none()).await;
        let t = get(&core, t.id).unwrap();
        assert_eq!(
            (t.status.as_str(), t.merge_state.as_str()),
            ("done", "merged")
        );
        eventually(|| llm.seen.lock().unwrap().len() == 12).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_keeps_the_worktree_when_the_queue_entry_closes_at_once() {
        use std::os::unix::fs::MetadataExt;
        let (core, llm, _dir) = testutil::core(
            vec![
                bash("c1", "echo one > a.txt && git add -A && git commit -qm one"),
                ScriptedLlm::text("Need a decision"),
                ScriptedLlm::tool_call(
                    "r1",
                    "task_report",
                    json!({"outcome": "asked", "decisions": [{"id": "x", "question": "Which?"}]}),
                ),
                ScriptedLlm::text(PASS),
                ScriptedLlm::text("Reported."),
                // The answer reopens the task.
                bash(
                    "c2",
                    "while [ ! -f ../go ]; do sleep 0.05; done; echo two > b.txt && git add -A && git commit -qm two",
                ),
                ScriptedLlm::text("Edited"),
                filed("edited b.txt"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (repo, t) = project_task(&core, &bot);
        let main = repo.path();
        eventually(|| reports::queued_counts(&core).unwrap().get(&bot.id) == Some(&1)).await;
        eventually(|| status_is(&core, t.id, "done")).await;
        let entry = reports::list(&core, Some(bot.id), 0).unwrap()[0].id;
        // The open entry keeps the merged task's worktree.
        let tree = PathBuf::from(get(&core, t.id).unwrap().worktree.unwrap());
        let inode = std::fs::metadata(&tree).unwrap().ino();
        // task_message, then the entry's resolve right after (task #77): the task is queued before
        // `send_as` returns, so the clean-up the resolve runs leaves the worktree alone.
        send_as(&core, t.id, "[x] this one".into(), false).unwrap();
        assert!(is_active(&get(&core, t.id).unwrap().status));
        reports::resolve(&core, Some(bot.id), entry, "answered").unwrap();
        assert!(!worktree::settle(&core, t.id).unwrap());
        eventually(|| status_is(&core, t.id, "working")).await;
        // The same directory, not one removed and made again.
        assert_eq!(std::fs::metadata(&tree).unwrap().ino(), inode);
        std::fs::write(tree.parent().unwrap().join("go"), "").unwrap();
        // The report card's note, then the final report.
        eventually(|| bot_inputs(&core, &bot).len() == 2).await;
        assert_eq!(git(main, &["log", "--format=%s", "main"]), "two\none\ninit");
        eventually(|| get(&core, t.id).unwrap().worktree.is_none()).await;
        eventually(|| llm.seen.lock().unwrap().len() == 11).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_fails_when_the_worktree_cannot_be_made() {
        let (core, _llm, _dir) = testutil::core(vec![ScriptedLlm::text("Relayed")], 200_000);
        let bot = new_bot(&core);
        let repo = crate::worktree::tests::temp_repo();
        // A ref in the way of the task's branch name: `git worktree add -b` refuses.
        let next: i64 = core
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM tasks", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        git(
            repo.path(),
            &["branch", &format!("{}/x", worktree::branch_name(next))],
        );
        let project = projects::create(&core, repo.path().to_str().unwrap(), None, None)
            .unwrap()
            .project;
        let input = TaskInput {
            project_id: Some(project.id),
            ..TaskInput::brief("Edit", "edit")
        };
        let t = create(&core, bot.id, &input).unwrap();
        assert_eq!(t.id, next);
        eventually(|| status_is(&core, t.id, "failed")).await;
        let t = get(&core, t.id).unwrap();
        assert!(
            t.note.contains("the task's worktree could not be made")
                && t.note.contains("could not make the worktree"),
            "{}",
            t.note
        );
        let tree = worktree::path_for(&core, project.id, t.id);
        assert!(t.worktree.is_none() && !tree.exists());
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
            project_id: Some(project.id),
            ..TaskInput::brief("Try", "try it")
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
        let input = TaskInput {
            project_id: Some(project.id),
            worktree: Some(false),
            ..TaskInput::brief("Read", "read it")
        };
        let t = create(&core, bot.id, &input).unwrap();
        assert_eq!(t.isolation, "none");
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

    /// Calls one of the bot's orchestrator tools: (text, is_error).
    async fn call_tool(
        core: &Arc<Core>,
        bot: &Bot,
        name: &str,
        args: serde_json::Value,
    ) -> (String, bool) {
        let all = testutil::tools(core, bot.id);
        let tool = all.iter().find(|t| t.def().name == name).unwrap();
        let cx = ToolCx {
            thread_id: bot.thread_id,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
        };
        let out = tool.call(args, &cx).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (text, out.is_error)
    }

    fn named_project(core: &Core, name: &str) -> (tempfile::TempDir, projects::Project) {
        let repo = crate::worktree::tests::temp_repo();
        let p = projects::create(core, repo.path().to_str().unwrap(), Some(name), None)
            .unwrap()
            .project;
        (repo, p)
    }

    fn systems(llm: &ScriptedLlm) -> Vec<String> {
        llm.seen
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.system.iter().map(|b| b.text.clone()).collect())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_create_refuses_a_judge_only_model_but_not_a_chat_or_image_one() {
        let dir = tempfile::tempdir().unwrap();
        let model = |id: &str, kind: Option<&str>| ioti_router::Model {
            id: id.into(),
            kind: kind.map(Into::into),
            ..testutil::model(200_000)
        };
        let catalog = Arc::new(ioti_router::Catalog::from_models(vec![
            testutil::model(200_000),
            model("jev", Some("judge")),
            model("flare", Some("image")),
        ]));
        let core = Core::open_in_memory(
            dir.path().to_path_buf(),
            Arc::new(ScriptedLlm::default()),
            catalog,
        )
        .unwrap();
        let bot = bots::create(
            &core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                model_roles: serde_json::from_value(json!({
                    "judge": {"model": "test/jev"},
                    "slow": {"model": "test/jev"},
                    "image": {"model": "test/flare"},
                }))
                .unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let rows = || {
            core.db
                .with(
                    |c| Ok(c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, i64>(0))?),
                )
                .unwrap()
        };
        let with = |role: Option<&str>, model: Option<&str>| TaskInput {
            role: role.map(Into::into),
            model: model.map(Into::into),
            ..TaskInput::brief("T", "Do it.")
        };
        for input in [
            with(Some("judge"), None),
            with(Some("slow"), None),
            with(None, Some("test/jev")),
        ] {
            let err = create(&core, bot.id, &input).unwrap_err().to_string();
            assert!(
                err.contains("`test/jev` is a judge-only model")
                    && err.contains("need a chat role"),
                "{err}"
            );
        }
        let err = create(&core, bot.id, &with(Some("image"), None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("is an image model"), "{err}");
        assert_eq!(rows(), 0);
        create(&core, bot.id, &with(None, None)).unwrap();
        assert_eq!(rows(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_create_takes_a_project_by_name_or_id_and_worktree_false() {
        let (core, llm, _dir) = testutil::core(noops(20), 200_000);
        let bot = new_bot(&core);
        let (_repo, p) = named_project(&core, "alpha");

        let (out, err) = call_tool(
            &core,
            &bot,
            "task_create",
            json!({"title": "Edit", "goal": "edit it", "scope": {"paths": ["**"], "invariants": "none"}, "acceptance": "done", "solution_space": "one fix", "project": "Alpha"}),
        )
        .await;
        assert!(
            !err && out
                .contains("in project alpha, on its own worktree and branch `harness/task-1`"),
            "{out}"
        );
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_create",
            json!({"title": "Read", "goal": "read it", "scope": {"paths": ["**"], "invariants": "none"}, "acceptance": "done", "solution_space": "one fix", "project": p.id, "worktree": false}),
        )
        .await;
        assert!(
            !err && out.contains("in the main checkout of project alpha (read only)"),
            "{out}"
        );
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_create",
            json!({"title": "X", "goal": "x", "scope": {"paths": ["**"], "invariants": "none"}, "acceptance": "done", "solution_space": "one fix", "project": "nope"}),
        )
        .await;
        assert!(
            err && out.contains("no project is named \"nope\"") && out.contains("project_list"),
            "{out}"
        );
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_create",
            json!({"title": "X", "goal": "x", "scope": {"paths": ["**"], "invariants": "none"}, "acceptance": "done", "solution_space": "one fix", "worktree": false}),
        )
        .await;
        assert!(
            err && out.contains("`worktree: false` needs a project"),
            "{out}"
        );

        eventually(|| status_is(&core, 1, "done") && status_is(&core, 2, "done")).await;
        let (edit, read) = (get(&core, 1).unwrap(), get(&core, 2).unwrap());
        assert_eq!(
            (edit.isolation.as_str(), read.isolation.as_str()),
            ("worktree", "none")
        );
        assert_eq!(read.branch, None);
        let tree = worktree::path_for(&core, p.id, 1);
        let systems = systems(&llm);
        assert!(
            systems.iter().any(|s| s
                .contains(&format!("Your working directory is {}.", tree.display()))
                && s.contains("a git worktree of project alpha")),
            "{systems:?}"
        );
        assert!(
            systems.iter().any(
                |s| s.contains(&format!("Your working directory is {}.", p.path))
                    && s.contains("do not change files in it")
            ),
            "{systems:?}"
        );
        // Nothing was committed: the worktree is gone once the task is done.
        eventually(|| get(&core, 1).unwrap().worktree.is_none()).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn held_task_shows_its_diff_merges_on_task_merge_and_then_moves() {
        let (core, llm, _dir) = testutil::core(
            vec![
                bash("c1", "echo x > a.txt && git add -A && git commit -qm a"),
                ScriptedLlm::text("Done"),
                ScriptedLlm::tool_call(
                    "report",
                    "task_report",
                    json!({"outcome": "try, do not merge yet", "decisions": [], "hold_merge": true}),
                ),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
                // Reopened after the move.
                ScriptedLlm::text("In beta"),
                filed("looked at beta"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (alpha_repo, alpha) = named_project(&core, "alpha");
        let (_beta_repo, beta) = named_project(&core, "beta");
        let main = alpha_repo.path();
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_create",
            json!({"title": "Try", "goal": "try it", "scope": {"paths": ["**"], "invariants": "none"}, "acceptance": "done", "solution_space": "one fix", "project": alpha.id}),
        )
        .await;
        assert!(!err, "{out}");
        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        eventually(|| llm.seen.lock().unwrap().len() == 6).await;
        let t = get(&core, 1).unwrap();
        assert_eq!(t.merge_state, "held");
        let tree = PathBuf::from(t.worktree.clone().unwrap());

        let (out, err) = call_tool(&core, &bot, "task_get", json!({"id": 1})).await;
        assert!(!err, "{out}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["project"]["name"], "alpha");
        assert_eq!(v["project"]["default_branch"], "main");
        assert_eq!(v["branch"], "harness/task-1");
        assert_eq!(v["merge_state"], "held");
        assert_eq!(v["worktree"], tree.to_str().unwrap());
        assert_eq!(
            (v["diff"]["ahead"].as_u64(), v["diff"]["behind"].as_u64()),
            (Some(1), Some(0))
        );
        assert!(v["diff"]["stat"].as_str().unwrap().contains("a.txt"), "{v}");
        assert_eq!(v["diff"]["uncommitted"], 0);
        let (out, _) = call_tool(&core, &bot, "task_list", json!({"include_finished": true})).await;
        assert!(
            out.contains("#1 [done] Try (project alpha, merge held)"),
            "{out}"
        );

        // Uncommitted changes, then unmerged commits, keep it where it is.
        std::fs::write(tree.join("scratch.txt"), "wip").unwrap();
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_move",
            json!({"id": 1, "project": "beta"}),
        )
        .await;
        assert!(err && out.contains("has uncommitted changes"), "{out}");
        std::fs::remove_file(tree.join("scratch.txt")).unwrap();
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_move",
            json!({"id": 1, "project": "beta"}),
        )
        .await;
        assert!(
            err && out.contains("1 commit(s) not merged into `main`"),
            "{out}"
        );

        let (out, err) = call_tool(&core, &bot, "task_merge", json!({"id": 1})).await;
        assert!(!err && out.starts_with("Merged into `main`: "), "{out}");
        assert!(main.join("a.txt").exists());
        let t = get(&core, 1).unwrap();
        assert_eq!(
            (t.merge_state.as_str(), t.worktree, t.branch),
            ("merged", None, None)
        );
        let (out, err) = call_tool(&core, &bot, "task_merge", json!({"id": 1})).await;
        assert!(err && out.contains("no branch left"), "{out}");

        // Merged: it moves. The frozen prefix is dropped and the thread is told.
        assert!(prefix::load(&core, t.thread_id, None).unwrap().is_some());
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_move",
            json!({"id": 1, "project": "beta"}),
        )
        .await;
        let new_tree = worktree::path_for(&core, beta.id, 1);
        assert!(
            !err && out.contains(&format!(
                "Task #1 moved to project beta; it works in {} from its next turn",
                new_tree.display()
            )),
            "{out}"
        );
        let t = get(&core, 1).unwrap();
        assert_eq!(
            (t.project_id, t.merge_state.as_str(), t.merged_sha),
            (Some(beta.id), "none", None)
        );
        assert!(prefix::load(&core, t.thread_id, None).unwrap().is_none());
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_move",
            json!({"id": 1, "project": beta.id}),
        )
        .await;
        assert!(err && out.contains("already works there"), "{out}");

        call_tool(
            &core,
            &bot,
            "task_message",
            json!({"id": 1, "text": "look at beta"}),
        )
        .await;
        eventually(|| bot_inputs(&core, &bot).len() == 2).await;
        let seen = llm.seen.lock().unwrap();
        let system: String = seen[6].system.iter().map(|b| b.text.clone()).collect();
        assert!(
            system.contains(&format!(
                "Your working directory is {}.",
                new_tree.display()
            )) && system.contains("a git worktree of project beta"),
            "{system}"
        );
        let texts: Vec<String> = seen[6].messages.iter().map(thread::visible_text).collect();
        let moved = texts
            .iter()
            .find(|t| t.contains("[task_move]"))
            .expect("no move input");
        assert!(
            moved.contains("This task was moved to project beta, in a new git worktree")
                && moved.contains(&format!(
                    "Your working directory is now {}",
                    new_tree.display()
                )),
            "{moved}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_move_interrupts_a_running_turn_and_goes_on_in_the_project() {
        let (core, llm, _dir) = testutil::core(
            vec![
                bash("c1", "sleep 30"),
                ScriptedLlm::text("Moved on"),
                filed("moved"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (_repo, alpha) = named_project(&core, "alpha");
        let t = new_task(&core, &bot, "Wander");
        eventually(|| status_is(&core, t.id, "working")).await;
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_move",
            json!({"id": t.id, "project": "alpha"}),
        )
        .await;
        let tree = worktree::path_for(&core, alpha.id, t.id);
        assert!(
            !err && out.contains(&format!(
                "it works in {} from now: its turn was interrupted",
                tree.display()
            )),
            "{out}"
        );
        eventually(|| bot_inputs(&core, &bot).len() == 1).await;
        assert!(bot_inputs(&core, &bot)[0].contains("outcome: moved"));
        let (system, last) = {
            let seen = llm.seen.lock().unwrap();
            let system: String = seen[1].system.iter().map(|b| b.text.clone()).collect();
            (
                system,
                seen[1].messages.last().map(thread::visible_text).unwrap(),
            )
        };
        assert!(
            system.contains(&format!("Your working directory is {}.", tree.display()))
                && system.contains("a git worktree of project alpha"),
            "{system}"
        );
        assert!(
            last.contains("[task_move] This task was moved to project alpha"),
            "{last}"
        );
        let t = get(&core, t.id).unwrap();
        assert_eq!((t.project_id, t.status.as_str()), (Some(alpha.id), "done"));
        // Back to the bot's workspace.
        eventually(|| get(&core, t.id).unwrap().worktree.is_none()).await;
        let (out, err) = call_tool(
            &core,
            &bot,
            "task_move",
            json!({"id": t.id, "project": null}),
        )
        .await;
        assert!(!err && out.contains("moved to your workspace"), "{out}");
        assert_eq!(get(&core, t.id).unwrap().project_id, None);
    }

    #[test]
    fn the_instruction_has_its_four_parts_under_headings() {
        let mut input = TaskInput {
            title: "T".into(),
            goal: " Stop the crash on empty input. ".into(),
            scope: Scope {
                paths: vec!["src/parse.rs".into(), "tests/**".into()],
                may_delete: Vec::new(),
                invariants: "The public API stays.".into(),
            },
            acceptance: "cargo test passes; a test covers the empty input.".into(),
            solution_space: "one fix: guard in parse()".into(),
            ..Default::default()
        };
        assert_eq!(
            input.instruction(true),
            "# Goal\n\
             Stop the crash on empty input.\n\n\
             # Scope and invariants\n\
             You may add or change only files that match these globs (relative to the repository root):\n\
             - `src/parse.rs`\n\
             - `tests/**`\n\
             You may delete no file.\n\
             The harness checks your branch against these globs before it merges: a change outside them \
             holds the merge until the user decides. When the work needs a file outside them, leave the \
             file alone and report it as a decision.\n\n\
             Invariants:\n\
             The public API stays.\n\n\
             # Acceptance\n\
             cargo test passes; a test covers the empty input.\n\n\
             # Solution space\n\
             one fix: guard in parse()"
        );
        // With the scope check off the globs stay, and the branch is merged anyway.
        let off = input.instruction(false);
        assert!(
            off.contains(
                "- `tests/**`\nYou may delete no file.\nThe harness merges your branch and tells \
                 the orchestrator which files it changes outside these globs."
            ) && !off.contains("holds the merge"),
            "{off}"
        );
        input.scope.may_delete = vec!["src/old.rs".into()];
        assert!(
            input
                .instruction(true)
                .contains("You may delete only files that match:\n- `src/old.rs`\n")
        );
        // Without globs (a task outside a project) only the invariants are left of the scope.
        input.scope.paths.clear();
        input.scope.may_delete.clear();
        assert!(input.instruction(false).contains(
            "# Scope and invariants\nInvariants:\nThe public API stays.\n\n# Acceptance\n"
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_create_refuses_an_instruction_with_an_empty_or_missing_part() {
        let (core, _llm, _dir) = testutil::core(noops(20), 200_000);
        let bot = new_bot(&core);
        let (_repo, _p) = named_project(&core, "alpha");
        let full = json!({
            "title": "T", "goal": "g", "acceptance": "a", "solution_space": "s", "project": "alpha",
            "scope": {"paths": ["src/**"], "invariants": "inv"},
        });
        let refused = |args: serde_json::Value, what: String| {
            let (core, bot) = (core.clone(), bot.clone());
            async move {
                let (out, err) = call_tool(&core, &bot, "task_create", args).await;
                assert!(err, "{what}: {out}");
                out
            }
        };
        for part in ["goal", "scope", "acceptance", "solution_space"] {
            let mut args = full.clone();
            args.as_object_mut().unwrap().remove(part);
            refused(args, format!("without {part}")).await;
            if part != "scope" {
                let mut args = full.clone();
                args[part] = json!("  ");
                let out = refused(args, format!("empty {part}")).await;
                assert!(out.contains(&format!("`{part}` is empty")), "{out}");
            }
        }
        let mut args = full.clone();
        args["scope"] = json!({"paths": ["src/**"], "invariants": ""});
        let out = refused(args, "empty invariants".into()).await;
        assert!(out.contains("`scope.invariants` is empty"), "{out}");
        let mut args = full.clone();
        args["scope"] = json!({"invariants": "inv"});
        let out = refused(args, "no paths in a project".into()).await;
        assert!(out.contains("`scope.paths` is empty"), "{out}");
        let mut args = full.clone();
        args["scope"]["paths"] = json!(["../other"]);
        let out = refused(args, "a glob outside the repository".into()).await;
        assert!(out.contains("relative to the repository root"), "{out}");
        assert!(list(&core, Some(bot.id), true).unwrap().is_empty());

        // Outside a project nothing is merged, so the globs may be left out.
        let mut args = full.clone();
        args.as_object_mut().unwrap().remove("project");
        args["scope"] = json!({"invariants": "inv"});
        let (out, err) = call_tool(&core, &bot, "task_create", args).await;
        assert!(!err, "{out}");
    }

    /// A task in a temp repository that may change `src/**` only, and its first turn: one commit that adds
    /// `src/a.txt` (in scope), adds `extra.txt` and deletes `README.md` (both out of scope). `checked`: the
    /// scope check is on (it is off by default); the turn then ends in a report card, else in the handover.
    async fn out_of_scope_turn(
        core: &Arc<Core>,
        bot: &Bot,
        checked: bool,
    ) -> (tempfile::TempDir, Task) {
        core.db.set_setting(crate::i18n::LANG_KEY, &"ja").unwrap();
        if checked {
            core.db.set_setting(crate::scope::CHECK_KEY, &true).unwrap();
        }
        let repo = crate::worktree::tests::temp_repo();
        let project = projects::create(core, repo.path().to_str().unwrap(), None, None)
            .unwrap()
            .project;
        let mut input = TaskInput {
            project_id: Some(project.id),
            ..TaskInput::brief("Edit", "add src/a.txt")
        };
        input.scope.paths = vec!["src/**".into()];
        let t = create(core, bot.id, &input).unwrap();
        if checked {
            eventually(|| !reports::list(core, Some(bot.id), 0).unwrap().is_empty()).await;
        } else {
            eventually(|| handed_over(core, bot)).await;
        }
        eventually(|| status_is(core, t.id, "done")).await;
        (repo, t)
    }

    const OUT_OF_SCOPE_WORK: &str = "mkdir src && echo a > src/a.txt && echo n > extra.txt && git rm -q README.md && git add -A && git commit -qm work";

    /// The task's turn went to the bot as system input (a merged turn without decisions).
    fn handed_over(core: &Core, bot: &Bot) -> bool {
        bot_inputs(core, bot)
            .iter()
            .any(|i| i.contains("Task #1 \"Edit\" done"))
    }

    fn answer_scope(core: &Arc<Core>, bot: &Bot, option: usize) -> reports::Entry {
        let e = reports::list(core, Some(bot.id), 0).unwrap().remove(0);
        let f = crate::forms::get(core, e.form_id.unwrap()).unwrap();
        let q = f
            .questions
            .iter()
            .find(|q| q.id == reports::SCOPE_ID)
            .unwrap();
        let answer = crate::forms::Answer {
            id: q.id.clone(),
            selected: vec![q.options[option].clone()],
            other: String::new(),
        };
        crate::forms::answer(core, f.id, &[answer]).unwrap();
        e
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn changes_outside_the_scope_hold_the_merge_until_the_user_accepts_them() {
        let (core, _llm, _dir) = testutil::core(
            vec![
                bash("c1", OUT_OF_SCOPE_WORK),
                ScriptedLlm::text("Edited"),
                filed("added src/a.txt"),
                ScriptedLlm::text("Reported."),
                // Reopened by the user's 「取り込む」: nothing to change.
                ScriptedLlm::text("Nothing to change"),
                filed("accepted as it is"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (repo, t) = out_of_scope_turn(&core, &bot, true).await;
        let main = repo.path();

        // Not merged; the turn's report became a card with the harness's decision, and no bot turn started.
        assert_eq!(get(&core, t.id).unwrap().merge_state, "held");
        assert_eq!(git(main, &["log", "--format=%s"]), "init");
        let inputs = bot_inputs(&core, &bot);
        assert!(
            inputs.len() == 1 && inputs[0].starts_with("<harness-note kind=\"report\""),
            "{inputs:?}"
        );
        let e = &reports::list(&core, Some(bot.id), 0).unwrap()[0];
        assert_eq!(e.task_id, Some(t.id));
        assert!(
            e.body.explanation.contains("取り込みを止めています")
                && e.body
                    .explanation
                    .contains("- 削除: `README.md`\n- 追加: `extra.txt`")
                && !e.body.explanation.contains("src/a.txt"),
            "{}",
            e.body.explanation
        );
        assert!(
            e.body.outcome.contains("(harness) Not merged: branch"),
            "{}",
            e.body.outcome
        );
        let d = &e.body.decisions[0];
        assert_eq!(
            (
                d.id.as_str(),
                d.options.as_slice(),
                d.recommended.as_deref()
            ),
            (
                reports::SCOPE_ID,
                &[
                    "取り込む".to_owned(),
                    "取り込まずにタスクへ戻して直させる".to_owned()
                ][..],
                Some("取り込まずにタスクへ戻して直させる")
            )
        );

        answer_scope(&core, &bot, 0);
        eventually(|| handed_over(&core, &bot)).await;
        assert_eq!(get(&core, t.id).unwrap().merge_state, "merged");
        assert_eq!(git(main, &["log", "--format=%s"]), "work\ninit");
        assert!(main.join("extra.txt").exists() && !main.join("README.md").exists());
        let scope = crate::scope::of_task(&core, t.id).unwrap().unwrap();
        assert_eq!(
            (scope.paths, scope.may_delete),
            (
                vec!["src/**".to_owned(), "extra.txt".to_owned()],
                vec!["README.md".to_owned()]
            )
        );
        assert!(reports::list(&core, Some(bot.id), 0).unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn changes_outside_the_scope_go_back_to_the_task_when_the_user_refuses_them() {
        let (core, _llm, _dir) = testutil::core(
            vec![
                bash("c1", OUT_OF_SCOPE_WORK),
                ScriptedLlm::text("Edited"),
                filed("added src/a.txt"),
                ScriptedLlm::text("Reported."),
                // Sent back by the user: takes the out-of-scope changes back.
                bash(
                    "c2",
                    "git rm -q extra.txt && git checkout -q main -- README.md && git commit -qm undo",
                ),
                ScriptedLlm::text("Took them back"),
                filed("undid the changes outside the scope"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        let (repo, t) = out_of_scope_turn(&core, &bot, true).await;
        let main = repo.path();
        assert_eq!(get(&core, t.id).unwrap().merge_state, "held");

        // task_merge does not get around the scope, and the open card is not posted again.
        let (out, err) = call_tool(&core, &bot, "task_merge", json!({"id": t.id})).await;
        assert!(!err && out.contains("outside the task's scope"), "{out}");
        assert_eq!(git(main, &["log", "--format=%s"]), "init");
        assert_eq!(reports::list(&core, Some(bot.id), 0).unwrap().len(), 1);

        answer_scope(&core, &bot, 1);
        eventually(|| handed_over(&core, &bot)).await;
        let told = thread::load_live(&core, t.thread_id)
            .unwrap()
            .1
            .iter()
            .map(thread::visible_text)
            .any(|m| m.contains("[out_of_scope] The changes outside your scope are not merged"));
        assert!(told);
        assert_eq!(get(&core, t.id).unwrap().merge_state, "merged");
        assert_eq!(git(main, &["log", "--format=%s"]), "undo\nwork\ninit");
        assert!(!main.join("extra.txt").exists() && main.join("README.md").exists());
        // The scope is as the instruction set it.
        let scope = crate::scope::of_task(&core, t.id).unwrap().unwrap();
        assert_eq!(scope.paths, ["src/**"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_the_scope_check_off_changes_outside_the_scope_are_merged_and_listed_to_the_bot() {
        let (core, _llm, _dir) = testutil::core(
            vec![
                bash("c1", OUT_OF_SCOPE_WORK),
                ScriptedLlm::text("Edited"),
                filed("added src/a.txt"),
                ScriptedLlm::text("Reported."),
                ScriptedLlm::text("Relayed"),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let bot = new_bot(&core);
        // The setting is left unset: off by default.
        let (repo, t) = out_of_scope_turn(&core, &bot, false).await;
        let main = repo.path();

        // Merged with the addition and the deletion outside the scope, and no card.
        assert_eq!(get(&core, t.id).unwrap().merge_state, "merged");
        assert_eq!(git(main, &["log", "--format=%s"]), "work\ninit");
        assert!(main.join("extra.txt").exists() && !main.join("README.md").exists());
        assert!(reports::list(&core, Some(bot.id), 0).unwrap().is_empty());
        // The handover lists the files outside the scope on one line, next to the merge.
        let inputs = bot_inputs(&core, &bot);
        let handover = inputs
            .iter()
            .find(|i| i.contains("Task #1 \"Edit\" done"))
            .unwrap();
        let line = handover
            .lines()
            .find(|l| l.starts_with("Merged into `main`: "))
            .unwrap_or_default();
        assert!(
            line.ends_with(
                " Outside the task's scope (not held: the scope check is off): deleted README.md, \
                 added extra.txt."
            ),
            "{handover}"
        );
        // The scope is as the instruction set it.
        let scope = crate::scope::of_task(&core, t.id).unwrap().unwrap();
        assert_eq!(scope.paths, ["src/**"]);
    }

    /// S2 of design-crate-split: a task's tools with the coding tools from the tool registry are those of before
    /// it (`testdata/s2_task_tools_golden.json`, written by `task_tools` of 765334f), under each kind of bot tool
    /// setting. `S2_GOLDEN_WRITE=1` writes the file instead.
    #[test]
    fn a_tasks_tools_are_those_of_before_the_registry() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let mut out = serde_json::Map::new();
        let settings: [(&str, &[&str], bool); 3] = [
            ("all", &[], false),
            ("some", &["bash", "edit", "web_fetch"], false),
            ("some_tasks_only", &["bash", "image_generate"], true),
        ];
        for (i, (key, names, tasks_only)) in settings.into_iter().enumerate() {
            let bot = bots::create(
                &core,
                &bots::BotInput {
                    name: format!("B{i}"),
                    model: "test/m".into(),
                    tools: names.iter().map(|s| s.to_string()).collect(),
                    tools_tasks_only: tasks_only,
                    ..Default::default()
                },
            )
            .unwrap();
            let defs = agent::tool_defs(&task_tools(&core, &bot, bot.thread_id, 1, None));
            out.insert(
                key.into(),
                serde_json::json!({
                    "names": defs.iter().map(|d| d.name.clone()).collect::<Vec<_>>(),
                    "hash": prefix::tools_hash(&defs),
                }),
            );
        }
        let got = serde_json::Value::Object(out);
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/testdata/s2_task_tools_golden.json"
        );
        if std::env::var_os("S2_GOLDEN_WRITE").is_some() {
            std::fs::write(path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
        }
        let want: serde_json::Value =
            serde_json::from_str(include_str!("testdata/s2_task_tools_golden.json")).unwrap();
        assert_eq!(got, want);
    }
}
