//! OWNER: Forget. The forget agent: a search pass proposes deletions/rewrites for a target, the user
//! reviews the before/after diff, `apply` hard-deletes in one transaction, and a verify pass re-searches.
//! Deleted content is never written to logs, stats, tracing or the audit (counts only). The agent's own
//! `forget` threads are deleted as soon as each pass ends.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{anyhow, bail};
use futures::future::BoxFuture;
use ioti_router::{
    Content, Context, Message, Model, StopReason, StreamOptions, SystemBlock, ToolDef,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx, ToolOutput};
use crate::memory::FullText;
use crate::{Core, CoreEvent, now_ms, thread};

mod skills;

/// Threads the forget agent may search: never its own threads (`forget_jobs.thread_id`).
/// ?1 = bot id (NULL = all): the bot's own thread and the threads of its tasks.
const THREAD_SCOPE: &str = "t.id NOT IN (SELECT thread_id FROM forget_jobs WHERE thread_id IS NOT NULL) \
     AND (?1 IS NULL OR t.bot_id = ?1)";
/// What a thread `t` is, as the forget agent reads it: bot (a default conversation), channel, task, skill (a
/// skill review's), or thread.
const THREAD_KIND: &str = "CASE WHEN EXISTS (SELECT 1 FROM bots WHERE thread_id = t.id) THEN 'bot' \
     WHEN t.platform IS NOT NULL THEN 'channel' \
     WHEN EXISTS (SELECT 1 FROM tasks WHERE thread_id = t.id) THEN 'task' \
     WHEN EXISTS (SELECT 1 FROM skill_reviews WHERE thread_id = t.id) THEN 'skill' ELSE 'thread' END";
/// Memories the bot sees: its own, those of the projects it leads, and the shared and the speakers' ones (every
/// bot's, design-crate-split 5.3).
const MEMORY_SCOPE: &str = "(?1 IS NULL OR (m.scope_kind = 'bot' AND m.scope_id = ?1) \
     OR (m.scope_kind = 'project' AND m.scope_id IN (SELECT id FROM projects WHERE bot_id = ?1)) \
     OR m.scope_kind NOT IN ('bot', 'project'))";
/// Hooks of the projects the bot leads.
const HOOK_SCOPE: &str =
    "(?1 IS NULL OR h.project_id IN (SELECT id FROM projects WHERE bot_id = ?1))";
const TASK_SCOPE: &str = "(?1 IS NULL OR k.bot_id = ?1)";
const REPORT_SCOPE: &str = "(?1 IS NULL OR r.bot_id = ?1)";
/// Speakers who wrote in the bot's threads or whom memories are kept about (`speakers` and their memories are
/// shared by all bots).
const SPEAKER_SCOPE: &str = "(?1 IS NULL OR s.id IN (SELECT e.speaker_id FROM events e JOIN threads t ON t.id = e.thread_id \
     WHERE t.bot_id = ?1) OR s.id IN (SELECT m.scope_id FROM memories m WHERE m.scope_kind = 'speaker'))";

const TOOL_OUTPUTS: &str = "tool-outputs/";

const READ_TOOLS: &[&str] = &[
    "read_event",
    "read_tool_output",
    "search_events",
    "search_hooks",
    "search_tasks",
    "search_reports",
    "search_forms",
    "search_memories",
    "search_skills",
    "search_speakers",
    "read_skill_file",
];
const PROPOSE_TOOLS: &[&str] = &[
    "delete_event",
    "delete_memory",
    "delete_report",
    "delete_form",
    "delete_tool_output_file",
    "delete_skill",
    "delete_skill_file",
    "rewrite_event",
    "rewrite_hook_field",
    "rewrite_memory",
    "rewrite_skill_file",
    "rewrite_skill_line",
    "rewrite_speaker_name",
    "rewrite_task_field",
];
const VERIFY_TOOLS: &[&str] = &["report_residual"];
const RESIDUAL_KINDS: &[&str] = &[
    "memory",
    "event",
    "task",
    "hook",
    "report",
    "form",
    "tool_output",
    "skill",
    "skill_file",
    "skill_events",
    "skill_feedback",
    "speaker",
];

const SEARCH_PROMPT: &str = "You are the forget agent. The user wants something permanently erased from an assistant's \
memories and history. Find every place the target appears or is implied: memories, conversation events, \
sub-agent task titles and notes, project hooks (name and command), the report queue (task reports with their decisions), answer forms (questions put to the user and the answers), tool \
output files referenced by events, and skills: automatic and stashed skills, saved old versions of skills, and the \
skill history and feedback lines (search_skills), and the names of the people who spoke to the assistant in its \
places (search_speakers). search_memories and search_events find any of the query's \
words (Japanese needs no spaces); try names, synonyms and related terms. Read candidates before proposing. Delete items that \
are entirely about the target; rewrite items that mix the target with other useful information so the target is gone \
and the rest survives. Deleting a tool call or tool result event also deletes its pair. Rewriting an event replaces \
all its text parts with the new text; tool calls are kept and thinking is dropped. Every proposal needs a short reason \
that does not repeat the forgotten content. You only propose; the user reviews and applies. When done, reply with a \
one-line summary that does not repeat the forgotten content.";

const VERIFY_PROMPT: &str = "You verify that a forget operation succeeded. Search thoroughly for anything that still \
contains or implies the target: memories, conversation events, task titles and notes, project hooks, the report \
queue, answer forms, referenced tool output files, and skills (search_skills: automatic and stashed skills, saved \
old versions, history and feedback lines), and speaker names (search_speakers). \
search_memories and search_events find any of the query's words (Japanese needs no spaces); try names, synonyms and \
related terms. Call report_residual once for every remaining item. Never repeat the forgotten content. When done, reply DONE.";

// ---------- public API ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    pub bot_id: Option<i64>,
    /// Wiped to "" once the job is done or discarded.
    pub target: String,
    /// searching|ready|applying|verifying|done|failed|discarded
    pub state: String,
    pub created_at: i64,
    /// Items the verify pass still found (refs only).
    pub residuals: Vec<Residual>,
    pub audit: Option<Audit>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Residual {
    /// memory|event|task|hook|report|form|tool_output|skill|skill_file|skill_events|skill_feedback|speaker
    pub kind: String,
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Audit {
    pub ts: i64,
    pub deleted_memories: i64,
    pub deleted_events: i64,
    pub rewritten_events: i64,
    /// Rewritten memories, task and hook fields, deleted reports, forms and tool output files, and the skill items
    /// (deleted skills, changed skill files and lines).
    pub rewritten_other: i64,
    pub residual_hits: i64,
}

/// One row of the before/after diff shown before `apply`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreviewItem {
    pub op: String,
    /// memory|event|task|hook|report|form|tool_output|skill|skill_file|skill_events|skill_feedback|speaker
    pub kind: String,
    pub id: Option<i64>,
    pub path: Option<String>,
    /// Column for rewrite_task_field, rewrite_hook_field and rewrite_skill_line.
    pub field: Option<String>,
    pub reason: String,
    pub before: String,
    /// None = deleted.
    pub after: Option<String>,
}

/// Starts the search pass in the background. Model: setting `forget_model` ("provider/id"), else the bot's model.
pub fn start(core: Arc<Core>, bot_id: Option<i64>, target: String) -> anyhow::Result<i64> {
    let model = resolve_model(&core, bot_id)?;
    let job_id = core.db.with(|c| {
        c.execute(
            "INSERT INTO forget_jobs(bot_id, target, state, created_at) VALUES (?1, ?2, 'searching', ?3)",
            params![bot_id, target, now_ms()],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    core.emit(CoreEvent::ForgetChanged {
        job_id,
        state: "searching".into(),
    });
    let cancel = CancellationToken::new();
    RUNNING
        .lock()
        .unwrap()
        .insert(run_key(&core, job_id), cancel.clone());
    let spawner = core.clone();
    spawner.spawn(async move {
        let r = run_pass(&core, job_id, bot_id, &model, &target, false, cancel).await;
        RUNNING.lock().unwrap().remove(&run_key(&core, job_id));
        let ok = matches!(r, Ok(s) if !matches!(s, StopReason::Error | StopReason::Aborted));
        if !ok {
            tracing::warn!(job_id, "forget search pass failed");
        }
        let sql = if ok {
            "UPDATE forget_jobs SET state = 'ready' WHERE id = ?1 AND state = 'searching'"
        } else {
            "UPDATE forget_jobs SET state = 'failed', plan = '{}' WHERE id = ?1 AND state = 'searching'"
        };
        match core.db.with(|c| Ok(c.execute(sql, [job_id])?)) {
            Ok(n) if n > 0 => core.emit(CoreEvent::ForgetChanged {
                job_id,
                state: if ok { "ready" } else { "failed" }.into(),
            }),
            Ok(_) => {}
            Err(_) => tracing::warn!(job_id, "forget: failed to finish search pass"),
        }
        let _ = checkpoint(&core);
    });
    Ok(job_id)
}

pub fn list(core: &Core) -> anyhow::Result<Vec<Job>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!("{JOB_SELECT} ORDER BY j.id DESC"))?;
        let rows = st.query_map([], job_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

pub fn get(core: &Core, job_id: i64) -> anyhow::Result<Job> {
    core.db
        .with(|c| {
            Ok(c.query_row(
                &format!("{JOB_SELECT} WHERE j.id = ?1"),
                [job_id],
                job_from_row,
            )
            .optional()?)
        })?
        .ok_or_else(|| anyhow!("forget job {job_id} not found"))
}

pub fn preview(core: &Core, job_id: i64) -> anyhow::Result<Vec<PreviewItem>> {
    let data_dir = core.data_dir.clone();
    core.db.with(|c| {
        let plan = load_plan(c, job_id)?;
        let r = resolve(c, &plan)?;
        let mut out = Vec::new();
        for item in &plan.items {
            let it = |op: &str,
                      kind: &str,
                      id: i64,
                      reason: &str,
                      before: String,
                      after: Option<&String>| PreviewItem {
                op: op.into(),
                kind: kind.into(),
                id: Some(id),
                path: None,
                field: None,
                reason: reason.into(),
                before,
                after: after.cloned(),
            };
            match item {
                PlanItem::DeleteMemory { id, reason } => out.push(it(
                    "delete_memory",
                    "memory",
                    *id,
                    reason,
                    memory_text(c, *id)?,
                    None,
                )),
                PlanItem::RewriteMemory {
                    id,
                    text,
                    title,
                    invalidate_note,
                    reason,
                } => out.push(it(
                    "rewrite_memory",
                    "memory",
                    *id,
                    reason,
                    memory_text(c, *id)?,
                    Some(&memory_preview(
                        text,
                        title.as_deref().unwrap_or(""),
                        invalidate_note.as_deref().unwrap_or(""),
                    )),
                )),
                PlanItem::RewriteHookField {
                    id,
                    field,
                    text,
                    reason,
                } => {
                    let col = hook_column(field)?;
                    let before = c
                        .query_row(
                            &format!("SELECT {col} FROM project_hooks WHERE id = ?1"),
                            [id],
                            |r| r.get(0),
                        )
                        .optional()?
                        .unwrap_or_default();
                    out.push(PreviewItem {
                        field: Some(col.into()),
                        ..it(
                            "rewrite_hook_field",
                            "hook",
                            *id,
                            reason,
                            before,
                            Some(text),
                        )
                    });
                }
                PlanItem::RewriteTaskField {
                    id,
                    field,
                    text,
                    reason,
                } => {
                    let col = task_column(field)?;
                    let before = c
                        .query_row(
                            &format!("SELECT {col} FROM tasks WHERE id = ?1"),
                            [id],
                            |r| r.get(0),
                        )
                        .optional()?
                        .unwrap_or_default();
                    out.push(PreviewItem {
                        field: Some(col.into()),
                        ..it(
                            "rewrite_task_field",
                            "task",
                            *id,
                            reason,
                            before,
                            Some(text),
                        )
                    });
                }
                PlanItem::RewriteSpeakerName { id, text, reason } => {
                    let before = c
                        .query_row("SELECT name FROM speakers WHERE id = ?1", [id], |r| {
                            r.get(0)
                        })
                        .optional()?
                        .unwrap_or_default();
                    out.push(PreviewItem {
                        field: Some("name".into()),
                        ..it(
                            "rewrite_speaker_name",
                            "speaker",
                            *id,
                            reason,
                            before,
                            Some(text),
                        )
                    });
                }
                PlanItem::DeleteReport { id, reason } => out.push(it(
                    "delete_report",
                    "report",
                    *id,
                    reason,
                    report_text(c, *id)?,
                    None,
                )),
                PlanItem::DeleteForm { id, reason } => out.push(it(
                    "delete_form",
                    "form",
                    *id,
                    reason,
                    form_text(c, *id)?,
                    None,
                )),
                PlanItem::DeleteSkill { id, reason } => out.push(it(
                    "delete_skill",
                    "skill",
                    *id,
                    reason,
                    crate::skills::get(c, *id)?
                        .map(|s| skills::skill_text(&data_dir, &s))
                        .unwrap_or_else(|| "(skill missing)".into()),
                    None,
                )),
                PlanItem::RewriteSkillFile { path, reason, .. }
                | PlanItem::DeleteSkillFile { path, reason } => {
                    let (op, after) = match item {
                        PlanItem::RewriteSkillFile { text, .. } => {
                            ("rewrite_skill_file", Some(text.clone()))
                        }
                        _ => ("delete_skill_file", None),
                    };
                    out.push(PreviewItem {
                        op: op.into(),
                        kind: "skill_file".into(),
                        id: None,
                        path: Some(path.clone()),
                        field: None,
                        reason: reason.clone(),
                        before: skills::file_text(&data_dir.join(path)),
                        after,
                    });
                }
                PlanItem::RewriteSkillLine {
                    table,
                    id,
                    text,
                    reason,
                } => out.push(PreviewItem {
                    field: Some(skills::line_column(table)?.into()),
                    ..it(
                        "rewrite_skill_line",
                        table,
                        *id,
                        reason,
                        skills::line_text(c, None, table, *id).unwrap_or_default(),
                        Some(text),
                    )
                }),
                PlanItem::DeleteEvent { .. }
                | PlanItem::RewriteEvent { .. }
                | PlanItem::DeleteToolOutputFile { .. } => {}
            }
        }
        for (id, d) in &r.deleted {
            out.push(PreviewItem {
                op: "delete_event".into(),
                kind: "event".into(),
                id: Some(*id),
                path: None,
                field: None,
                reason: d.reason.clone(),
                before: index_text(&d.row.kind, &d.row.body)?,
                after: None,
            });
        }
        for (id, w) in &r.rewritten {
            out.push(PreviewItem {
                op: "rewrite_event".into(),
                kind: "event".into(),
                id: Some(*id),
                path: None,
                field: None,
                reason: w.reason.clone(),
                before: index_text(&w.row.kind, &w.row.body)?,
                after: Some(w.text.clone()),
            });
        }
        for (path, reason) in &r.files {
            let before = std::fs::read(data_dir.join(TOOL_OUTPUTS).join(path))
                .map(|b| clip(&String::from_utf8_lossy(&b), 4000))
                .unwrap_or_else(|_| "(file missing)".into());
            out.push(PreviewItem {
                op: "delete_tool_output_file".into(),
                kind: "tool_output".into(),
                id: None,
                path: Some(path.clone()),
                field: None,
                reason: reason.clone(),
                before,
                after: None,
            });
        }
        Ok(out)
    })
}

/// Applies a `ready` plan in one transaction, scrubs the database file, then runs the verify pass.
/// Resolves when the job is `done` (no residuals) or `failed`.
pub async fn apply(core: Arc<Core>, job_id: i64) -> anyhow::Result<()> {
    let job = get(&core, job_id)?;
    let model = resolve_model(&core, job.bot_id)?;
    if !transition(&core, job_id, "ready", "applying")? {
        bail!("forget job {job_id} is not ready");
    }
    let applied = match core
        .db
        .with(|c| apply_tx(c, &core.data_dir, job_id, job.bot_id))
    {
        Ok(a) => a,
        Err(e) => {
            transition(&core, job_id, "applying", "ready")?;
            return Err(e);
        }
    };
    core.emit(CoreEvent::ForgetChanged {
        job_id,
        state: "verifying".into(),
    });
    for (id, event) in &applied.memory_events {
        crate::memory::fire_logged(&core, "memory", *id, &[event]);
    }
    for thread_id in &applied.threads {
        core.emit(CoreEvent::ThreadChanged {
            thread_id: *thread_id,
        });
    }
    let dir = core.data_dir.join(TOOL_OUTPUTS);
    for path in &applied.files {
        if let Err(e) = std::fs::remove_file(dir.join(path))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(job_id, "forget: failed to delete a tool output file");
        }
    }
    skills::apply_files(&core, job_id, &applied.skill_files);
    scrub(&core)?;

    let r = run_pass(
        &core,
        job_id,
        job.bot_id,
        &model,
        &job.target,
        true,
        CancellationToken::new(),
    )
    .await;
    let ok = matches!(r, Ok(s) if !matches!(s, StopReason::Error | StopReason::Aborted));
    if !ok {
        tracing::warn!(job_id, "forget verify pass failed");
    }
    let state = core.db.with(|c| {
        let residuals = load_plan(c, job_id)?.residuals.len() as i64;
        let state = if ok && residuals == 0 { "done" } else { "failed" };
        c.execute("UPDATE forget_audit SET residual_hits = ?2 WHERE id = ?1", params![applied.audit_id, residuals])?;
        c.execute(
            "UPDATE forget_jobs SET state = ?2, target = CASE WHEN ?2 = 'done' THEN '' ELSE target END WHERE id = ?1",
            params![job_id, state],
        )?;
        Ok(state)
    })?;
    scrub(&core)?;
    core.emit(CoreEvent::ForgetChanged {
        job_id,
        state: state.into(),
    });
    Ok(())
}

/// Drops the plan and the target. Cancels a running search pass.
pub fn discard(core: &Core, job_id: i64) -> anyhow::Result<()> {
    if let Some(t) = RUNNING.lock().unwrap().remove(&run_key(core, job_id)) {
        t.cancel();
    }
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE forget_jobs SET state = 'discarded', plan = '{}', target = '' \
             WHERE id = ?1 AND state IN ('searching', 'ready', 'failed')",
            [job_id],
        )?)
    })?;
    if n == 0 {
        bail!("forget job {job_id} cannot be discarded");
    }
    checkpoint(core)?;
    core.emit(CoreEvent::ForgetChanged {
        job_id,
        state: "discarded".into(),
    });
    Ok(())
}

