//! OWNER: Forget. The forget agent: a search pass proposes deletions/rewrites for a target, the user
//! reviews the before/after diff, `apply` hard-deletes in one transaction, and a verify pass re-searches.
//! Deleted content is never written to logs, stats, tracing or the audit (counts only). The agent's own
//! `forget` threads are deleted as soon as each pass ends.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{anyhow, bail};
use futures::future::BoxFuture;
use router::{Content, Context, Message, Model, StopReason, StreamOptions, SystemBlock, ToolDef};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx, ToolOutput};
use crate::{Core, CoreEvent, now_ms, thread};

/// Threads the forget agent may search: never its own `forget` threads.
/// ?1 = bot id (NULL = all): the bot's threads plus worker/review threads of projects it leads.
const THREAD_SCOPE: &str = "t.kind != 'forget' AND (?1 IS NULL OR t.bot_id = ?1 OR t.issue_id IN \
     (SELECT i.id FROM issues i JOIN projects p ON p.id = i.project_id WHERE p.bot_id = ?1))";
const MEMORY_SCOPE: &str = "(?1 IS NULL OR m.bot_id = ?1 OR m.project_id IN (SELECT id FROM projects WHERE bot_id = ?1))";
const ISSUE_SCOPE: &str = "(?1 IS NULL OR i.project_id IN (SELECT id FROM projects WHERE bot_id = ?1))";

const TOOL_OUTPUTS: &str = "tool-outputs/";

const READ_TOOLS: &[&str] = &["read_event", "read_tool_output", "search_events", "search_issues", "search_memories"];
const PROPOSE_TOOLS: &[&str] = &[
    "delete_event",
    "delete_issue_comment",
    "delete_memory",
    "delete_tool_output_file",
    "rewrite_event",
    "rewrite_issue_field",
    "rewrite_memory",
];
const VERIFY_TOOLS: &[&str] = &["report_residual"];

const SEARCH_PROMPT: &str = "You are the forget agent. The user wants something permanently erased from an assistant's \
memories and history. Find every place the target appears or is implied: memories, conversation events, issues and \
their comments, and tool output files referenced by events. search_memories and search_events take SQLite FTS5 \
queries; try names, synonyms, related terms and prefixes (word*). Read candidates before proposing. Delete items that \
are entirely about the target; rewrite items that mix the target with other useful information so the target is gone \
and the rest survives. Deleting a tool call or tool result event also deletes its pair. Rewriting an event replaces \
all its text parts with the new text; tool calls are kept and thinking is dropped. Every proposal needs a short reason \
that does not repeat the forgotten content. You only propose; the user reviews and applies. When done, reply with a \
one-line summary that does not repeat the forgotten content.";

const VERIFY_PROMPT: &str = "You verify that a forget operation succeeded. Search thoroughly for anything that still \
contains or implies the target: memories, conversation events, issues and comments, and referenced tool output files. \
search_memories and search_events take SQLite FTS5 queries; try names, synonyms, related terms and prefixes (word*). \
Call report_residual once for every remaining item. Never repeat the forgotten content. When done, reply DONE.";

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
    /// memory|event|issue|issue_comment|tool_output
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
    /// Rewritten memories and issue fields, deleted issue comments and tool output files.
    pub rewritten_other: i64,
    pub residual_hits: i64,
}