/// Startup cleanup after a crash: no pass is running yet, so leftover `forget` threads (which hold found
/// content) are deleted, and interrupted jobs are settled. `apply` commits plan wipe and `verifying` together,
/// so an `applying` job with a plan was never applied and can be re-applied.
pub fn recover(core: &Core) -> anyhow::Result<()> {
    let changed = core.db.with(|c| {
        let tx = c.transaction()?;
        let mut changed = Vec::new();
        {
            let mut st = tx.prepare("SELECT id, state, plan FROM forget_jobs WHERE state IN ('searching', 'applying', 'verifying')")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
            for row in rows {
                let (id, state, plan) = row?;
                let to = if state == "applying" && plan != "{}" { "ready" } else { "failed" };
                changed.push((id, to));
            }
        }
        for (id, to) in &changed {
            let sql = if *to == "ready" {
                "UPDATE forget_jobs SET state = 'ready' WHERE id = ?1"
            } else {
                "UPDATE forget_jobs SET state = 'failed', plan = '{}' WHERE id = ?1"
            };
            tx.execute(sql, [id])?;
        }
        // The agents' threads (they hold found content); their rows' column goes NULL with them.
        tx.execute(
            "DELETE FROM threads WHERE id IN (SELECT thread_id FROM forget_jobs WHERE thread_id IS NOT NULL)",
            [],
        )?;
        tx.commit()?;
        Ok(changed)
    })?;
    checkpoint(core)?;
    for (job_id, state) in changed {
        core.emit(CoreEvent::ForgetChanged {
            job_id,
            state: state.into(),
        });
    }
    Ok(())
}

// ---------- plan ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PlanItem {
    DeleteMemory {
        id: i64,
        reason: String,
    },
    /// Also replaces `title` ('' = derived from the new text) and `invalidate_note` ('' when omitted),
    /// so neither can keep the forgotten content.
    RewriteMemory {
        id: i64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invalidate_note: Option<String>,
        reason: String,
    },
    DeleteEvent {
        id: i64,
        reason: String,
    },
    RewriteEvent {
        id: i64,
        text: String,
        reason: String,
    },
    RewriteHookField {
        id: i64,
        field: String,
        text: String,
        reason: String,
    },
    DeleteToolOutputFile {
        path: String,
        reason: String,
    },
    RewriteTaskField {
        id: i64,
        field: String,
        text: String,
        reason: String,
    },
    /// The name a speaker showed last (`speakers.name`); their messages keep the names in their marks.
    RewriteSpeakerName {
        id: i64,
        text: String,
        reason: String,
    },
    /// The whole report with its decision items and answers.
    DeleteReport {
        id: i64,
        reason: String,
    },
    /// The whole answer form with its questions and answers.
    DeleteForm {
        id: i64,
        reason: String,
    },
    /// An automatic or stashed skill with all it keeps: directory, stash, saved versions and its rows.
    DeleteSkill {
        id: i64,
        reason: String,
    },
    /// A file under skills-managed/, skills-stash/ or skill-versions/ (path from the data directory).
    RewriteSkillFile {
        path: String,
        text: String,
        reason: String,
    },
    DeleteSkillFile {
        path: String,
        reason: String,
    },
    /// skill_events.summary or skill_feedback.note (`id` is the rowid).
    RewriteSkillLine {
        table: String,
        id: i64,
        text: String,
        reason: String,
    },
}