/// One row of the before/after diff shown before `apply`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreviewItem {
    pub op: String,
    /// memory|event|issue|issue_comment|tool_output
    pub kind: String,
    pub id: Option<i64>,
    pub path: Option<String>,
    /// Issue field for rewrite_issue_field.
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
    core.emit(CoreEvent::ForgetChanged { job_id, state: "searching".into() });
    let cancel = CancellationToken::new();
    RUNNING.lock().unwrap().insert(run_key(&core, job_id), cancel.clone());
    tokio::spawn(async move {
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
            Ok(n) if n > 0 => {
                core.emit(CoreEvent::ForgetChanged { job_id, state: if ok { "ready" } else { "failed" }.into() })
            }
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
        .with(|c| Ok(c.query_row(&format!("{JOB_SELECT} WHERE j.id = ?1"), [job_id], job_from_row).optional()?))?
        .ok_or_else(|| anyhow!("forget job {job_id} not found"))
}

pub fn preview(core: &Core, job_id: i64) -> anyhow::Result<Vec<PreviewItem>> {
    let data_dir = core.data_dir.clone();
    core.db.with(|c| {
        let plan = load_plan(c, job_id)?;
        let r = resolve(c, &plan)?;
        let mut out = Vec::new();
        for item in &plan.items {
            let it = |op: &str, kind: &str, id: i64, reason: &str, before: String, after: Option<&String>| PreviewItem {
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
                PlanItem::DeleteMemory { id, reason } => {
                    out.push(it("delete_memory", "memory", *id, reason, memory_text(c, *id)?, None))
                }
                PlanItem::RewriteMemory { id, text, reason } => {
                    out.push(it("rewrite_memory", "memory", *id, reason, memory_text(c, *id)?, Some(text)))
                }
                PlanItem::RewriteIssueField { id, field, text, reason } => {
                    let col = issue_column(field)?;
                    let before = c
                        .query_row(&format!("SELECT {col} FROM issues WHERE id = ?1"), [id], |r| r.get(0))
                        .optional()?
                        .unwrap_or_default();
                    out.push(PreviewItem {
                        field: Some(col.into()),
                        ..it("rewrite_issue_field", "issue", *id, reason, before, Some(text))
                    });
                }
                PlanItem::DeleteIssueComment { id, reason } => {
                    let before = c
                        .query_row("SELECT body FROM issue_comments WHERE id = ?1", [id], |r| r.get(0))
                        .optional()?
                        .unwrap_or_default();
                    out.push(it("delete_issue_comment", "issue_comment", *id, reason, before, None));
                }
                PlanItem::DeleteEvent { .. } | PlanItem::RewriteEvent { .. } | PlanItem::DeleteToolOutputFile { .. } => {}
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
    let applied = match core.db.with(|c| apply_tx(c, job_id, job.bot_id)) {
        Ok(a) => a,
        Err(e) => {
            transition(&core, job_id, "applying", "ready")?;
            return Err(e);
        }
    };
    core.emit(CoreEvent::ForgetChanged { job_id, state: "verifying".into() });
    for thread_id in &applied.threads {
        core.emit(CoreEvent::ThreadChanged { thread_id: *thread_id });
    }
    let dir = core.data_dir.join(TOOL_OUTPUTS);
    for path in &applied.files {
        if let Err(e) = std::fs::remove_file(dir.join(path))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(job_id, "forget: failed to delete a tool output file");
        }
    }
    scrub(&core)?;

    let r = run_pass(&core, job_id, job.bot_id, &model, &job.target, true, CancellationToken::new()).await;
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
    core.emit(CoreEvent::ForgetChanged { job_id, state: state.into() });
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
    core.emit(CoreEvent::ForgetChanged { job_id, state: "discarded".into() });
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
        tx.execute("DELETE FROM threads WHERE kind = 'forget'", [])?;
        tx.commit()?;
        Ok(changed)
    })?;
    checkpoint(core)?;
    for (job_id, state) in changed {
        core.emit(CoreEvent::ForgetChanged { job_id, state: state.into() });
    }
    Ok(())
}

// ---------- plan ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PlanItem {
    DeleteMemory { id: i64, reason: String },
    RewriteMemory { id: i64, text: String, reason: String },
    DeleteEvent { id: i64, reason: String },
    RewriteEvent { id: i64, text: String, reason: String },
    RewriteIssueField { id: i64, field: String, text: String, reason: String },
    DeleteIssueComment { id: i64, reason: String },
    DeleteToolOutputFile { path: String, reason: String },
}

impl PlanItem {
    /// A later proposal for the same object replaces the earlier one.
    fn key(&self) -> String {
        match self {
            Self::DeleteMemory { id, .. } | Self::RewriteMemory { id, .. } => format!("memory:{id}"),
            Self::DeleteEvent { id, .. } | Self::RewriteEvent { id, .. } => format!("event:{id}"),
            Self::RewriteIssueField { id, field, .. } => format!("issue:{id}:{field}"),
            Self::DeleteIssueComment { id, .. } => format!("comment:{id}"),
            Self::DeleteToolOutputFile { path, .. } => format!("file:{path}"),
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
        .query_row("SELECT plan FROM forget_jobs WHERE id = ?1", [job_id], |r| r.get(0))
        .optional()?
        .ok_or_else(|| anyhow!("forget job {job_id} not found"))?;
    Ok(serde_json::from_str(&s)?)
}

/// Read-modify-write of the plan, only while the job is in `state`.
fn update_plan(c: &Connection, job_id: i64, state: &str, f: impl FnOnce(&mut Plan)) -> anyhow::Result<()> {
    let s: String = c
        .query_row("SELECT plan FROM forget_jobs WHERE id = ?1 AND state = ?2", params![job_id, state], |r| r.get(0))
        .optional()?
        .ok_or_else(|| anyhow!("the forget job is no longer {state}"))?;
    let mut plan: Plan = serde_json::from_str(&s)?;
    f(&mut plan);
    c.execute("UPDATE forget_jobs SET plan = ?2 WHERE id = ?1", params![job_id, serde_json::to_string(&plan)?])?;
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
            _ => {}
        }
    }
    while let Some((id, reason)) = queue.pop() {
        if r.deleted.contains_key(&id) {
            continue;
        }
        let Some(row) = load_event(c, id)? else { continue };
        for pair in paired_events(c, id, &row)? {
            if !r.deleted.contains_key(&pair) {
                queue.push((pair, "paired tool call/result".into()));
            }
        }
        r.deleted.insert(id, DeletedEvent { row, reason });
    }
    for d in r.deleted.values() {
        for path in tool_output_refs(&d.row.body) {
            r.files.entry(path).or_insert_with(|| "referenced by a deleted event".into());
        }
    }
    for item in &plan.items {
        let PlanItem::RewriteEvent { id, text, reason } = item else { continue };
        if r.deleted.contains_key(id) {
            continue;
        }
        let Some(row) = load_event(c, *id)? else { continue };
        let new_body = rewrite_body(&row.kind, &row.body, text)?;
        let new_text = index_text(&row.kind, &new_body)?;
        // A file whose reference the rewrite removed would be orphaned with the old content.
        let kept = tool_output_refs(&new_body);
        for path in tool_output_refs(&row.body).into_iter().filter(|p| !kept.contains(p)) {
            r.files.entry(path).or_insert_with(|| "reference removed by a rewrite".into());
        }
        r.rewritten.insert(*id, RewrittenEvent { row, new_body, text: new_text, reason: reason.clone() });
    }
    Ok(r)
}

fn load_event(c: &Connection, id: i64) -> anyhow::Result<Option<EventRow>> {
    Ok(c.query_row("SELECT thread_id, kind, body FROM events WHERE id = ?1", [id], |r| {
        Ok(EventRow { thread_id: r.get(0)?, kind: r.get(1)?, body: r.get(2)? })
    })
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
                    for e in st.query_map(params![row.thread_id, call_id], |r| r.get::<_, i64>(0))? {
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
                    && content.iter().any(|p| matches!(p, Content::ToolCall { id, .. } if *id == tool_call_id))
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
                Message::User { content, .. } | Message::Assistant { content, .. } | Message::ToolResult { content, .. } => {
                    content
                }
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
fn index_text(kind: &str, body: &str) -> anyhow::Result<String> {
    Ok(match kind {
        "message" => thread::plain_text(&serde_json::from_str(body)?),
        "summary" => serde_json::from_str::<Value>(body)?["text"].as_str().unwrap_or_default().to_string(),
        _ => String::new(),
    })
}

/// `tool-outputs/<relative path>` references (spill files are referenced by absolute path in tool results).
fn tool_output_refs(text: &str) -> BTreeSet<String> {
    text.match_indices(TOOL_OUTPUTS)
        .filter_map(|(i, _)| {
            let rest = &text[i + TOOL_OUTPUTS.len()..];
            let end = rest.find(|ch: char| ch.is_whitespace() || "\"'`<>()[]{},;\\".contains(ch)).unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches(['.', ':']);
            safe_rel(path).ok().map(str::to_string)
        })
        .collect()
}

fn safe_rel(path: &str) -> anyhow::Result<&str> {
    if path.is_empty() || !Path::new(path).components().all(|c| matches!(c, Component::Normal(_))) {
        bail!("invalid tool output path");
    }
    Ok(path)
}

fn issue_column(field: &str) -> anyhow::Result<&'static str> {
    Ok(match field {
        "title" => "title",
        "body" => "body",
        "acceptance" => "acceptance",
        _ => bail!("field must be title, body or acceptance"),
    })
}

fn memory_text(c: &Connection, id: i64) -> anyhow::Result<String> {
    Ok(c.query_row("SELECT text FROM memories WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or_default())
}

// ---------- apply ----------

struct Applied {
    audit_id: i64,
    threads: BTreeSet<i64>,
    files: BTreeSet<String>,
}

fn apply_tx(c: &mut Connection, job_id: i64, bot_id: Option<i64>) -> anyhow::Result<Applied> {
    let tx = c.transaction()?;
    let plan = load_plan(&tx, job_id)?;
    let r = resolve(&tx, &plan)?;
    let now = now_ms();
    let mut threads = BTreeSet::new();
    let (mut deleted_memories, mut rewritten_other) = (0i64, 0i64);

    for item in &plan.items {
        match item {
            PlanItem::DeleteMemory { id, .. } | PlanItem::RewriteMemory { id, .. } => {
                let owner: Option<(Option<i64>, Option<i64>)> = tx
                    .query_row("SELECT bot_id, project_id FROM memories WHERE id = ?1", [id], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()?;
                let Some((mem_bot, mem_project)) = owner else { continue };
                // Profile memories live in the frozen prefix of every thread that renders them.
                let mut st = tx.prepare(
                    "SELECT id FROM threads WHERE kind != 'forget' AND (bot_id = ?1 OR (?2 IS NOT NULL AND \
                     (issue_id IN (SELECT id FROM issues WHERE project_id = ?2) \
                      OR bot_id = (SELECT bot_id FROM projects WHERE id = ?2))))",
                )?;
                for t in st.query_map(params![mem_bot, mem_project], |r| r.get::<_, i64>(0))? {
                    threads.insert(t?);
                }
                if let PlanItem::RewriteMemory { text, .. } = item {
                    rewritten_other += tx.execute(
                        "UPDATE memories SET text = ?2, updated_at = ?3 WHERE id = ?1",
                        params![id, text, now],
                    )? as i64;
                } else {
                    deleted_memories += tx.execute("DELETE FROM memories WHERE id = ?1", [id])? as i64;
                }
            }
            PlanItem::RewriteIssueField { id, field, text, .. } => {
                let col = issue_column(field)?;
                rewritten_other += tx.execute(&format!("UPDATE issues SET {col} = ?2 WHERE id = ?1"), params![id, text])? as i64;
                issue_threads(&tx, *id, &mut threads)?;
            }
            PlanItem::DeleteIssueComment { id, .. } => {
                let issue: Option<i64> =
                    tx.query_row("SELECT issue_id FROM issue_comments WHERE id = ?1", [id], |r| r.get(0)).optional()?;
                if let Some(issue) = issue {
                    issue_threads(&tx, issue, &mut threads)?;
                    rewritten_other += tx.execute("DELETE FROM issue_comments WHERE id = ?1", [id])? as i64;
                }
            }
            PlanItem::DeleteEvent { .. } | PlanItem::RewriteEvent { .. } | PlanItem::DeleteToolOutputFile { .. } => {}
        }
    }

    // The events_ad trigger drops the events_fts row.
    for (id, d) in &r.deleted {
        threads.insert(d.row.thread_id);
        tx.execute("DELETE FROM events WHERE id = ?1", [id])?;
    }
    for (id, w) in &r.rewritten {
        threads.insert(w.row.thread_id);
        tx.execute("UPDATE events SET body = ?2 WHERE id = ?1", params![id, w.new_body])?;
        tx.execute("DELETE FROM events_fts WHERE rowid = ?1", [id])?;
        tx.execute("INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)", params![id, w.text])?;
    }
    // New epoch: the frozen prefix is rebuilt from the cleaned data on the next request.
    for t in &threads {
        tx.execute("UPDATE threads SET epoch = epoch + 1 WHERE id = ?1", [t])?;
        tx.execute("DELETE FROM prefix_snapshots WHERE thread_id = ?1", [t])?;
    }
    rewritten_other += r.files.len() as i64;

    tx.execute("UPDATE forget_jobs SET plan = '{}', state = 'verifying' WHERE id = ?1", [job_id])?;
    tx.execute(
        "INSERT INTO forget_audit(job_id, ts, bot_id, deleted_memories, deleted_events, rewritten_events, rewritten_other, residual_hits) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
        params![job_id, now, bot_id, deleted_memories, r.deleted.len() as i64, r.rewritten.len() as i64, rewritten_other],
    )?;
    let audit_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Applied { audit_id, threads, files: r.files.into_keys().collect() })
}

fn issue_threads(c: &Connection, issue_id: i64, out: &mut BTreeSet<i64>) -> anyhow::Result<()> {
    let mut st = c.prepare("SELECT id FROM threads WHERE issue_id = ?1 AND kind != 'forget'")?;
    for t in st.query_map([issue_id], |r| r.get::<_, i64>(0))? {
        out.insert(t?);
    }
    Ok(())
}

/// Moves WAL frames into the main file (freed pages are zeroed by secure_delete) and rewrites the file.
fn scrub(core: &Core) -> anyhow::Result<()> {
    checkpoint(core)?;
    core.db.with(|c| Ok(c.execute_batch("VACUUM")?))
}

fn checkpoint(core: &Core) -> anyhow::Result<()> {
    core.db.with(|c| Ok(c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?))
}

// ---------- jobs ----------

const JOB_SELECT: &str = "SELECT j.id, j.bot_id, j.target, j.state, j.created_at, j.plan, a.ts, a.deleted_memories, \
     a.deleted_events, a.rewritten_events, a.rewritten_other, a.residual_hits \
     FROM forget_jobs j LEFT JOIN forget_audit a ON a.job_id = j.id";

fn job_from_row(r: &rusqlite::Row) -> rusqlite::Result<Job> {
    let plan: String = r.get(5)?;
    let residuals = serde_json::from_str::<Plan>(&plan).map(|p| p.residuals).unwrap_or_default();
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
        Ok(c.execute("UPDATE forget_jobs SET state = ?3 WHERE id = ?1 AND state = ?2", params![job_id, from, to])?)
    })?;
    if n > 0 {
        core.emit(CoreEvent::ForgetChanged { job_id, state: to.into() });
    }
    Ok(n > 0)
}

fn resolve_model(core: &Core, bot_id: Option<i64>) -> anyhow::Result<Model> {
    let model_ref = match core.db.setting::<String>("forget_model")? {
        Some(m) => m,
        None => {
            let bot = bot_id.ok_or_else(|| anyhow!("set forget_model to forget across all bots"))?;
            core.db.with(|c| Ok(c.query_row("SELECT model FROM bots WHERE id = ?1", [bot], |r| r.get::<_, String>(0))?))?
        }
    };
    core.catalog.get(&model_ref).ok_or_else(|| anyhow!("unknown model {model_ref}"))
}

/// Search passes in flight, keyed by (core, job) so parallel cores (tests) never collide.
static RUNNING: LazyLock<Mutex<HashMap<(usize, i64), CancellationToken>>> = LazyLock::new(Default::default);

fn run_key(core: &Core, job_id: i64) -> (usize, i64) {
    (core as *const Core as usize, job_id)
}

// ---------- agent pass ----------

/// Runs one agent pass in a fresh `forget` thread, then deletes that thread (it holds found content).
async fn run_pass(
    core: &Arc<Core>,
    job_id: i64,
    bot_id: Option<i64>,
    model: &Model,
    target: &str,
    verify: bool,
    cancel: CancellationToken,
) -> anyhow::Result<StopReason> {
    let sx = Arc::new(Sx { core: core.clone(), job_id, bot_id });
    let mut names: Vec<&'static str> = READ_TOOLS.to_vec();
    names.extend_from_slice(if verify { VERIFY_TOOLS } else { PROPOSE_TOOLS });
    names.sort_unstable();
    let tools: Vec<Arc<dyn Tool>> =
        names.iter().map(|name| Arc::new(ForgetTool { name, sx: sx.clone() }) as Arc<dyn Tool>).collect();

    let thread_id = thread::create(core, "forget", None, None)?;
    let result = async {
        let user = Message::User { content: vec![Content::Text { text: format!("Target to forget: {target}") }], timestamp: now_ms() };
        thread::append_message(core, thread_id, &user)?;
        let mut ctx = Context {
            system: vec![SystemBlock { text: if verify { VERIFY_PROMPT } else { SEARCH_PROMPT }.into(), cache: None }],
            messages: vec![user],
            tools: tools.iter().map(|t| t.def()).collect(),
        };
        let p = LoopParams {
            llm: core.llm.clone(),
            model: model.clone(),
            tools,
            opts: StreamOptions { cancel: Some(cancel.clone()), ..Default::default() },
            max_steps: if verify { 40 } else { 80 },
            tool_cx: ToolCx { thread_id, cwd: core.data_dir.clone(), cancel, spill_dir: None },
            attribution: Attribution { thread_kind: "forget".into(), bot_id, ..Default::default() },
        };
        agent::run(core, thread_id, &mut ctx, &p).await
    }
    .await;
    delete_thread(core, thread_id)?;
    result
}

/// Events (and their events_fts rows, via trigger) cascade with the thread.
fn delete_thread(core: &Core, thread_id: i64) -> anyhow::Result<()> {
    core.db.with(|c| Ok(c.execute("DELETE FROM threads WHERE id = ?1", [thread_id]).map(drop)?))?;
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
            ToolOutput { content: vec![Content::Text { text }], is_error }
        })
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    args[key].as_str().ok_or_else(|| anyhow!("missing string argument `{key}`"))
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
                let mut st = c.prepare(&format!(
                    "SELECT m.id, m.layer, m.text FROM memories_fts JOIN memories m ON m.id = memories_fts.rowid \
                     WHERE memories_fts MATCH ?2 AND {MEMORY_SCOPE} ORDER BY rank LIMIT ?3"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?, arg_limit(&args)], |r| {
                    Ok(format!("memory {} [{}]: {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?;
                lines(rows)
            }
            "search_events" => {
                let mut st = c.prepare(&format!(
                    "SELECT e.id, e.thread_id, t.kind, e.kind, e.body FROM events_fts \
                     JOIN events e ON e.id = events_fts.rowid JOIN threads t ON t.id = e.thread_id \
                     WHERE events_fts MATCH ?2 AND {THREAD_SCOPE} ORDER BY rank LIMIT ?3"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?, arg_limit(&args)], |r| {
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
            "search_issues" => {
                let q = arg_str(&args, "query")?;
                let mut out = Vec::new();
                let mut st = c.prepare(&format!(
                    "SELECT i.id, i.title, i.body, i.acceptance FROM issues i WHERE {ISSUE_SCOPE} AND \
                     (instr(lower(i.title), lower(?2)) OR instr(lower(i.body), lower(?2)) OR instr(lower(i.acceptance), lower(?2))) LIMIT 50"
                ))?;
                for row in st.query_map(params![b, q], |r| {
                    Ok(format!(
                        "issue {}\n  title: {}\n  body: {}\n  acceptance: {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?
                    ))
                })? {
                    out.push(row?);
                }
                let mut st = c.prepare(&format!(
                    "SELECT c.id, c.issue_id, c.author, c.body FROM issue_comments c JOIN issues i ON i.id = c.issue_id \
                     WHERE {ISSUE_SCOPE} AND instr(lower(c.body), lower(?2)) LIMIT 50"
                ))?;
                for row in st.query_map(params![b, q], |r| {
                    Ok(format!(
                        "comment {} on issue {} by {}: {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?
                    ))
                })? {
                    out.push(row?);
                }
                Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
            }
            "read_tool_output" => {
                let path = safe_rel(arg_str(&args, "path")?)?;
                self.check_file(c, path)?;
                let offset = args["offset"].as_u64().unwrap_or(0) as usize;
                let bytes = std::fs::read(self.core.data_dir.join(TOOL_OUTPUTS).join(path))?;
                let text = String::from_utf8_lossy(&bytes);
                let chunk: String = text.chars().skip(offset).take(16_000).collect();
                let total = text.chars().count();
                let end = offset + chunk.chars().count();
                Ok(if end < total { format!("{chunk}\n[chars {offset}..{end} of {total}; pass offset={end} for more]") } else { chunk })
            }
            "report_residual" => {
                let res: Residual = serde_json::from_value(args)?;
                if !["memory", "event", "issue", "issue_comment", "tool_output"].contains(&res.kind.as_str()) {
                    bail!("kind must be memory, event, issue, issue_comment or tool_output");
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
                    PlanItem::RewriteIssueField { id, field, .. } => {
                        issue_column(field)?;
                        let ok = c.query_row(&format!("SELECT 1 FROM issues i WHERE i.id = ?2 AND {ISSUE_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("issue {id} not found"))?;
                    }
                    PlanItem::DeleteIssueComment { id, .. } => {
                        let ok = c
                            .query_row(
                                &format!("SELECT 1 FROM issue_comments c JOIN issues i ON i.id = c.issue_id WHERE c.id = ?2 AND {ISSUE_SCOPE}"),
                                params![b, id],
                                |_| Ok(()),
                            )
                            .optional()?;
                        ok.ok_or_else(|| anyhow!("comment {id} not found"))?;
                    }
                    PlanItem::DeleteToolOutputFile { path, .. } => {
                        self.check_file(c, safe_rel(path)?)?;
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

fn lines(rows: impl Iterator<Item = rusqlite::Result<String>>) -> anyhow::Result<String> {
    let out = rows.collect::<Result<Vec<_>, _>>()?;
    Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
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
        return Ok(format!("{} (thread {}): {}", row.kind, row.thread_id, index_text(&row.kind, &row.body)?));
    }
    let msg: Message = serde_json::from_str(&row.body)?;
    let (head, content) = match &msg {
        Message::User { content, .. } => ("user".to_string(), content),
        Message::Assistant { content, .. } => ("assistant".to_string(), content),
        Message::ToolResult { tool_call_id, tool_name, content, .. } => {
            (format!("tool_result for {tool_call_id} ({tool_name})"), content)
        }
    };
    let mut out = format!("{head} (thread {})", row.thread_id);
    for (i, part) in content.iter().enumerate() {
        out += &match part {
            Content::Text { text } => format!("\n[{i}] text: {text}"),
            Content::Thinking { thinking, .. } => format!("\n[{i}] thinking: {thinking}"),
            Content::Image { mime_type, .. } => format!("\n[{i}] image ({mime_type})"),
            Content::ToolCall { id, name, arguments } => format!("\n[{i}] tool_call {id} {name} {arguments}"),
        };
    }
    Ok(out)
}

fn tool_def(name: &str) -> ToolDef {
    let reason = json!({ "type": "string", "description": "Why; must not repeat the forgotten content" });
    let id = |what: &str| json!({ "type": "integer", "description": format!("{what} id") });
    let query = json!({ "type": "string" });
    let limit = json!({ "type": "integer", "description": "Max results (default 20)" });
    let path = json!({ "type": "string", "description": "Path relative to tool-outputs/, as shown by search_events" });
    let (description, properties, required): (&str, Value, &[&str]) = match name {
        "search_memories" => (
            "Full-text search (SQLite FTS5 query) over memories in scope.",
            json!({ "query": query, "limit": limit }),
            &["query"],
        ),
        "search_events" => (
            "Full-text search (SQLite FTS5 query) over conversation events in scope. Lists referenced tool output files.",
            json!({ "query": query, "limit": limit }),
            &["query"],
        ),
        "read_event" => ("Show every part of one event.", json!({ "id": id("Event") }), &["id"]),
        "search_issues" => (
            "Case-insensitive substring search over issue titles, bodies, acceptance criteria and comments.",
            json!({ "query": query }),
            &["query"],
        ),
        "read_tool_output" => (
            "Read a tool output file referenced by an event in scope (16000 chars per call).",
            json!({ "path": path, "offset": { "type": "integer", "description": "Char offset" } }),
            &["path"],
        ),
        "delete_memory" => ("Propose deleting a memory.", json!({ "id": id("Memory"), "reason": reason }), &["id", "reason"]),
        "rewrite_memory" => (
            "Propose replacing a memory's text.",
            json!({ "id": id("Memory"), "text": { "type": "string" }, "reason": reason }),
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
        "rewrite_issue_field" => (
            "Propose replacing an issue's title, body or acceptance.",
            json!({ "id": id("Issue"), "field": { "type": "string", "enum": ["title", "body", "acceptance"] }, "text": { "type": "string" }, "reason": reason }),
            &["id", "field", "text", "reason"],
        ),
        "delete_issue_comment" => (
            "Propose deleting an issue comment.",
            json!({ "id": id("Comment"), "reason": reason }),
            &["id", "reason"],
        ),
        "delete_tool_output_file" => (
            "Propose deleting a tool output file.",
            json!({ "path": path, "reason": reason }),
            &["path", "reason"],
        ),
        "report_residual" => (
            "Report one item that still contains or implies the target. Give id (memory, event, issue, issue_comment) or path (tool_output).",
            json!({
                "kind": { "type": "string", "enum": ["memory", "event", "issue", "issue_comment", "tool_output"] },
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
                c.execute("INSERT INTO threads(kind, created_at) VALUES ('forget', 0)", [])?;
                Ok(())
            })
            .unwrap();
        let forget_thread = count(&core, "SELECT id FROM threads WHERE kind = 'forget'");
        insert_event(&core, forget_thread, &Message::User { content: vec![text("found zebra")], timestamp: 0 });

        recover(&core).unwrap();

        let jobs: Vec<(String, String, String)> = list(&core).unwrap().into_iter().rev().map(|j| (j.state, j.target, preview(&core, j.id).unwrap().len().to_string())).collect();
        let want = [("failed", "0"), ("ready", "1"), ("failed", "0"), ("failed", "0"), ("ready", "1")];
        assert_eq!(jobs.len(), want.len());
        for ((state, target, items), (ws, wi)) in jobs.iter().zip(want) {
            assert_eq!((state.as_str(), target.as_str(), items.as_str()), (ws, "zebra", wi));
        }
        assert_eq!(count(&core, "SELECT count(*) FROM threads WHERE kind = 'forget'"), 0);
        assert_eq!(count(&core, "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'found'"), 0);
    }

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{anyhow, bail};
use futures::future::BoxFuture;
use router::{Content, Context, Message, Model, StopReason, StreamOptions, SystemBlock, ToolDef};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx, ToolOutput};
use crate::{Core, CoreEvent, now_ms, thread};

/// Threads the forget agent may search: never its own `forget` threads.
/// ?1 = bot id (NULL = all): the bot's threads plus worker/review threads of projects it leads.
const THREAD_SCOPE: &str = "t.kind != 'forget' AND (?1 IS NULL OR t.bot_id = ?1 OR t.issue_id IN \
     (SELECT i.id FROM issues i JOIN projects p ON p.id = i.project_id WHERE p.bot_id = ?1))";
const MEMORY_SCOPE: &str = "(?1 IS NULL OR m.bot_id = ?1 OR m.project_id IN (SELECT id FROM projects WHERE bot_id = ?1))";
const ISSUE_SCOPE: &str = "(?1 IS NULL OR i.project_id IN (SELECT id FROM projects WHERE bot_id = ?1))";

const TOOL_OUTPUTS: &str = "tool-outputs/";

const READ_TOOLS: &[&str] = &["read_event", "read_tool_output", "search_events", "search_issues", "search_memories"];
const PROPOSE_TOOLS: &[&str] = &[
    "delete_event",
    "delete_issue_comment",
    "delete_memory",
    "delete_tool_output_file",
    "rewrite_event",
    "rewrite_issue_field",
    "rewrite_memory",
];
const VERIFY_TOOLS: &[&str] = &["report_residual"];

const SEARCH_PROMPT: &str = "You are the forget agent. The user wants something permanently erased from an assistant's \
memories and history. Find every place the target appears or is implied: memories, conversation events, issues and \
their comments, and tool output files referenced by events. search_memories and search_events take SQLite FTS5 \
queries; try names, synonyms, related terms and prefixes (word*). Read candidates before proposing. Delete items that \
are entirely about the target; rewrite items that mix the target with other useful information so the target is gone \
and the rest survives. Deleting a tool call or tool result event also deletes its pair. Rewriting an event replaces \
all its text parts with the new text; tool calls are kept and thinking is dropped. Every proposal needs a short reason \
that does not repeat the forgotten content. You only propose; the user reviews and applies. When done, reply with a \
one-line summary that does not repeat the forgotten content.";

const VERIFY_PROMPT: &str = "You verify that a forget operation succeeded. Search thoroughly for anything that still \
contains or implies the target: memories, conversation events, issues and comments, and referenced tool output files. \
search_memories and search_events take SQLite FTS5 queries; try names, synonyms, related terms and prefixes (word*). \
Call report_residual once for every remaining item. Never repeat the forgotten content. When done, reply DONE.";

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
    /// memory|event|issue|issue_comment|tool_output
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
    /// Rewritten memories and issue fields, deleted issue comments and tool output files.
    pub rewritten_other: i64,
    pub residual_hits: i64,
}

/// One row of the before/after diff shown before `apply`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreviewItem {
    pub op: String,
    /// memory|event|issue|issue_comment|tool_output
    pub kind: String,
    pub id: Option<i64>,
    pub path: Option<String>,
    /// Issue field for rewrite_issue_field.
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
    core.emit(CoreEvent::ForgetChanged { job_id, state: "searching".into() });
    let cancel = CancellationToken::new();
    RUNNING.lock().unwrap().insert(run_key(&core, job_id), cancel.clone());
    tokio::spawn(async move {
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
            Ok(n) if n > 0 => {
                core.emit(CoreEvent::ForgetChanged { job_id, state: if ok { "ready" } else { "failed" }.into() })
            }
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
        .with(|c| Ok(c.query_row(&format!("{JOB_SELECT} WHERE j.id = ?1"), [job_id], job_from_row).optional()?))?
        .ok_or_else(|| anyhow!("forget job {job_id} not found"))
}

pub fn preview(core: &Core, job_id: i64) -> anyhow::Result<Vec<PreviewItem>> {
    let data_dir = core.data_dir.clone();
    core.db.with(|c| {
        let plan = load_plan(c, job_id)?;
        let r = resolve(c, &plan)?;
        let mut out = Vec::new();
        for item in &plan.items {
            let it = |op: &str, kind: &str, id: i64, reason: &str, before: String, after: Option<&String>| PreviewItem {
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
                PlanItem::DeleteMemory { id, reason } => {
                    out.push(it("delete_memory", "memory", *id, reason, memory_text(c, *id)?, None))
                }
                PlanItem::RewriteMemory { id, text, reason } => {
                    out.push(it("rewrite_memory", "memory", *id, reason, memory_text(c, *id)?, Some(text)))
                }
                PlanItem::RewriteIssueField { id, field, text, reason } => {
                    let col = issue_column(field)?;
                    let before = c
                        .query_row(&format!("SELECT {col} FROM issues WHERE id = ?1"), [id], |r| r.get(0))
                        .optional()?
                        .unwrap_or_default();
                    out.push(PreviewItem {
                        field: Some(col.into()),
                        ..it("rewrite_issue_field", "issue", *id, reason, before, Some(text))
                    });
                }
                PlanItem::DeleteIssueComment { id, reason } => {
                    let before = c
                        .query_row("SELECT body FROM issue_comments WHERE id = ?1", [id], |r| r.get(0))
                        .optional()?
                        .unwrap_or_default();
                    out.push(it("delete_issue_comment", "issue_comment", *id, reason, before, None));
                }
                PlanItem::DeleteEvent { .. } | PlanItem::RewriteEvent { .. } | PlanItem::DeleteToolOutputFile { .. } => {}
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
    let applied = match core.db.with(|c| apply_tx(c, job_id, job.bot_id)) {
        Ok(a) => a,
        Err(e) => {
            transition(&core, job_id, "applying", "ready")?;
            return Err(e);
        }
    };
    core.emit(CoreEvent::ForgetChanged { job_id, state: "verifying".into() });
    for thread_id in &applied.threads {
        core.emit(CoreEvent::ThreadChanged { thread_id: *thread_id });
    }
    let dir = core.data_dir.join(TOOL_OUTPUTS);
    for path in &applied.files {
        if let Err(e) = std::fs::remove_file(dir.join(path))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(job_id, "forget: failed to delete a tool output file");
        }
    }
    scrub(&core)?;

    let r = run_pass(&core, job_id, job.bot_id, &model, &job.target, true, CancellationToken::new()).await;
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
    core.emit(CoreEvent::ForgetChanged { job_id, state: state.into() });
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
    core.emit(CoreEvent::ForgetChanged { job_id, state: "discarded".into() });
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
        tx.execute("DELETE FROM threads WHERE kind = 'forget'", [])?;
        tx.commit()?;
        Ok(changed)
    })?;
    checkpoint(core)?;
    for (job_id, state) in changed {
        core.emit(CoreEvent::ForgetChanged { job_id, state: state.into() });
    }
    Ok(())
}

// ---------- plan ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PlanItem {
    DeleteMemory { id: i64, reason: String },
    RewriteMemory { id: i64, text: String, reason: String },
    DeleteEvent { id: i64, reason: String },
    RewriteEvent { id: i64, text: String, reason: String },
    RewriteIssueField { id: i64, field: String, text: String, reason: String },
    DeleteIssueComment { id: i64, reason: String },
    DeleteToolOutputFile { path: String, reason: String },
}

impl PlanItem {
    /// A later proposal for the same object replaces the earlier one.
    fn key(&self) -> String {
        match self {
            Self::DeleteMemory { id, .. } | Self::RewriteMemory { id, .. } => format!("memory:{id}"),
            Self::DeleteEvent { id, .. } | Self::RewriteEvent { id, .. } => format!("event:{id}"),
            Self::RewriteIssueField { id, field, .. } => format!("issue:{id}:{field}"),
            Self::DeleteIssueComment { id, .. } => format!("comment:{id}"),
            Self::DeleteToolOutputFile { path, .. } => format!("file:{path}"),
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
        .query_row("SELECT plan FROM forget_jobs WHERE id = ?1", [job_id], |r| r.get(0))
        .optional()?
        .ok_or_else(|| anyhow!("forget job {job_id} not found"))?;
    Ok(serde_json::from_str(&s)?)
}

/// Read-modify-write of the plan, only while the job is in `state`.
fn update_plan(c: &Connection, job_id: i64, state: &str, f: impl FnOnce(&mut Plan)) -> anyhow::Result<()> {
    let s: String = c
        .query_row("SELECT plan FROM forget_jobs WHERE id = ?1 AND state = ?2", params![job_id, state], |r| r.get(0))
        .optional()?
        .ok_or_else(|| anyhow!("the forget job is no longer {state}"))?;
    let mut plan: Plan = serde_json::from_str(&s)?;
    f(&mut plan);
    c.execute("UPDATE forget_jobs SET plan = ?2 WHERE id = ?1", params![job_id, serde_json::to_string(&plan)?])?;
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
            _ => {}
        }
    }
    while let Some((id, reason)) = queue.pop() {
        if r.deleted.contains_key(&id) {
            continue;
        }
        let Some(row) = load_event(c, id)? else { continue };
        for pair in paired_events(c, id, &row)? {
            if !r.deleted.contains_key(&pair) {
                queue.push((pair, "paired tool call/result".into()));
            }
        }
        r.deleted.insert(id, DeletedEvent { row, reason });
    }
    for d in r.deleted.values() {
        for path in tool_output_refs(&d.row.body) {
            r.files.entry(path).or_insert_with(|| "referenced by a deleted event".into());
        }
    }
    for item in &plan.items {
        let PlanItem::RewriteEvent { id, text, reason } = item else { continue };
        if r.deleted.contains_key(id) {
            continue;
        }
        let Some(row) = load_event(c, *id)? else { continue };
        let new_body = rewrite_body(&row.kind, &row.body, text)?;
        let new_text = index_text(&row.kind, &new_body)?;
        // A file whose reference the rewrite removed would be orphaned with the old content.
        let kept = tool_output_refs(&new_body);
        for path in tool_output_refs(&row.body).into_iter().filter(|p| !kept.contains(p)) {
            r.files.entry(path).or_insert_with(|| "reference removed by a rewrite".into());
        }
        r.rewritten.insert(*id, RewrittenEvent { row, new_body, text: new_text, reason: reason.clone() });
    }
    Ok(r)
}

fn load_event(c: &Connection, id: i64) -> anyhow::Result<Option<EventRow>> {
    Ok(c.query_row("SELECT thread_id, kind, body FROM events WHERE id = ?1", [id], |r| {
        Ok(EventRow { thread_id: r.get(0)?, kind: r.get(1)?, body: r.get(2)? })
    })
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
                    for e in st.query_map(params![row.thread_id, call_id], |r| r.get::<_, i64>(0))? {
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
                    && content.iter().any(|p| matches!(p, Content::ToolCall { id, .. } if *id == tool_call_id))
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
                Message::User { content, .. } | Message::Assistant { content, .. } | Message::ToolResult { content, .. } => {
                    content
                }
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
fn index_text(kind: &str, body: &str) -> anyhow::Result<String> {
    Ok(match kind {
        "message" => thread::plain_text(&serde_json::from_str(body)?),
        "summary" => serde_json::from_str::<Value>(body)?["text"].as_str().unwrap_or_default().to_string(),
        _ => String::new(),
    })
}

/// `tool-outputs/<relative path>` references (spill files are referenced by absolute path in tool results).
fn tool_output_refs(text: &str) -> BTreeSet<String> {
    text.match_indices(TOOL_OUTPUTS)
        .filter_map(|(i, _)| {
            let rest = &text[i + TOOL_OUTPUTS.len()..];
            let end = rest.find(|ch: char| ch.is_whitespace() || "\"'`<>()[]{},;\\".contains(ch)).unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches(['.', ':']);
            safe_rel(path).ok().map(str::to_string)
        })
        .collect()
}

fn safe_rel(path: &str) -> anyhow::Result<&str> {
    if path.is_empty() || !Path::new(path).components().all(|c| matches!(c, Component::Normal(_))) {
        bail!("invalid tool output path");
    }
    Ok(path)
}

fn issue_column(field: &str) -> anyhow::Result<&'static str> {
    Ok(match field {
        "title" => "title",
        "body" => "body",
        "acceptance" => "acceptance",
        _ => bail!("field must be title, body or acceptance"),
    })
}

fn memory_text(c: &Connection, id: i64) -> anyhow::Result<String> {
    Ok(c.query_row("SELECT text FROM memories WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or_default())
}

// ---------- apply ----------

struct Applied {
    audit_id: i64,
    threads: BTreeSet<i64>,
    files: BTreeSet<String>,
}

fn apply_tx(c: &mut Connection, job_id: i64, bot_id: Option<i64>) -> anyhow::Result<Applied> {
    let tx = c.transaction()?;
    let plan = load_plan(&tx, job_id)?;
    let r = resolve(&tx, &plan)?;
    let now = now_ms();
    let mut threads = BTreeSet::new();
    let (mut deleted_memories, mut rewritten_other) = (0i64, 0i64);

    for item in &plan.items {
        match item {
            PlanItem::DeleteMemory { id, .. } | PlanItem::RewriteMemory { id, .. } => {
                let owner: Option<(Option<i64>, Option<i64>)> = tx
                    .query_row("SELECT bot_id, project_id FROM memories WHERE id = ?1", [id], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()?;
                let Some((mem_bot, mem_project)) = owner else { continue };
                // Profile memories live in the frozen prefix of every thread that renders them.
                let mut st = tx.prepare(
                    "SELECT id FROM threads WHERE kind != 'forget' AND (bot_id = ?1 OR (?2 IS NOT NULL AND \
                     (issue_id IN (SELECT id FROM issues WHERE project_id = ?2) \
                      OR bot_id = (SELECT bot_id FROM projects WHERE id = ?2))))",
                )?;
                for t in st.query_map(params![mem_bot, mem_project], |r| r.get::<_, i64>(0))? {
                    threads.insert(t?);
                }
                if let PlanItem::RewriteMemory { text, .. } = item {
                    rewritten_other += tx.execute(
                        "UPDATE memories SET text = ?2, updated_at = ?3 WHERE id = ?1",
                        params![id, text, now],
                    )? as i64;
                } else {
                    deleted_memories += tx.execute("DELETE FROM memories WHERE id = ?1", [id])? as i64;
                }
            }
            PlanItem::RewriteIssueField { id, field, text, .. } => {
                let col = issue_column(field)?;
                rewritten_other += tx.execute(&format!("UPDATE issues SET {col} = ?2 WHERE id = ?1"), params![id, text])? as i64;
                issue_threads(&tx, *id, &mut threads)?;
            }
            PlanItem::DeleteIssueComment { id, .. } => {
                let issue: Option<i64> =
                    tx.query_row("SELECT issue_id FROM issue_comments WHERE id = ?1", [id], |r| r.get(0)).optional()?;
                if let Some(issue) = issue {
                    issue_threads(&tx, issue, &mut threads)?;
                    rewritten_other += tx.execute("DELETE FROM issue_comments WHERE id = ?1", [id])? as i64;
                }
            }
            PlanItem::DeleteEvent { .. } | PlanItem::RewriteEvent { .. } | PlanItem::DeleteToolOutputFile { .. } => {}
        }
    }

    // The events_ad trigger drops the events_fts row.
    for (id, d) in &r.deleted {
        threads.insert(d.row.thread_id);
        tx.execute("DELETE FROM events WHERE id = ?1", [id])?;
    }
    for (id, w) in &r.rewritten {
        threads.insert(w.row.thread_id);
        tx.execute("UPDATE events SET body = ?2 WHERE id = ?1", params![id, w.new_body])?;
        tx.execute("DELETE FROM events_fts WHERE rowid = ?1", [id])?;
        tx.execute("INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)", params![id, w.text])?;
    }
    // New epoch: the frozen prefix is rebuilt from the cleaned data on the next request.
    for t in &threads {
        tx.execute("UPDATE threads SET epoch = epoch + 1 WHERE id = ?1", [t])?;
        tx.execute("DELETE FROM prefix_snapshots WHERE thread_id = ?1", [t])?;
    }
    rewritten_other += r.files.len() as i64;

    tx.execute("UPDATE forget_jobs SET plan = '{}', state = 'verifying' WHERE id = ?1", [job_id])?;
    tx.execute(
        "INSERT INTO forget_audit(job_id, ts, bot_id, deleted_memories, deleted_events, rewritten_events, rewritten_other, residual_hits) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
        params![job_id, now, bot_id, deleted_memories, r.deleted.len() as i64, r.rewritten.len() as i64, rewritten_other],
    )?;
    let audit_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Applied { audit_id, threads, files: r.files.into_keys().collect() })
}

fn issue_threads(c: &Connection, issue_id: i64, out: &mut BTreeSet<i64>) -> anyhow::Result<()> {
    let mut st = c.prepare("SELECT id FROM threads WHERE issue_id = ?1 AND kind != 'forget'")?;
    for t in st.query_map([issue_id], |r| r.get::<_, i64>(0))? {
        out.insert(t?);
    }
    Ok(())
}

/// Moves WAL frames into the main file (freed pages are zeroed by secure_delete) and rewrites the file.
fn scrub(core: &Core) -> anyhow::Result<()> {
    checkpoint(core)?;
    core.db.with(|c| Ok(c.execute_batch("VACUUM")?))
}

fn checkpoint(core: &Core) -> anyhow::Result<()> {
    core.db.with(|c| Ok(c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?))
}

// ---------- jobs ----------

const JOB_SELECT: &str = "SELECT j.id, j.bot_id, j.target, j.state, j.created_at, j.plan, a.ts, a.deleted_memories, \
     a.deleted_events, a.rewritten_events, a.rewritten_other, a.residual_hits \
     FROM forget_jobs j LEFT JOIN forget_audit a ON a.job_id = j.id";

fn job_from_row(r: &rusqlite::Row) -> rusqlite::Result<Job> {
    let plan: String = r.get(5)?;
    let residuals = serde_json::from_str::<Plan>(&plan).map(|p| p.residuals).unwrap_or_default();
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
        Ok(c.execute("UPDATE forget_jobs SET state = ?3 WHERE id = ?1 AND state = ?2", params![job_id, from, to])?)
    })?;
    if n > 0 {
        core.emit(CoreEvent::ForgetChanged { job_id, state: to.into() });
    }
    Ok(n > 0)
}

fn resolve_model(core: &Core, bot_id: Option<i64>) -> anyhow::Result<Model> {
    let model_ref = match core.db.setting::<String>("forget_model")? {
        Some(m) => m,
        None => {
            let bot = bot_id.ok_or_else(|| anyhow!("set forget_model to forget across all bots"))?;
            core.db.with(|c| Ok(c.query_row("SELECT model FROM bots WHERE id = ?1", [bot], |r| r.get::<_, String>(0))?))?
        }
    };
    core.catalog.get(&model_ref).ok_or_else(|| anyhow!("unknown model {model_ref}"))
}

/// Search passes in flight, keyed by (core, job) so parallel cores (tests) never collide.
static RUNNING: LazyLock<Mutex<HashMap<(usize, i64), CancellationToken>>> = LazyLock::new(Default::default);

fn run_key(core: &Core, job_id: i64) -> (usize, i64) {
    (core as *const Core as usize, job_id)
}

// ---------- agent pass ----------

/// Runs one agent pass in a fresh `forget` thread, then deletes that thread (it holds found content).
async fn run_pass(
    core: &Arc<Core>,
    job_id: i64,
    bot_id: Option<i64>,
    model: &Model,
    target: &str,
    verify: bool,
    cancel: CancellationToken,
) -> anyhow::Result<StopReason> {
    let sx = Arc::new(Sx { core: core.clone(), job_id, bot_id });
    let mut names: Vec<&'static str> = READ_TOOLS.to_vec();
    names.extend_from_slice(if verify { VERIFY_TOOLS } else { PROPOSE_TOOLS });
    names.sort_unstable();
    let tools: Vec<Arc<dyn Tool>> =
        names.iter().map(|name| Arc::new(ForgetTool { name, sx: sx.clone() }) as Arc<dyn Tool>).collect();

    let thread_id = thread::create(core, "forget", None, None)?;
    let result = async {
        let user = Message::User { content: vec![Content::Text { text: format!("Target to forget: {target}") }], timestamp: now_ms() };
        thread::append_message(core, thread_id, &user)?;
        let mut ctx = Context {
            system: vec![SystemBlock { text: if verify { VERIFY_PROMPT } else { SEARCH_PROMPT }.into(), cache: None }],
            messages: vec![user],
            tools: tools.iter().map(|t| t.def()).collect(),
        };
        let p = LoopParams {
            llm: core.llm.clone(),
            model: model.clone(),
            tools,
            opts: StreamOptions { cancel: Some(cancel.clone()), ..Default::default() },
            max_steps: if verify { 40 } else { 80 },
            tool_cx: ToolCx { thread_id, cwd: core.data_dir.clone(), cancel, spill_dir: None },
            attribution: Attribution { thread_kind: "forget".into(), bot_id, ..Default::default() },
        };
        agent::run(core, thread_id, &mut ctx, &p).await
    }
    .await;
    delete_thread(core, thread_id)?;
    result
}

/// Events (and their events_fts rows, via trigger) cascade with the thread.
fn delete_thread(core: &Core, thread_id: i64) -> anyhow::Result<()> {
    core.db.with(|c| Ok(c.execute("DELETE FROM threads WHERE id = ?1", [thread_id]).map(drop)?))?;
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
            ToolOutput { content: vec![Content::Text { text }], is_error }
        })
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    args[key].as_str().ok_or_else(|| anyhow!("missing string argument `{key}`"))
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
                let mut st = c.prepare(&format!(
                    "SELECT m.id, m.layer, m.text FROM memories_fts JOIN memories m ON m.id = memories_fts.rowid \
                     WHERE memories_fts MATCH ?2 AND {MEMORY_SCOPE} ORDER BY rank LIMIT ?3"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?, arg_limit(&args)], |r| {
                    Ok(format!("memory {} [{}]: {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?;
                lines(rows)
            }
            "search_events" => {
                let mut st = c.prepare(&format!(
                    "SELECT e.id, e.thread_id, t.kind, e.kind, e.body FROM events_fts \
                     JOIN events e ON e.id = events_fts.rowid JOIN threads t ON t.id = e.thread_id \
                     WHERE events_fts MATCH ?2 AND {THREAD_SCOPE} ORDER BY rank LIMIT ?3"
                ))?;
                let rows = st.query_map(params![b, arg_str(&args, "query")?, arg_limit(&args)], |r| {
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
            "search_issues" => {
                let q = arg_str(&args, "query")?;
                let mut out = Vec::new();
                let mut st = c.prepare(&format!(
                    "SELECT i.id, i.title, i.body, i.acceptance FROM issues i WHERE {ISSUE_SCOPE} AND \
                     (instr(lower(i.title), lower(?2)) OR instr(lower(i.body), lower(?2)) OR instr(lower(i.acceptance), lower(?2))) LIMIT 50"
                ))?;
                for row in st.query_map(params![b, q], |r| {
                    Ok(format!(
                        "issue {}\n  title: {}\n  body: {}\n  acceptance: {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?
                    ))
                })? {
                    out.push(row?);
                }
                let mut st = c.prepare(&format!(
                    "SELECT c.id, c.issue_id, c.author, c.body FROM issue_comments c JOIN issues i ON i.id = c.issue_id \
                     WHERE {ISSUE_SCOPE} AND instr(lower(c.body), lower(?2)) LIMIT 50"
                ))?;
                for row in st.query_map(params![b, q], |r| {
                    Ok(format!(
                        "comment {} on issue {} by {}: {}",
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?
                    ))
                })? {
                    out.push(row?);
                }
                Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
            }
            "read_tool_output" => {
                let path = safe_rel(arg_str(&args, "path")?)?;
                self.check_file(c, path)?;
                let offset = args["offset"].as_u64().unwrap_or(0) as usize;
                let bytes = std::fs::read(self.core.data_dir.join(TOOL_OUTPUTS).join(path))?;
                let text = String::from_utf8_lossy(&bytes);
                let chunk: String = text.chars().skip(offset).take(16_000).collect();
                let total = text.chars().count();
                let end = offset + chunk.chars().count();
                Ok(if end < total { format!("{chunk}\n[chars {offset}..{end} of {total}; pass offset={end} for more]") } else { chunk })
            }
            "report_residual" => {
                let res: Residual = serde_json::from_value(args)?;
                if !["memory", "event", "issue", "issue_comment", "tool_output"].contains(&res.kind.as_str()) {
                    bail!("kind must be memory, event, issue, issue_comment or tool_output");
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
                    PlanItem::RewriteIssueField { id, field, .. } => {
                        issue_column(field)?;
                        let ok = c.query_row(&format!("SELECT 1 FROM issues i WHERE i.id = ?2 AND {ISSUE_SCOPE}"), params![b, id], |_| Ok(())).optional()?;
                        ok.ok_or_else(|| anyhow!("issue {id} not found"))?;
                    }
                    PlanItem::DeleteIssueComment { id, .. } => {
                        let ok = c
                            .query_row(
                                &format!("SELECT 1 FROM issue_comments c JOIN issues i ON i.id = c.issue_id WHERE c.id = ?2 AND {ISSUE_SCOPE}"),
                                params![b, id],
                                |_| Ok(()),
                            )
                            .optional()?;
                        ok.ok_or_else(|| anyhow!("comment {id} not found"))?;
                    }
                    PlanItem::DeleteToolOutputFile { path, .. } => {
                        self.check_file(c, safe_rel(path)?)?;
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

fn lines(rows: impl Iterator<Item = rusqlite::Result<String>>) -> anyhow::Result<String> {
    let out = rows.collect::<Result<Vec<_>, _>>()?;
    Ok(if out.is_empty() { "no matches".into() } else { out.join("\n") })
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
        return Ok(format!("{} (thread {}): {}", row.kind, row.thread_id, index_text(&row.kind, &row.body)?));
    }
    let msg: Message = serde_json::from_str(&row.body)?;
    let (head, content) = match &msg {
        Message::User { content, .. } => ("user".to_string(), content),
        Message::Assistant { content, .. } => ("assistant".to_string(), content),
        Message::ToolResult { tool_call_id, tool_name, content, .. } => {
            (format!("tool_result for {tool_call_id} ({tool_name})"), content)
        }
    };
    let mut out = format!("{head} (thread {})", row.thread_id);
    for (i, part) in content.iter().enumerate() {
        out += &match part {
            Content::Text { text } => format!("\n[{i}] text: {text}"),
            Content::Thinking { thinking, .. } => format!("\n[{i}] thinking: {thinking}"),
            Content::Image { mime_type, .. } => format!("\n[{i}] image ({mime_type})"),
            Content::ToolCall { id, name, arguments } => format!("\n[{i}] tool_call {id} {name} {arguments}"),
        };
    }
    Ok(out)
}

fn tool_def(name: &str) -> ToolDef {
    let reason = json!({ "type": "string", "description": "Why; must not repeat the forgotten content" });
    let id = |what: &str| json!({ "type": "integer", "description": format!("{what} id") });
    let query = json!({ "type": "string" });
    let limit = json!({ "type": "integer", "description": "Max results (default 20)" });
    let path = json!({ "type": "string", "description": "Path relative to tool-outputs/, as shown by search_events" });
    let (description, properties, required): (&str, Value, &[&str]) = match name {
        "search_memories" => (
            "Full-text search (SQLite FTS5 query) over memories in scope.",
            json!({ "query": query, "limit": limit }),
            &["query"],
        ),
        "search_events" => (
            "Full-text search (SQLite FTS5 query) over conversation events in scope. Lists referenced tool output files.",
            json!({ "query": query, "limit": limit }),
            &["query"],
        ),
        "read_event" => ("Show every part of one event.", json!({ "id": id("Event") }), &["id"]),
        "search_issues" => (
            "Case-insensitive substring search over issue titles, bodies, acceptance criteria and comments.",
            json!({ "query": query }),
            &["query"],
        ),
        "read_tool_output" => (
            "Read a tool output file referenced by an event in scope (16000 chars per call).",
            json!({ "path": path, "offset": { "type": "integer", "description": "Char offset" } }),
            &["path"],
        ),
        "delete_memory" => ("Propose deleting a memory.", json!({ "id": id("Memory"), "reason": reason }), &["id", "reason"]),
        "rewrite_memory" => (
            "Propose replacing a memory's text.",
            json!({ "id": id("Memory"), "text": { "type": "string" }, "reason": reason }),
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
        "rewrite_issue_field" => (
            "Propose replacing an issue's title, body or acceptance.",
            json!({ "id": id("Issue"), "field": { "type": "string", "enum": ["title", "body", "acceptance"] }, "text": { "type": "string" }, "reason": reason }),
            &["id", "field", "text", "reason"],
        ),
        "delete_issue_comment" => (
            "Propose deleting an issue comment.",
            json!({ "id": id("Comment"), "reason": reason }),
            &["id", "reason"],
        ),
        "delete_tool_output_file" => (
            "Propose deleting a tool output file.",
            json!({ "path": path, "reason": reason }),
            &["path", "reason"],
        ),
        "report_residual" => (
            "Report one item that still contains or implies the target. Give id (memory, event, issue, issue_comment) or path (tool_output).",
            json!({
                "kind": { "type": "string", "enum": ["memory", "event", "issue", "issue_comment", "tool_output"] },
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
                c.execute("INSERT INTO threads(kind, created_at) VALUES ('forget', 0)", [])?;
                Ok(())
            })
            .unwrap();
        let forget_thread = count(&core, "SELECT id FROM threads WHERE kind = 'forget'");
        insert_event(&core, forget_thread, &Message::User { content: vec![text("found zebra")], timestamp: 0 });

        recover(&core).unwrap();

        let jobs: Vec<(String, String, String)> = list(&core).unwrap().into_iter().rev().map(|j| (j.state, j.target, preview(&core, j.id).unwrap().len().to_string())).collect();
        let want = [("failed", "0"), ("ready", "1"), ("failed", "0"), ("failed", "0"), ("ready", "1")];
        assert_eq!(jobs.len(), want.len());
        for ((state, target, items), (ws, wi)) in jobs.iter().zip(want) {
            assert_eq!((state.as_str(), target.as_str(), items.as_str()), (ws, "zebra", wi));
        }
        assert_eq!(count(&core, "SELECT count(*) FROM threads WHERE kind = 'forget'"), 0);
        assert_eq!(count(&core, "SELECT count(*) FROM events_fts WHERE events_fts MATCH 'found'"), 0);
    }