impl PlanItem {
    /// A later proposal for the same object replaces the earlier one.
    fn key(&self) -> String {
        match self {
            Self::DeleteMemory { id, .. } | Self::RewriteMemory { id, .. } => {
                format!("memory:{id}")
            }
            Self::DeleteEvent { id, .. } | Self::RewriteEvent { id, .. } => format!("event:{id}"),
            Self::RewriteHookField { id, field, .. } => format!("hook:{id}:{field}"),
            Self::RewriteTaskField { id, field, .. } => format!("task:{id}:{field}"),
            Self::RewriteSpeakerName { id, .. } => format!("speaker:{id}"),
            Self::DeleteReport { id, .. } => format!("report:{id}"),
            Self::DeleteForm { id, .. } => format!("form:{id}"),
            Self::DeleteToolOutputFile { path, .. } => format!("file:{path}"),
            Self::DeleteSkill { id, .. } => format!("skill:{id}"),
            Self::RewriteSkillFile { path, .. } | Self::DeleteSkillFile { path, .. } => {
                format!("skill_file:{path}")
            }
            Self::RewriteSkillLine { table, id, .. } => format!("{table}:{id}"),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Plan {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<PlanItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    residuals: Vec<Residual>,
}

fn load_plan(c: &Connection, job_id: i64) -> anyhow::Result<Plan> {
    let s: String = c
        .query_row(
            "SELECT plan FROM forget_jobs WHERE id = ?1",
            [job_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| anyhow!("forget job {job_id} not found"))?;
    Ok(serde_json::from_str(&s)?)
}

/// Read-modify-write of the plan, only while the job is in `state`.
fn update_plan(
    c: &Connection,
    job_id: i64,
    state: &str,
    f: impl FnOnce(&mut Plan),
) -> anyhow::Result<()> {
    let s: String = c
        .query_row(
            "SELECT plan FROM forget_jobs WHERE id = ?1 AND state = ?2",
            params![job_id, state],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| anyhow!("the forget job is no longer {state}"))?;
    let mut plan: Plan = serde_json::from_str(&s)?;
    f(&mut plan);
    c.execute(
        "UPDATE forget_jobs SET plan = ?2 WHERE id = ?1",
        params![job_id, serde_json::to_string(&plan)?],
    )?;
    Ok(())
}

struct EventRow {
    thread_id: i64,
    kind: String,
    body: String,
}

struct DeletedEvent {
    row: EventRow,
    reason: String,
}

struct RewrittenEvent {
    row: EventRow,
    new_body: String,
    /// Plain text of the new body (events_fts + preview).
    text: String,
    reason: String,
}

/// The plan expanded against current rows: paired tool calls/results and referenced tool output files.
#[derive(Default)]
struct Resolved {
    deleted: BTreeMap<i64, DeletedEvent>,
    rewritten: BTreeMap<i64, RewrittenEvent>,
    /// Paths relative to `data_dir/tool-outputs/` -> reason.
    files: BTreeMap<String, String>,
}

fn resolve(c: &Connection, plan: &Plan) -> anyhow::Result<Resolved> {
    let mut r = Resolved::default();
    let mut queue: Vec<(i64, String)> = Vec::new();
    for item in &plan.items {
        match item {
            PlanItem::DeleteEvent { id, reason } => queue.push((*id, reason.clone())),
            PlanItem::DeleteToolOutputFile { path, reason } => {
                r.files.insert(path.clone(), reason.clone());
            }
            // The copies of the images it shows (`report_images`).
            PlanItem::DeleteReport { id, .. } => {
                let body: Option<String> = c
                    .query_row("SELECT body FROM task_reports WHERE id = ?1", [id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                for path in tool_output_refs(&body.unwrap_or_default()) {
                    r.files
                        .entry(path)
                        .or_insert_with(|| "referenced by a deleted report".into());
                }
            }
            _ => {}
        }
    }
    while let Some((id, reason)) = queue.pop() {
        if r.deleted.contains_key(&id) {
            continue;
        }
        let Some(row) = load_event(c, id)? else {
            continue;
        };
        for pair in paired_events(c, id, &row)? {
            if !r.deleted.contains_key(&pair) {
                queue.push((pair, "paired tool call/result".into()));
            }
        }
        r.deleted.insert(id, DeletedEvent { row, reason });
    }
    for d in r.deleted.values() {
        for path in tool_output_refs(&d.row.body) {
            r.files
                .entry(path)
                .or_insert_with(|| "referenced by a deleted event".into());
        }
    }
    for item in &plan.items {
        let PlanItem::RewriteEvent { id, text, reason } = item else {
            continue;
        };
        if r.deleted.contains_key(id) {
            continue;
        }
        let Some(row) = load_event(c, *id)? else {
            continue;
        };
        let new_body = rewrite_body(&row.kind, &row.body, text)?;
        let new_text = index_text(&row.kind, &new_body)?;
        // A file whose reference the rewrite removed would be orphaned with the old content.
        let kept = tool_output_refs(&new_body);
        for path in tool_output_refs(&row.body)
            .into_iter()
            .filter(|p| !kept.contains(p))
        {
            r.files
                .entry(path)
                .or_insert_with(|| "reference removed by a rewrite".into());
        }
        r.rewritten.insert(
            *id,
            RewrittenEvent {
                row,
                new_body,
                text: new_text,
                reason: reason.clone(),
            },
        );
    }
    Ok(r)
}

fn load_event(c: &Connection, id: i64) -> anyhow::Result<Option<EventRow>> {
    Ok(c.query_row(
        "SELECT thread_id, kind, body FROM events WHERE id = ?1",
        [id],
        |r| {
            Ok(EventRow {
                thread_id: r.get(0)?,
                kind: r.get(1)?,
                body: r.get(2)?,
            })
        },
    )
    .optional()?)
}

/// Events that must go together with `id`: the results of its tool calls, or the call that produced its result.
fn paired_events(c: &Connection, id: i64, row: &EventRow) -> anyhow::Result<Vec<i64>> {
    if row.kind != "message" {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    match serde_json::from_str::<Message>(&row.body)? {
        Message::Assistant { content, .. } => {
            let mut st = c.prepare(
                "SELECT id FROM events WHERE thread_id = ?1 AND kind = 'message' \
                 AND json_extract(body, '$.role') = 'tool_result' AND json_extract(body, '$.tool_call_id') = ?2",
            )?;
            for part in &content {
                if let Content::ToolCall { id: call_id, .. } = part {
                    for e in
                        st.query_map(params![row.thread_id, call_id], |r| r.get::<_, i64>(0))?
                    {
                        out.push(e?);
                    }
                }
            }
        }
        Message::ToolResult { tool_call_id, .. } => {
            let mut st = c.prepare(
                "SELECT id, body FROM events WHERE thread_id = ?1 AND kind = 'message' \
                 AND json_extract(body, '$.role') = 'assistant' AND instr(body, ?2) > 0",
            )?;
            let rows = st.query_map(params![row.thread_id, tool_call_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for e in rows {
                let (eid, body) = e?;
                if let Message::Assistant { content, .. } = serde_json::from_str::<Message>(&body)?
                    && content
                        .iter()
                        .any(|p| matches!(p, Content::ToolCall { id, .. } if *id == tool_call_id))
                {
                    out.push(eid);
                }
            }
        }
        Message::User { .. } => {}
    }
    out.retain(|e| *e != id);
    Ok(out)
}

/// Replaces all text parts with `text` (at the first text part's position) and drops thinking blocks:
/// signed thinking cannot be edited and unsigned thinking would keep the old content.
fn rewrite_body(kind: &str, body: &str, text: &str) -> anyhow::Result<String> {
    match kind {
        "summary" => Ok(json!({ "text": text }).to_string()),
        "message" => {
            let mut msg: Message = serde_json::from_str(body)?;
            let content = match &mut msg {
                Message::User { content, .. }
                | Message::Assistant { content, .. }
                | Message::ToolResult { content, .. } => content,
            };
            let mut placed = false;
            content.retain_mut(|part| match part {
                Content::Text { text: t } if !placed => {
                    *t = text.into();
                    placed = true;
                    true
                }
                Content::Text { .. } | Content::Thinking { .. } => false,
                _ => true,
            });
            if !placed && !text.is_empty() {
                content.insert(0, Content::Text { text: text.into() });
            }
            Ok(serde_json::to_string(&msg)?)
        }
        other => bail!("cannot rewrite an event of kind {other}"),
    }
}

/// The text events_fts holds for an event body.
pub(crate) fn index_text(kind: &str, body: &str) -> anyhow::Result<String> {
    Ok(match kind {
        "message" => thread::plain_text(&serde_json::from_str(body)?),
        "summary" => serde_json::from_str::<Value>(body)?["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    })
}

/// `tool-outputs/<relative path>` references (spill files are referenced by absolute path in tool results).
fn tool_output_refs(text: &str) -> BTreeSet<String> {
    text.match_indices(TOOL_OUTPUTS)
        .filter_map(|(i, _)| {
            let rest = &text[i + TOOL_OUTPUTS.len()..];
            let end = rest
                .find(|ch: char| ch.is_whitespace() || "\"'`<>()[]{},;\\".contains(ch))
                .unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches(['.', ':']);
            safe_rel(path).ok().map(str::to_string)
        })
        .collect()
}

fn safe_rel(path: &str) -> anyhow::Result<&str> {
    if path.is_empty()
        || !Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        bail!("invalid tool output path");
    }
    Ok(path)
}

fn hook_column(field: &str) -> anyhow::Result<&'static str> {
    Ok(match field {
        "name" => "name",
        "command" => "command",
        _ => bail!("field must be name or command"),
    })
}

fn task_column(field: &str) -> anyhow::Result<&'static str> {
    Ok(match field {
        "title" => "title",
        "note" => "note",
        _ => bail!("field must be title or note"),
    })
}

/// Every text column of an answer form, for search results and the preview.
fn form_text(c: &Connection, id: i64) -> anyhow::Result<String> {
    let row: Option<(String, String, String)> = c
        .query_row(
            "SELECT title, questions, answers FROM user_forms WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((title, questions, answers)) = row else {
        return Ok(String::new());
    };
    Ok(format!(
        "  title: {title}\n  questions: {}\n  answers: {}",
        clip(&questions, 2000),
        clip(&answers, 2000)
    ))
}

/// Every text column of a report queue entry, for search results and the preview.
fn report_text(c: &Connection, id: i64) -> anyhow::Result<String> {
    let row: Option<(String, String, String)> = c
        .query_row(
            "SELECT body, raw, note FROM task_reports WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((body, raw, note)) = row else {
        return Ok(String::new());
    };
    Ok(format!(
        "  body: {}\n  raw: {}\n  note: {note}",
        clip(&body, 2000),
        clip(&raw, 2000)
    ))
}

/// Text plus the title and invalidate note when set (all three can carry the forgotten content).
fn memory_text(c: &Connection, id: i64) -> anyhow::Result<String> {
    let row: Option<(String, String, String)> = c
        .query_row(
            "SELECT text, title, invalidate_note FROM memories WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(row
        .map(|(text, title, note)| memory_preview(&text, &title, &note))
        .unwrap_or_default())
}

fn memory_preview(text: &str, title: &str, note: &str) -> String {
    let mut s = text.to_string();
    if !title.is_empty() {
        s.push_str(&format!("\n[title] {title}"));
    }
    if !note.is_empty() {
        s.push_str(&format!("\n[invalidate_note] {note}"));
    }
    s
}

// ---------- apply ----------

struct Applied {
    audit_id: i64,
    threads: BTreeSet<i64>,
    files: BTreeSet<String>,
    skill_files: skills::FileChanges,
    /// (memory id, changed|removed) for `memory` triggers, fired after the commit.
    memory_events: Vec<(i64, &'static str)>,
}

fn apply_tx(
    c: &mut Connection,
    data_dir: &Path,
    job_id: i64,
    bot_id: Option<i64>,
) -> anyhow::Result<Applied> {
    let tx = c.transaction()?;
    let plan = load_plan(&tx, job_id)?;
    let r = resolve(&tx, &plan)?;
    let now = now_ms();
    let mut threads = BTreeSet::new();
    let (mut deleted_memories, mut rewritten_other) = (0i64, 0i64);
    let mut memory_events = Vec::new();

    for item in &plan.items {
        match item {
            PlanItem::DeleteMemory { id, .. } | PlanItem::RewriteMemory { id, .. } => {
                let owner: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT scope_kind, scope_id FROM memories WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((kind, scope_id)) = owner else {
                    continue;
                };
                // A shared or a speaker's memory may be in any thread's prompt.
                let mem_bot = (kind == crate::bots::KIND).then_some(scope_id);
                let mem_project = (kind == crate::projects::KIND).then_some(scope_id);
                let anywhere = mem_bot.is_none() && mem_project.is_none();
                // Pinned memories live in the frozen prefix of every thread that renders them.
                let mut st = tx.prepare(
                    "SELECT id FROM threads WHERE id NOT IN (SELECT thread_id FROM forget_jobs WHERE thread_id IS NOT NULL) \
                     AND (?3 OR bot_id = ?1 OR (?2 IS NOT NULL AND \
                     (id IN (SELECT thread_id FROM tasks WHERE project_id = ?2) \
                      OR bot_id = (SELECT bot_id FROM projects WHERE id = ?2))))",
                )?;
                for t in st.query_map(params![mem_bot, mem_project, anywhere], |r| {
                    r.get::<_, i64>(0)
                })? {
                    threads.insert(t?);
                }
                if let PlanItem::RewriteMemory {
                    text,
                    title,
                    invalidate_note,
                    ..
                } = item
                {
                    rewritten_other += tx.execute(
                        "UPDATE memories SET text = ?2, title = ?3, invalidate_note = ?4, updated_at = ?5 WHERE id = ?1",
                        params![
                            id,
                            text,
                            title.as_deref().unwrap_or("").trim(),
                            invalidate_note.as_deref().unwrap_or("").trim(),
                            now
                        ],
                    )? as i64;
                    memory_events.push((*id, "changed"));
                } else {
                    deleted_memories +=
                        tx.execute("DELETE FROM memories WHERE id = ?1", [id])? as i64;
                    memory_events.push((*id, "removed"));
                }
            }
            PlanItem::RewriteHookField {
                id, field, text, ..
            } => {
                let col = hook_column(field)?;
                // Hooks are listed in the prompt of the project's tasks.
                let mut st = tx.prepare(
                    "SELECT thread_id FROM tasks WHERE project_id = (SELECT project_id FROM project_hooks WHERE id = ?1)",
                )?;
                for t in st.query_map([id], |r| r.get::<_, i64>(0))? {
                    threads.insert(t?);
                }
                // A name that is already taken (UNIQUE per project and point) fails the whole apply.
                rewritten_other += tx.execute(
                    &format!("UPDATE project_hooks SET {col} = ?2 WHERE id = ?1"),
                    params![id, text],
                )? as i64;
            }
            PlanItem::RewriteTaskField {
                id, field, text, ..
            } => {
                let col = task_column(field)?;
                rewritten_other += tx.execute(
                    &format!("UPDATE tasks SET {col} = ?2, updated_at = ?3 WHERE id = ?1"),
                    params![id, text, now],
                )? as i64;
                // ponytail: only the task's own thread is reset; the orchestrator sees titles via events, cleaned separately.
                let thread: Option<i64> = tx
                    .query_row("SELECT thread_id FROM tasks WHERE id = ?1", [id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                threads.extend(thread);
            }
            PlanItem::RewriteSpeakerName { id, text, .. } => {
                // A name is in no prefix (speaker cards and marks are events, cleaned separately).
                rewritten_other += tx.execute(
                    "UPDATE speakers SET name = ?2 WHERE id = ?1",
                    params![id, text],
                )? as i64;
            }
            PlanItem::DeleteReport { id, .. } => {
                // Queue entries are not in any prefix, so no thread is reset.
                rewritten_other +=
                    tx.execute("DELETE FROM task_reports WHERE id = ?1", [id])? as i64;
            }
            PlanItem::DeleteForm { id, .. } => {
                // Forms are not in any prefix, so no thread is reset.
                rewritten_other += tx.execute("DELETE FROM user_forms WHERE id = ?1", [id])? as i64;
            }
            PlanItem::DeleteEvent { .. }
            | PlanItem::RewriteEvent { .. }
            | PlanItem::DeleteToolOutputFile { .. }
            | PlanItem::DeleteSkill { .. }
            | PlanItem::RewriteSkillFile { .. }
            | PlanItem::DeleteSkillFile { .. }
            | PlanItem::RewriteSkillLine { .. } => {}
        }
    }
    let (skill_changes, skill_files) =
        skills::apply_items(&tx, data_dir, &plan.items, &mut threads)?;
    rewritten_other += skill_changes;

    // The events_ad trigger drops the events_fts row.
    for (id, d) in &r.deleted {
        threads.insert(d.row.thread_id);
        tx.execute("DELETE FROM events WHERE id = ?1", [id])?;
    }
    for (id, w) in &r.rewritten {
        threads.insert(w.row.thread_id);
        tx.execute(
            "UPDATE events SET body = ?2 WHERE id = ?1",
            params![id, w.new_body],
        )?;
        tx.execute("DELETE FROM events_fts WHERE rowid = ?1", [id])?;
        tx.execute(
            "INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)",
            params![id, w.text],
        )?;
    }
    // New epoch: the frozen prefix is rebuilt from the cleaned data on the next request.
    for t in &threads {
        tx.execute("UPDATE threads SET epoch = epoch + 1 WHERE id = ?1", [t])?;
        tx.execute("DELETE FROM prefix_snapshots WHERE thread_id = ?1", [t])?;
    }
    rewritten_other += r.files.len() as i64;

    tx.execute(
        "UPDATE forget_jobs SET plan = '{}', state = 'verifying' WHERE id = ?1",
        [job_id],
    )?;
    tx.execute(
        "INSERT INTO forget_audit(job_id, ts, bot_id, deleted_memories, deleted_events, rewritten_events, rewritten_other, residual_hits) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
        params![job_id, now, bot_id, deleted_memories, r.deleted.len() as i64, r.rewritten.len() as i64, rewritten_other],
    )?;
    let audit_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Applied {
        audit_id,
        threads,
        files: r.files.into_keys().collect(),
        skill_files,
        memory_events,
    })
}

/// Moves WAL frames into the main file (freed pages are zeroed by secure_delete) and rewrites the file.
fn scrub(core: &Core) -> anyhow::Result<()> {
    checkpoint(core)?;
    core.db.with(|c| Ok(c.execute_batch("VACUUM")?))
}

fn checkpoint(core: &Core) -> anyhow::Result<()> {
    core.db
        .with(|c| Ok(c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?))
}

// ---------- jobs ----------

const JOB_SELECT: &str = "SELECT j.id, j.bot_id, j.target, j.state, j.created_at, j.plan, a.ts, a.deleted_memories, \
     a.deleted_events, a.rewritten_events, a.rewritten_other, a.residual_hits \
     FROM forget_jobs j LEFT JOIN forget_audit a ON a.job_id = j.id";

fn job_from_row(r: &rusqlite::Row) -> rusqlite::Result<Job> {
    let plan: String = r.get(5)?;
    let residuals = serde_json::from_str::<Plan>(&plan)
        .map(|p| p.residuals)
        .unwrap_or_default();
    let audit = match r.get::<_, Option<i64>>(6)? {
        Some(ts) => Some(Audit {
            ts,
            deleted_memories: r.get(7)?,
            deleted_events: r.get(8)?,
            rewritten_events: r.get(9)?,
            rewritten_other: r.get(10)?,
            residual_hits: r.get(11)?,
        }),
        None => None,
    };
    Ok(Job {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        target: r.get(2)?,
        state: r.get(3)?,
        created_at: r.get(4)?,
        residuals,
        audit,
    })
}

fn transition(core: &Core, job_id: i64, from: &str, to: &str) -> anyhow::Result<bool> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE forget_jobs SET state = ?3 WHERE id = ?1 AND state = ?2",
            params![job_id, from, to],
        )?)
    })?;
    if n > 0 {
        core.emit(CoreEvent::ForgetChanged {
            job_id,
            state: to.into(),
        });
    }
    Ok(n > 0)
}

fn resolve_model(core: &Core, bot_id: Option<i64>) -> anyhow::Result<Model> {
    let model_ref = match core.db.setting::<String>("forget_model")? {
        Some(m) => m,
        None => {
            let bot =
                bot_id.ok_or_else(|| anyhow!("set forget_model to forget across all bots"))?;
            core.db.with(|c| {
                Ok(
                    c.query_row("SELECT model FROM bots WHERE id = ?1", [bot], |r| {
                        r.get::<_, String>(0)
                    })?,
                )
            })?
        }
    };
    core.catalog
        .get(&model_ref)
        .ok_or_else(|| anyhow!("unknown model {model_ref}"))
}

/// Search passes in flight, keyed by (core, job) so parallel cores (tests) never collide.
static RUNNING: LazyLock<Mutex<HashMap<(usize, i64), CancellationToken>>> =
    LazyLock::new(Default::default);

fn run_key(core: &Core, job_id: i64) -> (usize, i64) {
    (core as *const Core as usize, job_id)
}

// ---------- agent pass ----------

/// Runs one agent pass in a fresh thread the job points at (`forget_jobs.thread_id`), then deletes that thread
/// (it holds found content).
async fn run_pass(
    core: &Arc<Core>,
    job_id: i64,
    bot_id: Option<i64>,
    model: &Model,
    target: &str,
    verify: bool,
    cancel: CancellationToken,
) -> anyhow::Result<StopReason> {
    let sx = Arc::new(Sx {
        core: core.clone(),
        job_id,
        bot_id,
    });
    let mut names: Vec<&'static str> = READ_TOOLS.to_vec();
    names.extend_from_slice(if verify { VERIFY_TOOLS } else { PROPOSE_TOOLS });
    names.sort_unstable();
    let tools: Vec<Arc<dyn Tool>> = names
        .iter()
        .map(|name| {
            Arc::new(ForgetTool {
                name,
                sx: sx.clone(),
            }) as Arc<dyn Tool>
        })
        .collect();

    let thread_id = thread::create(core, None)?;
    core.db.with(|c| {
        c.execute(
            "UPDATE forget_jobs SET thread_id = ?1 WHERE id = ?2",
            params![thread_id, job_id],
        )?;
        Ok(())
    })?;
    let result = async {
        let user = Message::User {
            content: vec![Content::Text {
                text: format!("Target to forget: {target}"),
            }],
            timestamp: now_ms(),
        };
        thread::append_message(core, thread_id, &user)?;
        let mut ctx = Context {
            system: vec![SystemBlock {
                text: if verify { VERIFY_PROMPT } else { SEARCH_PROMPT }.into(),
                cache: None,
            }],
            messages: vec![user],
            tools: tools.iter().map(|t| t.def()).collect(),
        };
        let p = LoopParams {
            llm: core.llm.clone(),
            model: model.clone(),
            tools,
            opts: StreamOptions {
                cancel: Some(cancel.clone()),
                ..Default::default()
            },
            max_steps: if verify { 40 } else { 80 },
            tool_cx: ToolCx {
                thread_id,
                cwd: core.data_dir.clone(),
                cancel,
                spill_dir: None,
                model: None,
            },
            attribution: Attribution {
                thread_kind: "forget".into(),
                scope: bot_id.map(crate::bots::scope),
            },
            slot: None,
        };
        agent::run(core, thread_id, &mut ctx, &p).await
    }
    .await;
    delete_thread(core, thread_id)?;
    result
}

/// Events (and their events_fts rows, via trigger) cascade with the thread.
fn delete_thread(core: &Core, thread_id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        let tx = c.transaction()?;
        thread::delete_tools(&tx, "?1", thread_id)?;
        tx.execute("DELETE FROM threads WHERE id = ?1", [thread_id])?;
        Ok(tx.commit()?)
    })?;
    match std::fs::remove_dir_all(core.data_dir.join(TOOL_OUTPUTS).join(thread_id.to_string())) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// What every forget tool can see: the job and its search scope.
struct Sx {
    core: Arc<Core>,
    job_id: i64,
    bot_id: Option<i64>,
}

struct ForgetTool {
    name: &'static str,
    sx: Arc<Sx>,
}

impl Tool for ForgetTool {
    fn def(&self) -> ToolDef {
        tool_def(self.name)
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let (text, is_error) = match self.sx.handle(self.name, args) {
                Ok(t) => (t, false),
                Err(e) => (e.to_string(), true),
            };
            ToolOutput {
                content: vec![Content::Text { text }],
                is_error,
            }
        })
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    args[key]
        .as_str()
        .ok_or_else(|| anyhow!("missing string argument `{key}`"))
}

fn arg_limit(args: &Value) -> i64 {
    args["limit"].as_i64().unwrap_or(20).clamp(1, 100)
}

fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

impl Sx {
    fn handle(&self, name: &str, args: Value) -> anyhow::Result<String> {
        let b = self.bot_id;
        self.core.db.with(|c| match name {
            "search_memories" => {
                let q = FullText::new(arg_str(&args, "query")?).sql("memories_fts", "m.id", &["m.text", "m.title", "m.invalidate_note"]);
                let mut st = c.prepare(&format!(
                    "{} SELECT m.id, m.visibility, m.text, m.title, m.invalidate_note FROM memories m {} \
                     WHERE {} AND {MEMORY_SCOPE} ORDER BY {}, m.id LIMIT ?2",
                    q.with, q.join, q.filter, q.order
                ))?;
                let rows = st.query_map(params![b, arg_limit(&args)], |r| {
                    let text = memory_preview(&r.get::<_, String>(2)?, &r.get::<_, String>(3)?, &r.get::<_, String>(4)?);
                    Ok(format!("memory {} [{}]: {text}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })?;
                lines(rows)
            }
            "search_events" => {
                let q = FullText::new(arg_str(&args, "query")?).sql("events_fts", "e.id", &["x.text"]);
                let mut st = c.prepare(&format!(
                    "{} SELECT e.id, e.thread_id, {THREAD_KIND}, e.kind, e.body FROM events_fts x \
                     JOIN events e ON e.id = x.rowid JOIN threads t ON t.id = e.thread_id {} \
                     WHERE {} AND {THREAD_SCOPE} ORDER BY {}, e.id LIMIT ?2",
                    q.with, q.join, q.filter, q.order
                ))?;
                let rows = st.query_map(params![b, arg_limit(&args)], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (id, tid, tkind, kind, body) = row?;
                    let mut line = format!("event {id} (thread {tid}, {tkind}, {}): {}", role(&kind, &body), clip(&index_text(&kind, &body)?, 300));
                    let refs = tool_output_refs(&body);
                    if !refs.is_empty() {
                        line += &format!("\n  tool outputs: {}", refs.into_iter().collect::<Vec<_>>().join(", "));
                    }
                    out.push(line);
                }
                Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
            }
            "read_event" => {
                let id = args["id"].as_i64().ok_or_else(|| anyhow!("missing integer argument `id`"))?;
                self.check_event(c, id)?;
                let row = load_event(c, id)?.ok_or_else(|| anyhow!("event {id} not found"))?;
                render_event(&row)
            }
            "search_hooks" => {
                let mut st = c.prepare(&format!(
                    "SELECT h.id, h.project_id, h.point, h.name, h.command FROM project_hooks h WHERE {HOOK_SCOPE} AND \
                     (instr(lower(h.name), lower(?2)) OR instr(lower(h.command), lower(?2))) LIMIT 50"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?], |r| {
                    Ok(format!(
                        "hook {} (project {}, {})\n  name: {}\n  command: {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?
                    ))
                })?;
                lines(rows)
            }
            "search_tasks" => {
                let mut st = c.prepare(&format!(
                    "SELECT k.id, k.status, k.title, k.note FROM tasks k WHERE {TASK_SCOPE} AND \
                     (instr(lower(k.title), lower(?2)) OR instr(lower(k.note), lower(?2))) LIMIT 50"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?], |r| {
                    Ok(format!(
                        "task {} [{}]\n  title: {}\n  note: {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?
                    ))
                })?;
                lines(rows)
            }
            "search_speakers" => {
                let mut st = c.prepare(&format!(
                    "SELECT s.id, s.platform, s.name FROM speakers s WHERE {SPEAKER_SCOPE} AND \
                     instr(lower(s.name), lower(?2)) LIMIT 50"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?], |r| {
                    Ok(format!(
                        "speaker {} ({}): {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?
                    ))
                })?;
                lines(rows)
            }
            "search_reports" => {
                let mut st = c.prepare(&format!(
                    "SELECT r.id FROM task_reports r WHERE {REPORT_SCOPE} AND \
                     (instr(lower(r.body), lower(?2)) OR instr(lower(r.raw), lower(?2)) OR instr(lower(r.note), lower(?2))) \
                     ORDER BY r.id LIMIT 20"
                ))?;
                let ids = st
                    .query_map(params![b, arg_str(&args, "query")?], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let out = ids
                    .into_iter()
                    .map(|id| Ok(format!("report {id}\n{}", report_text(c, id)?)))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
            }
            "search_forms" => {
                let mut st = c.prepare(&format!(
                    "SELECT r.id FROM user_forms r WHERE {REPORT_SCOPE} AND \
                     (instr(lower(r.title), lower(?2)) OR instr(lower(r.questions), lower(?2)) OR instr(lower(r.answers), lower(?2))) \
                     ORDER BY r.id LIMIT 20"
                ))?;
                let ids = st
                    .query_map(params![b, arg_str(&args, "query")?], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let out = ids
                    .into_iter()
                    .map(|id| Ok(format!("form {id}\n{}", form_text(c, id)?)))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
            }
            "read_tool_output" => {
                let path = safe_rel(arg_str(&args, "path")?)?;
                self.check_file(c, path)?;
                read_chunk(&self.core.data_dir.join(TOOL_OUTPUTS).join(path), &args)
            }
            "search_skills" => skills::search(c, &self.core.data_dir, b, arg_str(&args, "query")?),
            "read_skill_file" => {
                let path = skills::check_file(c, &self.core.data_dir, b, arg_str(&args, "path")?)?;
                read_chunk(&path, &args)
            }
            "report_residual" => {
                let res: Residual = serde_json::from_value(args)?;
                if !RESIDUAL_KINDS.contains(&res.kind.as_str()) {
                    bail!("kind must be one of {}", RESIDUAL_KINDS.join(", "));
                }
                update_plan(c, self.job_id, "verifying", |p| {
                    if !p.residuals.contains(&res) {
                        p.residuals.push(res);
                    }
                })?;
                Ok("reported".into())
            }
            _ => {
                let mut a = args;
                a["op"] = name.into();
                let item: PlanItem = serde_json::from_value(a)?;
                match &item {
                    PlanItem::DeleteMemory { id, .. } | PlanItem::RewriteMemory { id, .. } => {
                        let ok = c.query_row(&format!("SELECT 1 FROM memories m WHERE m.id = ?2 AND {MEMORY_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("memory {id} not found"))?;
                    }
                    PlanItem::DeleteEvent { id, .. } | PlanItem::RewriteEvent { id, .. } => {
                        self.check_event(c, *id)?;
                        if let PlanItem::RewriteEvent { text, .. } = &item {
                            let row = load_event(c, *id)?.ok_or_else(|| anyhow!("event {id} not found"))?;
                            rewrite_body(&row.kind, &row.body, text)?;
                        }
                    }
                    PlanItem::RewriteHookField { id, field, .. } => {
                        hook_column(field)?;
                        let ok = c.query_row(&format!("SELECT 1 FROM project_hooks h WHERE h.id = ?2 AND {HOOK_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("hook {id} not found"))?;
                    }
                    PlanItem::RewriteTaskField { id, field, .. } => {
                        task_column(field)?;
                        let ok = c.query_row(&format!("SELECT 1 FROM tasks k WHERE k.id = ?2 AND {TASK_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("task {id} not found"))?;
                    }
                    PlanItem::RewriteSpeakerName { id, .. } => {
                        let ok = c.query_row(&format!("SELECT 1 FROM speakers s WHERE s.id = ?2 AND {SPEAKER_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("speaker {id} not found"))?;
                    }
                    PlanItem::DeleteReport { id, .. } => {
                        let ok = c.query_row(&format!("SELECT 1 FROM task_reports r WHERE r.id = ?2 AND {REPORT_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("report {id} not found"))?;
                    }
                    PlanItem::DeleteForm { id, .. } => {
                        let ok = c.query_row(&format!("SELECT 1 FROM user_forms r WHERE r.id = ?2 AND {REPORT_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("form {id} not found"))?;
                    }
                    PlanItem::DeleteToolOutputFile { path, .. } => {
                        self.check_file(c, safe_rel(path)?)?;
                    }
                    PlanItem::DeleteSkill { id, .. } => {
                        skills::deletable(c, &self.core.data_dir, b, *id)?;
                    }
                    PlanItem::RewriteSkillFile { path, text, .. } => {
                        skills::check_file(c, &self.core.data_dir, b, path)?;
                        skills::check_rewrite(c, &self.core.data_dir, path, text)?;
                    }
                    PlanItem::DeleteSkillFile { path, .. } => {
                        skills::check_file(c, &self.core.data_dir, b, path)?;
                        skills::check_delete_file(c, &self.core.data_dir, path)?;
                    }
                    PlanItem::RewriteSkillLine { table, id, .. } => {
                        skills::line_text(c, b, table, *id)?;
                    }
                }
                let key = item.key();
                update_plan(c, self.job_id, "searching", |p| {
                    p.items.retain(|i| i.key() != key);
                    p.items.push(item);
                })?;
                Ok("proposed".into())
            }
        })
    }

    fn check_event(&self, c: &Connection, id: i64) -> anyhow::Result<()> {
        c.query_row(
            &format!("SELECT 1 FROM events e JOIN threads t ON t.id = e.thread_id WHERE e.id = ?2 AND {THREAD_SCOPE}"),
            params![self.bot_id, id],
            |_| Ok(()),
        )
        .optional()?
        .ok_or_else(|| anyhow!("event {id} not found"))
    }

    /// Only files referenced by an event in scope are visible.
    fn check_file(&self, c: &Connection, path: &str) -> anyhow::Result<()> {
        c.query_row(
            &format!("SELECT 1 FROM events e JOIN threads t ON t.id = e.thread_id WHERE {THREAD_SCOPE} AND instr(e.body, ?2) > 0 LIMIT 1"),
            params![self.bot_id, format!("{TOOL_OUTPUTS}{path}")],
            |_| Ok(()),
        )
        .optional()?
        .ok_or_else(|| anyhow!("tool output {path} is not referenced by any event in scope"))
    }
}

/// 16000 chars of a file from `args.offset`, with a note on how to read on.
fn read_chunk(path: &Path, args: &Value) -> anyhow::Result<String> {
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let chunk: String = text.chars().skip(offset).take(16_000).collect();
    let total = text.chars().count();
    let end = offset + chunk.chars().count();
    Ok(if end < total {
        format!("{chunk}\n[chars {offset}..{end} of {total}; pass offset={end} for more]")
    } else {
        chunk
    })
}

fn lines(rows: impl Iterator<Item = rusqlite::Result<String>>) -> anyhow::Result<String> {
    let out = rows.collect::<Result<Vec<_>, _>>()?;
    Ok(if out.is_empty() {
        "no matches".into()
    } else {
        out.join("\n")
    })
}

fn role(kind: &str, body: &str) -> String {
    if kind != "message" {
        return kind.to_string();
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["role"].as_str().map(str::to_string))
        .unwrap_or_else(|| "message".into())
}

fn render_event(row: &EventRow) -> anyhow::Result<String> {
    if row.kind != "message" {
        return Ok(format!(
            "{} (thread {}): {}",
            row.kind,
            row.thread_id,
            index_text(&row.kind, &row.body)?
        ));
    }
    let msg: Message = serde_json::from_str(&row.body)?;
    let (head, content) = match &msg {
        Message::User { content, .. } => ("user".to_string(), content),
        Message::Assistant { content, .. } => ("assistant".to_string(), content),
        Message::ToolResult {
            tool_call_id,
            tool_name,
            content,
            ..
        } => (
            format!("tool_result for {tool_call_id} ({tool_name})"),
            content,
        ),
    };
    let mut out = format!("{head} (thread {})", row.thread_id);
    for (i, part) in content.iter().enumerate() {
        out += &match part {
            Content::Text { text } => format!("\n[{i}] text: {text}"),
            Content::Thinking { thinking, .. } => format!("\n[{i}] thinking: {thinking}"),
            Content::Image { mime_type, .. } => format!("\n[{i}] image ({mime_type})"),
            Content::ToolCall {
                id,
                name,
                arguments,
            } => format!("\n[{i}] tool_call {id} {name} {arguments}"),
        };
    }
    Ok(out)
}

fn tool_def(name: &str) -> ToolDef {
    let reason =
        json!({ "type": "string", "description": "Why; must not repeat the forgotten content" });
    let id = |what: &str| json!({ "type": "integer", "description": format!("{what} id") });
    let query = json!({ "type": "string" });
    let limit = json!({ "type": "integer", "description": "Max results (default 20)" });
    let path = json!({ "type": "string", "description": "Path relative to tool-outputs/, as shown by search_events" });
    let skill_path = json!({ "type": "string", "description": "Path as shown by search_skills (from the data directory)" });
    let (description, properties, required): (&str, Value, &[&str]) = match name {
        "search_memories" => (
            "Full-text search over memories in scope (text, title and invalidate note): any of the words.",
            json!({ "query": query, "limit": limit }),
            &["query"],
        ),
        "search_events" => (
            "Full-text search over conversation events in scope: any of the words. Lists referenced tool output files.",
            json!({ "query": query, "limit": limit }),
            &["query"],
        ),
        "read_event" => (
            "Show every part of one event.",
            json!({ "id": id("Event") }),
            &["id"],
        ),
        "search_hooks" => (
            "Case-insensitive substring search over project hooks (name and command).",
            json!({ "query": query }),
            &["query"],
        ),
        "search_tasks" => (
            "Case-insensitive substring search over sub-agent task titles and progress notes.",
            json!({ "query": query }),
            &["query"],
        ),
        "search_speakers" => (
            "Case-insensitive substring search over the names of the people who spoke to the assistant in its places (the name each showed last).",
            json!({ "query": query }),
            &["query"],
        ),
        "search_reports" => (
            "Case-insensitive substring search over the report queue (reports of sub-agent tasks): the structured body (outcome, commits, files, checks, risks, decisions; stored as JSON), the task's final message and the resolve note.",
            json!({ "query": query }),
            &["query"],
        ),
        "search_forms" => (
            "Case-insensitive substring search over answer forms (decisions a bot put to the user): the title, the questions with their options and reasons, and the user's answers (stored as JSON).",
            json!({ "query": query }),
            &["query"],
        ),
        "read_tool_output" => (
            "Read a tool output file referenced by an event in scope (16000 chars per call).",
            json!({ "path": path, "offset": { "type": "integer", "description": "Char offset" } }),
            &["path"],
        ),
        "search_skills" => (
            "Case-insensitive substring search over skills: automatic and stashed skills (name and description), the skill history and feedback lines, and every file of automatic skills (skills-managed/, archived ones included), stashed skills (skills-stash/) and saved old versions of any skill (skill-versions/). The user's own live skills are not searched and cannot be changed.",
            json!({ "query": query }),
            &["query"],
        ),
        "read_skill_file" => (
            "Read a skill file found by search_skills (16000 chars per call).",
            json!({ "path": skill_path, "offset": { "type": "integer", "description": "Char offset" } }),
            &["path"],
        ),
        "delete_skill" => (
            "Propose deleting a whole automatic or stashed skill: its files, its saved versions, its history and feedback.",
            json!({ "id": id("Skill"), "reason": reason }),
            &["id", "reason"],
        ),
        "rewrite_skill_file" => (
            "Propose replacing the whole text of a skill file. A skill's own SKILL.md must keep its frontmatter with the same name and a description; the list shows the new description.",
            json!({ "path": skill_path, "text": { "type": "string" }, "reason": reason }),
            &["path", "text", "reason"],
        ),
        "delete_skill_file" => (
            "Propose deleting a skill file: a saved old version, or a supporting file. A skill's own SKILL.md goes only with delete_skill.",
            json!({ "path": skill_path, "reason": reason }),
            &["path", "reason"],
        ),
        "rewrite_skill_line" => (
            "Propose replacing one skill history line (skill_events summary) or feedback note (skill_feedback note).",
            json!({ "table": { "type": "string", "enum": ["skill_events", "skill_feedback"] }, "id": id("Line"), "text": { "type": "string" }, "reason": reason }),
            &["table", "id", "text", "reason"],
        ),
        "delete_memory" => (
            "Propose deleting a memory.",
            json!({ "id": id("Memory"), "reason": reason }),
            &["id", "reason"],
        ),
        "rewrite_memory" => (
            "Propose replacing a memory's text. Its title and invalidate note are replaced too: give new ones, or omit them to derive the title from the new text and clear the note.",
            json!({ "id": id("Memory"), "text": { "type": "string" }, "title": { "type": "string" }, "invalidate_note": { "type": "string" }, "reason": reason }),
            &["id", "text", "reason"],
        ),
        "delete_event" => (
            "Propose deleting an event. Its paired tool call/result is deleted too.",
            json!({ "id": id("Event"), "reason": reason }),
            &["id", "reason"],
        ),
        "rewrite_event" => (
            "Propose replacing all text parts of an event with new text (tool calls kept, thinking dropped).",
            json!({ "id": id("Event"), "text": { "type": "string" }, "reason": reason }),
            &["id", "text", "reason"],
        ),
        "rewrite_hook_field" => (
            "Propose replacing a project hook's name or command.",
            json!({ "id": id("Hook"), "field": { "type": "string", "enum": ["name", "command"] }, "text": { "type": "string" }, "reason": reason }),
            &["id", "field", "text", "reason"],
        ),
        "rewrite_task_field" => (
            "Propose replacing a sub-agent task's title or note.",
            json!({ "id": id("Task"), "field": { "type": "string", "enum": ["title", "note"] }, "text": { "type": "string" }, "reason": reason }),
            &["id", "field", "text", "reason"],
        ),
        "rewrite_speaker_name" => (
            "Propose replacing the name a speaker showed last. The marks of their past messages are events: rewrite those separately.",
            json!({ "id": id("Speaker"), "text": { "type": "string" }, "reason": reason }),
            &["id", "text", "reason"],
        ),
        "delete_report" => (
            "Propose deleting a report queue entry with its body, final message and note.",
            json!({ "id": id("Report"), "reason": reason }),
            &["id", "reason"],
        ),
        "delete_form" => (
            "Propose deleting an answer form with its questions and answers.",
            json!({ "id": id("Form"), "reason": reason }),
            &["id", "reason"],
        ),
        "delete_tool_output_file" => (
            "Propose deleting a tool output file.",
            json!({ "path": path, "reason": reason }),
            &["path", "reason"],
        ),
        "report_residual" => (
            "Report one item that still contains or implies the target. Give id (memory, event, task, hook, report, form, skill, skill_events, skill_feedback, speaker) or path (tool_output, skill_file).",
            json!({
                "kind": { "type": "string", "enum": RESIDUAL_KINDS },
                "id": { "type": "integer" },
                "path": { "type": "string" }
            }),
            &["kind"],
        ),
        other => unreachable!("unknown forget tool {other}"),
    };
    ToolDef {
        name: name.into(),
        description: description.into(),
        parameters: json!({ "type": "object", "properties": properties, "required": required }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use ioti_router::{Catalog, Content, Message, ModelCost, ScriptedLlm, StopReason, Usage};
    use serde_json::json;

    use super::*;

    fn model() -> Model {
        Model {
            provider: "test".into(),
            id: "m".into(),
            name: "m".into(),
            api: "test".into(),
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".into()],
            cost: ModelCost::default(),
            context_window: 100_000,
            max_tokens: 1000,
            headers: Default::default(),
            kind: None,
        }
    }

    fn temp_dir() -> std::path::PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "harness-forget-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn core(turns: Vec<Vec<Content>>) -> Arc<Core> {
        Core::open_in_memory_with(
            temp_dir(),
            Arc::new(ScriptedLlm::new(turns)),
            Arc::new(Catalog::from_models(vec![model()])),
            &[&crate::agent::testutil::SPEAKERS],
        )
        .unwrap()
    }

    /// A thread goes with its tool list: a new thread taking its id must not inherit it
    /// (design-thread-unification 3.4.1).
    #[test]
    fn a_deleted_thread_takes_its_tool_list_along() {
        let core = core(vec![]);
        let t = thread::create(&core, None).unwrap();
        thread::set_tools(&core, t, Some(&["skill".into()])).unwrap();
        delete_thread(&core, t).unwrap();
        let n: i64 = core
            .db
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM tool_lists", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 0);
        let again = thread::create(&core, None).unwrap();
        assert_eq!(again, t, "rowids are reused");
        assert_eq!(thread::tools(&core, again).unwrap(), None);
    }

    fn assistant(content: Vec<Content>) -> Message {
        Message::Assistant {
            content,
            provider: "test".into(),
            model: "m".into(),
            api: "test".into(),
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        }
    }

    fn text(t: &str) -> Content {
        Content::Text { text: t.into() }
    }

    fn insert_event(core: &Core, thread_id: i64, msg: &Message) -> i64 {
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO events(thread_id, epoch, kind, body, created_at) VALUES (?1, 0, 'message', ?2, 0)",
                    params![thread_id, serde_json::to_string(msg)?],
                )?;
                let id = c.last_insert_rowid();
                c.execute("INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)", params![id, thread::plain_text(msg)])?;
                Ok(id)
            })
            .unwrap()
    }

    fn count(core: &Core, sql: &str) -> i64 {
        core.db
            .with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    }

    struct Seed {
        thread: i64,
        mem_zebra: i64,
        user_zebra: i64,
        call: i64,
        result: i64,
        reply: i64,
        unrelated: i64,
    }

    fn seed(core: &Core) -> Seed {
        let (thread, mem_zebra) = core
            .db
            .with(|c| {
                c.execute("INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'test/m', 0)", [])?;
                c.execute("INSERT INTO threads(bot_id, created_at) VALUES (1, 0)", [])?;
                let t = c.last_insert_rowid();
                c.execute("INSERT INTO prefix_snapshots(thread_id, epoch, blocks, hashes) VALUES (?1, 0, '[]', '{}')", [t])?;
                c.execute(
                    "INSERT INTO memories(scope_kind, scope_id, visibility, text, created_at, updated_at) VALUES ('bot', 1, 'pinned', 'favourite animal is a zebra', 0, 0)",
                    [],
                )?;
                let m = c.last_insert_rowid();
                c.execute("INSERT INTO memories(scope_kind, scope_id, visibility, text, created_at, updated_at) VALUES ('bot', 1, 'pinned', 'likes tea', 0, 0)", [])?;
                Ok((t, m))
            })
            .unwrap();
        let spill = core
            .data_dir
            .join(TOOL_OUTPUTS)
            .join(format!("{thread}/c1.txt"));
        std::fs::create_dir_all(spill.parent().unwrap()).unwrap();
        std::fs::write(&spill, "zebra facts in full").unwrap();

        let user_zebra = insert_event(
            core,
            thread,
            &Message::User {
                content: vec![text("my zebra is called Stripes")],
                timestamp: 0,
            },
        );
        let call = insert_event(
            core,
            thread,
            &assistant(vec![Content::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({ "path": "animals" }),
            }]),
        );
        let result = insert_event(
            core,
            thread,
            &Message::ToolResult {
                tool_call_id: "c1".into(),
                tool_name: "read".into(),
                content: vec![text(&format!(
                    "zebra facts; full output at {}",
                    spill.display()
                ))],
                is_error: false,
                timestamp: 0,
            },
        );
        let reply = insert_event(
            core,
            thread,
            &assistant(vec![
                Content::Thinking {
                    thinking: "the zebra again".into(),
                    signature: Some("sig".into()),
                    redacted: false,
                },
                text("What a lovely zebra. Also, tea time!"),
            ]),
        );
        let unrelated = insert_event(
            core,
            thread,
            &Message::User {
                content: vec![text("hello there")],
                timestamp: 0,
            },
        );
        Seed {
            thread,
            mem_zebra,
            user_zebra,
            call,
            result,
            reply,
            unrelated,
        }
    }

    async fn wait_state(rx: &mut crate::events::Receiver, job: i64, want: &[&str]) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Ok(CoreEvent::ForgetChanged { job_id, state }) = rx.recv().await
                    && job_id == job
                    && want.contains(&state.as_str())
                {
                    return state;
                }
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn forget_apply_and_verify() {
        // Ids are deterministic: the seed runs on a fresh in-memory DB (events 1..=5).
        let turns = vec![
            ScriptedLlm::tool_call("t1", "search_memories", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "t2",
                "delete_memory",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            ScriptedLlm::tool_call(
                "t3",
                "delete_event",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            ScriptedLlm::tool_call(
                "t4",
                "delete_event",
                json!({ "id": 3, "reason": "tool output about the target" }),
            ),
            ScriptedLlm::tool_call(
                "t5",
                "rewrite_event",
                json!({ "id": 4, "text": "Tea time!", "reason": "mixed" }),
            ),
            ScriptedLlm::tool_call(
                "t6",
                "delete_memory",
                json!({ "id": 999, "reason": "out of scope" }),
            ),
            ScriptedLlm::text("proposed 4 changes"),
            // verify pass
            ScriptedLlm::tool_call("v1", "search_events", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call("v2", "search_memories", json!({ "query": "zebra" })),
            ScriptedLlm::text("DONE"),
        ];
        let core = core(turns);
        let s = seed(&core);
        assert_eq!((s.mem_zebra, s.user_zebra, s.result, s.reply), (1, 1, 3, 4));
        let mut rx = core.events.subscribe();

        let job = start(core.clone(), Some(1), "my zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM forget_jobs WHERE thread_id IS NOT NULL"
            ),
            0
        );

        let items = preview(&core, job).unwrap();
        let ops: Vec<_> = items
            .iter()
            .map(|i| (i.op.as_str(), i.id, i.path.as_deref()))
            .collect();
        let spill = format!("{}/c1.txt", s.thread);
        assert!(ops.contains(&("delete_memory", Some(1), None)));
        assert!(
            ops.contains(&("delete_event", Some(s.call), None)),
            "paired call is previewed: {ops:?}"
        );
        assert!(ops.contains(&("delete_tool_output_file", None, Some(spill.as_str()))));
        let rewrite = items.iter().find(|i| i.op == "rewrite_event").unwrap();
        assert!(rewrite.before.contains("zebra"));
        assert_eq!(rewrite.after.as_deref(), Some("Tea time!"));
        assert_eq!(items.len(), 6);

        apply(core.clone(), job).await.unwrap();

        assert_eq!(count(&core, "SELECT count(*) FROM memories"), 1);
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'zebra'"
            ),
            0
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'zebra'"
            ),
            0
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'tea'"
            ),
            1
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'hello'"
            ),
            1
        );
        let left: Vec<i64> = core
            .db
            .with(|c| {
                Ok(c.prepare("SELECT id FROM events ORDER BY id")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(
            left,
            vec![s.reply, s.unrelated],
            "tool call deleted with its result"
        );
        let body: String = core
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT body FROM events WHERE id = ?1", [s.reply], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        let Message::Assistant { content, .. } = serde_json::from_str(&body).unwrap() else {
            panic!()
        };
        assert_eq!(content, vec![text("Tea time!")]);

        assert_eq!(
            count(
                &core,
                &format!("SELECT epoch FROM threads WHERE id = {}", s.thread)
            ),
            1
        );
        assert_eq!(count(&core, "SELECT count(*) FROM prefix_snapshots"), 0);
        assert!(!core.data_dir.join(TOOL_OUTPUTS).join(&spill).exists());
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM forget_jobs WHERE thread_id IS NOT NULL"
            ),
            0
        );

        let j = get(&core, job).unwrap();
        assert_eq!(j.state, "done");
        assert_eq!(j.target, "");
        assert!(j.residuals.is_empty());
        let plan: String = core
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT plan FROM forget_jobs WHERE id = ?1", [job], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(plan, "{}");
        let a = j.audit.unwrap();
        assert_eq!(
            (
                a.deleted_memories,
                a.deleted_events,
                a.rewritten_events,
                a.rewritten_other,
                a.residual_hits
            ),
            (1, 3, 1, 1, 0)
        );
    }

    #[tokio::test]
    async fn forget_verify_reports_residuals() {
        let turns = vec![
            ScriptedLlm::tool_call(
                "t1",
                "delete_memory",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            ScriptedLlm::text("done"),
            ScriptedLlm::tool_call("v1", "report_residual", json!({ "kind": "event", "id": 1 })),
            ScriptedLlm::text("DONE"),
        ];
        let core = core(turns);
        seed(&core);
        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "my zebra".into()).unwrap();
        wait_state(&mut rx, job, &["ready"]).await;
        apply(core.clone(), job).await.unwrap();
        let j = get(&core, job).unwrap();
        assert_eq!(j.state, "failed");
        assert_eq!(
            j.residuals,
            vec![Residual {
                kind: "event".into(),
                id: Some(1),
                path: None
            }]
        );
        assert_eq!(j.audit.unwrap().residual_hits, 1);
    }

    #[test]
    fn forget_recover_settles_interrupted_jobs() {
        let core = core(vec![]);
        seed(&core);
        let plan = r#"{"items":[{"op":"delete_memory","id":1,"reason":"r"}]}"#;
        core.db
            .with(|c| {
                for (state, plan) in [("searching", plan), ("applying", plan), ("applying", "{}"), ("verifying", "{}"), ("ready", plan)] {
                    c.execute(
                        "INSERT INTO forget_jobs(bot_id, target, state, plan, created_at) VALUES (1, 'zebra', ?1, ?2, 0)",
                        params![state, plan],
                    )?;
                }
                c.execute("INSERT INTO threads(created_at) VALUES (0)", [])?;
                c.execute(
                    "UPDATE forget_jobs SET thread_id = last_insert_rowid() WHERE state = 'searching'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let forget_thread = count(
            &core,
            "SELECT thread_id FROM forget_jobs WHERE thread_id IS NOT NULL",
        );
        insert_event(
            &core,
            forget_thread,
            &Message::User {
                content: vec![text("found zebra")],
                timestamp: 0,
            },
        );

        recover(&core).unwrap();

        let jobs: Vec<(String, String, String)> = list(&core)
            .unwrap()
            .into_iter()
            .rev()
            .map(|j| {
                (
                    j.state,
                    j.target,
                    preview(&core, j.id).unwrap().len().to_string(),
                )
            })
            .collect();
        let want = [
            ("failed", "0"),
            ("ready", "1"),
            ("failed", "0"),
            ("failed", "0"),
            ("ready", "1"),
        ];
        assert_eq!(jobs.len(), want.len());
        for ((state, target, items), (ws, wi)) in jobs.iter().zip(want) {
            assert_eq!(
                (state.as_str(), target.as_str(), items.as_str()),
                (ws, "zebra", wi)
            );
        }
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM forget_jobs WHERE thread_id IS NOT NULL"
            ),
            0
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'found'"
            ),
            0
        );
    }

    #[tokio::test]
    async fn forget_discard_wipes_plan() {
        let turns = vec![
            ScriptedLlm::tool_call(
                "t1",
                "delete_memory",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            ScriptedLlm::text("done"),
        ];
        let core = core(turns);
        seed(&core);
        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "my zebra".into()).unwrap();
        wait_state(&mut rx, job, &["ready"]).await;
        assert_eq!(preview(&core, job).unwrap().len(), 1);
        discard(&core, job).unwrap();
        let j = get(&core, job).unwrap();
        assert_eq!((j.state.as_str(), j.target.as_str()), ("discarded", ""));
        assert!(preview(&core, job).unwrap().is_empty());
        assert_eq!(count(&core, "SELECT count(*) FROM memories"), 2);
        assert!(apply(core.clone(), job).await.is_err());
    }

    #[tokio::test]
    async fn forget_project_hook_fields() {
        let core = core(vec![
            ScriptedLlm::tool_call("h1", "search_hooks", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "h2",
                "rewrite_hook_field",
                json!({ "id": 1, "field": "command", "text": "cargo test", "reason": "mixed" }),
            ),
            ScriptedLlm::tool_call(
                "h3",
                "rewrite_hook_field",
                json!({ "id": 1, "field": "name", "text": "tests", "reason": "mixed" }),
            ),
            // Hook 2 belongs to a project bot 2 leads: out of scope, rejected.
            ScriptedLlm::tool_call(
                "h4",
                "rewrite_hook_field",
                json!({ "id": 2, "field": "command", "text": "x", "reason": "out of scope" }),
            ),
            ScriptedLlm::text("proposed"),
            ScriptedLlm::text("DONE"),
        ]);
        let thread = core
            .db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0);
                     INSERT INTO projects(id, name, path, default_branch, bot_id, created_at)
                       VALUES (1, 'p', '/p', 'main', 1, 0), (2, 'q', '/q', 'main', 2, 0);
                     INSERT INTO project_hooks(id, project_id, point, name, command, created_at) VALUES
                       (1, 1, 'pre_merge', 'zebra tests', 'cargo test --features zebra', 0),
                       (2, 2, 'pre_merge', 'zebra', 'echo zebra', 0);
                     INSERT INTO threads(bot_id, created_at) VALUES (1, 0);",
                )?;
                let thread = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO tasks(bot_id, thread_id, project_id, title, model, created_at, updated_at) VALUES (1, ?1, 1, 't', 'test/m', 0, 0)",
                    [thread],
                )?;
                Ok(thread)
            })
            .unwrap();

        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        let ops: Vec<_> = items
            .iter()
            .map(|i| {
                (
                    i.op.as_str(),
                    i.kind.as_str(),
                    i.id,
                    i.field.as_deref(),
                    i.before.as_str(),
                )
            })
            .collect();
        assert_eq!(ops.len(), 2, "{ops:?}");
        assert!(ops.contains(&(
            "rewrite_hook_field",
            "hook",
            Some(1),
            Some("command"),
            "cargo test --features zebra"
        )));
        assert!(ops.contains(&(
            "rewrite_hook_field",
            "hook",
            Some(1),
            Some("name"),
            "zebra tests"
        )));

        apply(core.clone(), job).await.unwrap();
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM project_hooks WHERE id = 1 AND name = 'tests' AND command = 'cargo test'"
            ),
            1
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM project_hooks WHERE id = 2 AND command = 'echo zebra'"
            ),
            1
        );
        // The project's task threads list the hooks in their prompt, so they start a new epoch.
        assert_eq!(
            count(
                &core,
                &format!("SELECT epoch FROM threads WHERE id = {thread}")
            ),
            1
        );
    }

    #[tokio::test]
    async fn forget_task_fields_and_thread() {
        let core = core(vec![
            ScriptedLlm::tool_call("t1", "search_tasks", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "t2",
                "rewrite_task_field",
                json!({ "id": 1, "field": "title", "text": "Animal research", "reason": "mixed" }),
            ),
            ScriptedLlm::tool_call(
                "t3",
                "rewrite_task_field",
                json!({ "id": 1, "field": "note", "text": "half done", "reason": "mixed" }),
            ),
            // Task 2 belongs to bot 2: out of scope, rejected.
            ScriptedLlm::tool_call(
                "t4",
                "rewrite_task_field",
                json!({ "id": 2, "field": "title", "text": "x", "reason": "out of scope" }),
            ),
            ScriptedLlm::tool_call("t5", "search_events", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "t6",
                "delete_event",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            ScriptedLlm::tool_call(
                "t7",
                "delete_event",
                json!({ "id": 2, "reason": "out of scope" }),
            ),
            ScriptedLlm::text("proposed"),
            ScriptedLlm::text("DONE"),
        ]);
        let (t1, t2) = core
            .db
            .with(|c| {
                c.execute("INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0)", [])?;
                c.execute("INSERT INTO threads(bot_id, created_at) VALUES (1, 0)", [])?;
                let t1 = c.last_insert_rowid();
                c.execute("INSERT INTO threads(bot_id, created_at) VALUES (2, 0)", [])?;
                let t2 = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO tasks(bot_id, thread_id, title, model, note, created_at, updated_at) VALUES \
                     (1, ?1, 'Zebra research', 'test/m', 'found the zebra', 0, 0), \
                     (2, ?2, 'Zebra other bot', 'test/m', 'zebra', 0, 0)",
                    params![t1, t2],
                )?;
                Ok((t1, t2))
            })
            .unwrap();
        let msg = Message::User {
            content: vec![text("study the zebra")],
            timestamp: 0,
        };
        assert_eq!(insert_event(&core, t1, &msg), 1);
        assert_eq!(insert_event(&core, t2, &msg), 2);

        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        let ops: Vec<_> = items
            .iter()
            .map(|i| (i.op.as_str(), i.id, i.field.as_deref()))
            .collect();
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert!(ops.contains(&("rewrite_task_field", Some(1), Some("title"))));
        assert!(ops.contains(&("rewrite_task_field", Some(1), Some("note"))));
        assert!(ops.contains(&("delete_event", Some(1), None)));
        let title = items
            .iter()
            .find(|i| i.field.as_deref() == Some("title"))
            .unwrap();
        assert_eq!(title.before, "Zebra research");

        apply(core.clone(), job).await.unwrap();
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM tasks WHERE id = 1 AND title = 'Animal research' AND note = 'half done'"
            ),
            1
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM tasks WHERE id = 2 AND title = 'Zebra other bot'"
            ),
            1
        );
        assert_eq!(count(&core, "SELECT count(*) FROM events WHERE id = 1"), 0);
        assert_eq!(count(&core, "SELECT count(*) FROM events WHERE id = 2"), 1);
        assert_eq!(
            count(&core, &format!("SELECT epoch FROM threads WHERE id = {t1}")),
            1
        );
        assert_eq!(
            count(&core, &format!("SELECT epoch FROM threads WHERE id = {t2}")),
            0
        );
        assert_eq!(get(&core, job).unwrap().state, "done");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_answer_forms() {
        let core = core(vec![
            ScriptedLlm::tool_call("r1", "search_forms", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "r2",
                "delete_form",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            // Form 2 belongs to bot 2: out of scope, rejected.
            ScriptedLlm::tool_call(
                "r3",
                "delete_form",
                json!({ "id": 2, "reason": "out of scope" }),
            ),
            ScriptedLlm::text("proposed"),
            ScriptedLlm::text("DONE"),
        ]);
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0), (2, 2, 0); UPDATE bots SET thread_id = 1 WHERE id = 1; UPDATE bots SET thread_id = 2 WHERE id = 2;
                     INSERT INTO user_forms(id, bot_id, title, questions, answers, created_at)
                       VALUES (1, 1, 'Animals', '[{\"question\":\"horse?\"}]', '[{\"id\":\"1\",\"other\":\"the zebra\"}]', 0),
                              (2, 2, 'Zebra', '[]', '[]', 0);",
                )?;
                Ok(())
            })
            .unwrap();
        // Form 1 has "the zebra" only in the answers.
        let sx = Sx {
            core: core.clone(),
            job_id: 0,
            bot_id: Some(1),
        };
        let found = sx
            .handle("search_forms", json!({ "query": "THE ZEBRA" }))
            .unwrap();
        assert!(
            found.starts_with("form 1\n") && !found.contains("form 2"),
            "{found}"
        );
        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].op.as_str(), items[0].id),
            ("delete_form", Some(1))
        );
        assert!(
            items[0].before.contains("title: Animals"),
            "{}",
            items[0].before
        );
        apply(core.clone(), job).await.unwrap();
        assert_eq!(count(&core, "SELECT count(*) FROM user_forms"), 1);
        assert!(core.db.with(|c| form_text(c, 2)).unwrap().contains("Zebra"));
    }

    /// search_events and search_memories find Japanese words (trigram FTS) and two-character ones.
    #[tokio::test(flavor = "multi_thread")]
    async fn search_finds_japanese_words() {
        let core = core(vec![]);
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0), (2, 2, 0); UPDATE bots SET thread_id = 1 WHERE id = 1; UPDATE bots SET thread_id = 2 WHERE id = 2;
                     INSERT INTO memories(id, scope_kind, scope_id, visibility, text, created_at, updated_at)
                       VALUES (1, 'bot', 1, 'search', '埋め込みの記憶を消す', 0, 0), (2, 'bot', 2, 'search', '埋め込み', 0, 0);",
                )?;
                Ok(())
            })
            .unwrap();
        let user = |t: &str| Message::User {
            content: vec![text(t)],
            timestamp: 0,
        };
        let heat = insert_event(&core, 1, &user("ヒートマップの色を直したい"));
        insert_event(&core, 1, &user("tea time"));
        insert_event(&core, 2, &user("ヒートマップ"));
        let sx = Sx {
            core: core.clone(),
            job_id: 0,
            bot_id: Some(1),
        };
        let events = sx
            .handle("search_events", json!({ "query": "ヒートマップ" }))
            .unwrap();
        assert!(
            events.starts_with(&format!("event {heat} (thread 1,")) && events.lines().count() == 1,
            "{events}"
        );
        let short = sx
            .handle("search_events", json!({ "query": "色" }))
            .unwrap();
        assert!(short.starts_with(&format!("event {heat} ")), "{short}");
        for q in ["埋め込み", "記憶"] {
            let found = sx.handle("search_memories", json!({ "query": q })).unwrap();
            assert!(
                found.starts_with("memory 1 ") && !found.contains("memory 2"),
                "{q}: {found}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_report_queue_entries() {
        let core = core(vec![
            ScriptedLlm::tool_call("r1", "search_reports", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "r2",
                "delete_report",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            // Report 2 belongs to bot 2: out of scope, rejected.
            ScriptedLlm::tool_call(
                "r3",
                "delete_report",
                json!({ "id": 2, "reason": "out of scope" }),
            ),
            ScriptedLlm::text("proposed"),
            ScriptedLlm::text("DONE"),
        ]);
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0), (2, 2, 0); UPDATE bots SET thread_id = 1 WHERE id = 1; UPDATE bots SET thread_id = 2 WHERE id = 2;
                     INSERT INTO task_reports(id, bot_id, body, raw, note, created_at, updated_at)
                       VALUES (1, 1, '{\"outcome\":\"Animals\"}', 'findings', 'horse; the zebra', 0, 0),
                              (2, 2, '{\"outcome\":\"Zebra\"}', 'zebra', 'zebra too', 0, 0);",
                )?;
                Ok(())
            })
            .unwrap();
        // Entry 1 has "the zebra" only in the resolve note.
        let sx = Sx {
            core: core.clone(),
            job_id: 0,
            bot_id: Some(1),
        };
        let found = sx
            .handle("search_reports", json!({ "query": "THE ZEBRA" }))
            .unwrap();
        assert!(found.starts_with("report 1\n"), "{found}");
        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        assert_eq!(
            items.len(),
            1,
            "{:?}",
            items.iter().map(|i| &i.op).collect::<Vec<_>>()
        );
        assert_eq!(
            (items[0].op.as_str(), items[0].id),
            ("delete_report", Some(1))
        );
        assert!(
            items[0]
                .before
                .contains("raw: findings\n  note: horse; the zebra"),
            "{}",
            items[0].before
        );

        apply(core.clone(), job).await.unwrap();
        assert_eq!(count(&core, "SELECT count(*) FROM task_reports"), 1);
        // The out-of-scope report keeps every text column.
        let seen = core.db.with(|c| report_text(c, 2)).unwrap();
        assert!(
            seen.contains("Zebra")
                && seen.contains("raw: zebra")
                && seen.contains("note: zebra too"),
            "{seen}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_report_deletes_the_copies_of_its_images() {
        let core = core(vec![
            ScriptedLlm::tool_call(
                "r1",
                "delete_report",
                json!({ "id": 1, "reason": "about the target" }),
            ),
            ScriptedLlm::text("proposed"),
            ScriptedLlm::text("DONE"),
        ]);
        // As `report_images::localize` writes them: under the author's thread, linked by `file://` URL.
        let dir = core.data_dir.join("tool-outputs/1");
        std::fs::create_dir_all(&dir).unwrap();
        let (shown, other) = (dir.join("report-5-1.png"), dir.join("c1.txt"));
        std::fs::write(&shown, b"\x89PNG").unwrap();
        std::fs::write(&other, "kept").unwrap();
        let body = json!({
            "explanation": format!("![shot](file://{})", shown.display()),
            "outcome": "zebra",
        });
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0); UPDATE bots SET thread_id = 1 WHERE id = 1;",
                )?;
                c.execute(
                    "INSERT INTO task_reports(id, bot_id, body, raw, note, created_at, updated_at)
                       VALUES (1, 1, ?1, '', '', 0, 0)",
                    [body.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        let ops: Vec<(&str, Option<&str>)> = items
            .iter()
            .map(|i| (i.op.as_str(), i.path.as_deref()))
            .collect();
        assert_eq!(
            ops,
            [
                ("delete_report", None),
                ("delete_tool_output_file", Some("1/report-5-1.png"))
            ]
        );
        apply(core.clone(), job).await.unwrap();
        assert_eq!(count(&core, "SELECT count(*) FROM task_reports"), 0);
        assert!(!shown.exists());
        assert!(other.exists());
    }

    #[test]
    fn forget_covers_memory_title_and_invalidate_note() {
        let core = core(vec![]);
        seed(&core);
        let id = core
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO memories(scope_kind, scope_id, visibility, title, text, invalidate_note, created_at, updated_at) \
                     VALUES ('bot', 1, 'indexed', 'zebra stripes', 'animal notes', 'until the zebra moves', 0, 0)",
                    [],
                )?;
                let id = c.last_insert_rowid();
                let plan = format!(
                    r#"{{"items":[{{"op":"rewrite_memory","id":{id},"text":"animal notes","reason":"r"}}]}}"#
                );
                c.execute(
                    "INSERT INTO forget_jobs(bot_id, target, state, plan, created_at) VALUES (1, 'zebra', 'ready', ?1, 0)",
                    [plan],
                )?;
                Ok(id)
            })
            .unwrap();
        let job = count(&core, "SELECT MAX(id) FROM forget_jobs");
        let items = preview(&core, job).unwrap();
        assert!(
            items[0].before.contains("[title] zebra stripes")
                && items[0]
                    .before
                    .contains("[invalidate_note] until the zebra moves")
                && !items[0].after.as_deref().unwrap().contains("zebra"),
            "{items:?}"
        );
        let hits = |q: &str| {
            count(
                &core,
                &format!(
                    "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH '{q}' AND rowid = {id}"
                ),
            )
        };
        assert_eq!(hits("zebra"), 1, "title and note are indexed");
        core.db
            .with(|c| apply_tx(c, &core.data_dir, job, Some(1)))
            .unwrap();
        let (title, note): (String, String) = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT title, invalidate_note FROM memories WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!((title.as_str(), note.as_str()), ("", ""));
        assert_eq!(hits("zebra"), 0);
        assert_eq!(hits("animal"), 1);
    }

    fn skill_md(dir: &std::path::Path, name: &str, description: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
        )
        .unwrap();
    }

    /// SK-F1: automatic, stashed and saved skill text, and the history and feedback lines.
    #[tokio::test]
    async fn forget_covers_skills() {
        let script = |calls: Vec<(&str, Value)>| {
            let mut turns: Vec<Vec<Content>> = calls
                .into_iter()
                .enumerate()
                .map(|(i, (name, args))| ScriptedLlm::tool_call(&format!("s{i}"), name, args))
                .collect();
            turns.push(ScriptedLlm::text("proposed"));
            turns.push(ScriptedLlm::text("DONE"));
            turns
        };
        // Ids follow the scan order: shared `notes` 1, bot 1's managed `tea-notes` 2 and `zebra-care` 3, bot 2's
        // managed `zebra-two` 4; the global `old-zebra` put away by the curator (SK-C1) is inserted as 5.
        let skill_line = "skills-managed/bot-1/tea-notes/SKILL.md";
        let version = "skill-versions/1/1/SKILL.md";
        let core = core(script(vec![
            ("search_skills", json!({ "query": "zebra" })),
            (
                "delete_skill",
                json!({ "id": 3, "reason": "about the target" }),
            ),
            (
                "delete_skill",
                json!({ "id": 5, "reason": "about the target" }),
            ),
            (
                "rewrite_skill_file",
                json!({ "path": skill_line, "text": "---\nname: tea-notes\ndescription: Brewing tea\n---\nSteep 3 minutes.\n", "reason": "mixed" }),
            ),
            (
                "delete_skill_file",
                json!({ "path": version, "reason": "old text" }),
            ),
            (
                "rewrite_skill_line",
                json!({ "table": "skill_events", "id": 1, "text": "patched notes", "reason": "mixed" }),
            ),
            (
                "rewrite_skill_line",
                json!({ "table": "skill_feedback", "id": 1, "text": "", "reason": "about the target" }),
            ),
            // Refused: the user's live skill, another bot's skill, the skill's own SKILL.md as a file, a SKILL.md
            // without its frontmatter, a path outside the skill directories.
            ("delete_skill", json!({ "id": 1, "reason": "user skill" })),
            ("delete_skill", json!({ "id": 4, "reason": "out of scope" })),
            (
                "delete_skill_file",
                json!({ "path": skill_line, "reason": "use delete_skill" }),
            ),
            (
                "rewrite_skill_file",
                json!({ "path": skill_line, "text": "no frontmatter", "reason": "broken" }),
            ),
            (
                "delete_skill_file",
                json!({ "path": "skills/notes/SKILL.md", "reason": "user skill" }),
            ),
        ]));
        let d = core.data_dir.clone();
        let thread = core
            .db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0);
                     INSERT INTO threads(bot_id, created_at) VALUES (1, 0);",
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();
        skill_md(&d.join("skills/notes"), "notes", "Notes", "tea");
        skill_md(
            &d.join("skills-managed/bot-1/tea-notes"),
            "tea-notes",
            "Brewing tea for the zebra keeper",
            "Steep 3 minutes. The zebra likes it cold.",
        );
        let zebra = d.join("skills-managed/bot-1/zebra-care");
        skill_md(
            &zebra,
            "zebra-care",
            "Caring for Stripes the zebra",
            "Feed hay.",
        );
        std::fs::create_dir_all(zebra.join("references")).unwrap();
        std::fs::write(zebra.join("references/diet.md"), "zebra diet").unwrap();
        skill_md(
            &d.join("skills-managed/bot-2/zebra-two"),
            "zebra-two",
            "Another zebra",
            "",
        );
        crate::skills::sync(&core).unwrap();
        let stash = d.join("skills-stash/5/old-zebra");
        skill_md(&stash, "old-zebra", "Zebra stash", "");
        std::fs::create_dir_all(d.join("skill-versions/3/2")).unwrap();
        std::fs::write(d.join("skill-versions/3/2/SKILL.md"), "zebra v0").unwrap();
        std::fs::create_dir_all(d.join("skill-versions/1/1")).unwrap();
        std::fs::write(d.join(version), "notes about the zebra").unwrap();
        core.db
            .with(|c| {
                c.execute_batch(&format!(
                    "INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, description, state, origin_dir, stash_dir,
                       archived_at, archive_reason, created_at)
                       VALUES (5, 'shared', 'all', 0, 'old-zebra', '{stash}', 'Zebra stash', 'archived', '{origin}',
                       '{stash}', 1, 'unused', 0);
                     INSERT INTO skill_events(id, ts, skill_id, name, action, actor, summary)
                       VALUES (1, 0, 1, 'notes', 'patched', 'bot', 'added the zebra keeper'),
                              (2, 0, 3, 'zebra-care', 'patched', 'bot', 'zebra');
                     INSERT INTO skill_versions(event_id, skill_id, rel_path, existed, stored_path)
                       VALUES (1, 1, 'SKILL.md', 1, '{}');
                     INSERT INTO skill_feedback(ts, skill_id, verdict, note) VALUES (0, 1, 'wrong', 'zebra again'),
                       (0, 3, 'helped', 'zebra');",
                    d.join(version).display(),
                    stash = stash.display(),
                    origin = d.join("skills/old-zebra").display()
                ))?;
                Ok(())
            })
            .unwrap();
        let ids = |sql: &str| -> Vec<i64> {
            core.db
                .with(|c| {
                    Ok(c.prepare(sql)?
                        .query_map([], |r| r.get(0))?
                        .collect::<Result<_, _>>()?)
                })
                .unwrap()
        };
        assert_eq!(
            ids("SELECT id FROM skills ORDER BY id"),
            vec![1, 2, 3, 4, 5]
        );

        // Search sees bot 1's and the global skills, not bot 2's.
        let sx = Sx {
            core: core.clone(),
            job_id: 0,
            bot_id: Some(1),
        };
        let found = sx
            .handle("search_skills", json!({ "query": "ZEBRA" }))
            .unwrap();
        for want in [
            "skill 3 (managed)",
            "skill 5 (shared, put away)",
            "skill_events 1 (skill 1 notes): added the zebra keeper",
            "skill_feedback 1 (skill 1 notes): zebra again",
            "skill file skills-managed/bot-1/tea-notes/SKILL.md",
            "skill file skills-managed/bot-1/zebra-care/references/diet.md",
            "skill file skills-stash/5/old-zebra/SKILL.md",
            "skill file skill-versions/1/1/SKILL.md",
        ] {
            assert!(found.contains(want), "{want} in {found}");
        }
        assert!(
            !found.contains("zebra-two") && !found.contains("skills/notes"),
            "{found}"
        );
        assert!(
            sx.handle(
                "read_skill_file",
                json!({ "path": "skills-managed/bot-2/zebra-two/SKILL.md" })
            )
            .is_err()
        );
        assert!(
            sx.handle(
                "read_skill_file",
                json!({ "path": "skills-managed/../skills/notes/SKILL.md" })
            )
            .is_err()
        );

        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        let ops: Vec<_> = items
            .iter()
            .map(|i| (i.op.as_str(), i.kind.as_str(), i.id, i.path.as_deref()))
            .collect();
        assert_eq!(
            ops,
            vec![
                ("delete_skill", "skill", Some(3), None),
                ("delete_skill", "skill", Some(5), None),
                ("rewrite_skill_file", "skill_file", None, Some(skill_line)),
                ("delete_skill_file", "skill_file", None, Some(version)),
                ("rewrite_skill_line", "skill_events", Some(1), None),
                ("rewrite_skill_line", "skill_feedback", Some(1), None),
            ]
        );
        assert!(
            items[0].before.contains("skills-managed/bot-1/zebra-care/")
                && items[0].before.contains("skill-versions/3/"),
            "{}",
            items[0].before
        );
        assert_eq!(items[4].before, "added the zebra keeper");
        assert_eq!(items[4].field.as_deref(), Some("summary"));

        apply(core.clone(), job).await.unwrap();
        assert_eq!(get(&core, job).unwrap().state, "done");
        assert!(!zebra.exists() && !d.join("skill-versions/3").exists());
        assert!(!d.join("skills-stash/5").exists());
        assert!(!d.join(version).exists());
        assert_eq!(ids("SELECT id FROM skills ORDER BY id"), vec![1, 2, 4]);
        assert_eq!(
            ids("SELECT id FROM skill_events WHERE summary LIKE '%zebra%'"),
            Vec::<i64>::new()
        );
        assert_eq!(
            ids("SELECT id FROM skill_feedback WHERE note LIKE '%zebra%'"),
            Vec::<i64>::new()
        );
        let tea = std::fs::read_to_string(d.join(skill_line)).unwrap();
        assert!(!tea.contains("zebra"));
        let (description, hash): (String, String) = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT description, hash FROM skills WHERE id = 2",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(description, "Brewing tea");
        assert_eq!(hash, crate::skills::sha256_hex(tea.as_bytes()));
        // Untouched: the user's live skill and bot 2's skill.
        assert!(d.join("skills/notes/SKILL.md").exists());
        assert!(d.join("skills-managed/bot-2/zebra-two/SKILL.md").exists());
        // The bot's prompt listed the deleted and changed skills.
        assert_eq!(
            count(
                &core,
                &format!("SELECT epoch FROM threads WHERE id = {thread}")
            ),
            1
        );
        let a = get(&core, job).unwrap().audit.unwrap();
        assert_eq!(a.rewritten_other, 6);
    }

    /// A speaker's name (`speakers.name`) is in forget's reach: found by search_speakers within the bot's scope
    /// (who wrote in its threads or whom it keeps memories about) and rewritten by rewrite_speaker_name.
    #[tokio::test(flavor = "multi_thread")]
    async fn forget_speaker_names() {
        let core = core(vec![
            ScriptedLlm::tool_call("s1", "search_speakers", json!({ "query": "zebra" })),
            ScriptedLlm::tool_call(
                "s2",
                "rewrite_speaker_name",
                json!({ "id": 1, "text": "someone", "reason": "named after the target" }),
            ),
            // Speaker 2 only wrote to bot 2: out of scope, rejected.
            ScriptedLlm::tool_call(
                "s3",
                "rewrite_speaker_name",
                json!({ "id": 2, "text": "someone", "reason": "out of scope" }),
            ),
            ScriptedLlm::text("proposed"),
            ScriptedLlm::text("DONE"),
        ]);
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'test/m', 0), (2, 'b', 'test/m', 0);
                     INSERT INTO threads(id, bot_id, platform, address, created_at) VALUES (1, 1, 'discord', '1/1', 0), (2, 2, 'discord', '2/2', 0);
                     INSERT INTO speakers(id, platform, external_id, name, created_at, last_seen_at)
                       VALUES (1, 'discord', '11', 'Zebra fan', 0, 0), (2, 'discord', '22', 'zebra two', 0, 0);
                     INSERT INTO events(thread_id, epoch, kind, body, created_at, origin, speaker_id)
                       VALUES (1, 0, 'message', '{}', 0, 'discord', 1), (2, 0, 'message', '{}', 0, 'discord', 2);",
                )?;
                Ok(())
            })
            .unwrap();
        let sx = Sx {
            core: core.clone(),
            job_id: 0,
            bot_id: Some(1),
        };
        let found = sx
            .handle("search_speakers", json!({ "query": "ZEBRA" }))
            .unwrap();
        assert_eq!(found, "speaker 1 (discord): Zebra fan");

        let mut rx = core.events.subscribe();
        let job = start(core.clone(), Some(1), "zebra".into()).unwrap();
        assert_eq!(
            wait_state(&mut rx, job, &["ready", "failed"]).await,
            "ready"
        );
        let items = preview(&core, job).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].op.as_str(), items[0].id, items[0].before.as_str()),
            ("rewrite_speaker_name", Some(1), "Zebra fan")
        );
        apply(core.clone(), job).await.unwrap();
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM speakers WHERE id = 1 AND name = 'someone'"
            ),
            1
        );
        assert_eq!(
            count(
                &core,
                "SELECT count(*) FROM speakers WHERE id = 2 AND name = 'zebra two'"
            ),
            1
        );
    }
}
