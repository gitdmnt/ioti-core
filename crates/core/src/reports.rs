//! OWNER: CoreBots. The report queue: what sub-agent tasks need the user to decide.
//!
//! One entry = one task's report that carries decisions: its end-of-turn report (`task_report`, kind `report`)
//! or a question raised while it keeps working (`ask`, kind `ask`). Reports without decisions never come here;
//! they go straight to the owner bot as system input (`tasks.rs`). The queue is written for the bot, not for a
//! human reader: entries hold a structured body (outcome, commits, files, checks, risks, decisions) plus the
//! task's final message verbatim.
//!
//! `queued` → `taken` (handed to the bot's main thread) → `resolved`; `dismissed` closes without handling.
//! Queuing never starts a bot turn. An entry is taken by the bot's `queue` tool or by the user (task tray),
//! one at a time; the bot then explains it in the chat, asks the user with a form (`forms.rs`), passes the answer to the task with
//! `task_message` and resolves the entry. A task has at most one queued entry: a later report replaces it,
//! a later `ask` adds its decisions. A new report also resolves the task's taken entries (superseded).

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::i18n::{self, Msg};
use crate::{Core, CoreEvent, Notification, NotificationKind, bots, forms, notify, now_ms, tasks};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    /// Short key, unique in the entry; the bot quotes it when it passes the answer on.
    #[serde(default)]
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub recommended: Option<String>,
    /// Why it matters and why the recommendation.
    #[serde(default)]
    pub reason: String,
}

/// The structured report, as `task_report` and `ask` take it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Body {
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub commits: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub checks: Vec<String>,
    #[serde(default)]
    pub risks: Vec<String>,
    #[serde(default)]
    pub decisions: Vec<Decision>,
    /// `task_report` only: the harness must not integrate the turn's commits (design-projects 5.4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hold_merge: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub bot_id: i64,
    /// None: migrated from a report the bot itself wrote (M12).
    pub task_id: Option<i64>,
    pub task_title: Option<String>,
    /// report|ask
    pub kind: String,
    /// queued|taken|resolved|dismissed
    pub status: String,
    pub body: Body,
    /// The task's final message of that turn, verbatim (empty for `ask`).
    pub raw: String,
    /// The bot's note on resolve.
    pub note: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub taken_at: Option<i64>,
    pub closed_at: Option<i64>,
}

const SELECT: &str = "SELECT r.id, r.bot_id, r.task_id, t.title, r.kind, r.status, r.body, r.raw, r.note, r.created_at, r.updated_at, r.taken_at, r.closed_at
     FROM task_reports r LEFT JOIN tasks t ON t.id = r.task_id";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        task_id: r.get(2)?,
        task_title: r.get(3)?,
        kind: r.get(4)?,
        status: r.get(5)?,
        body: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        raw: r.get(7)?,
        note: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        taken_at: r.get(11)?,
        closed_at: r.get(12)?,
    })
}

fn clean(list: &[String]) -> Vec<String> {
    list.iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Trims every field, drops empty list entries, numbers decisions without an id and rejects malformed ones.
pub fn validate(b: &Body) -> anyhow::Result<Body> {
    let mut decisions = Vec::new();
    for (n, d) in b.decisions.iter().enumerate() {
        let n = n + 1;
        let question = d.question.trim();
        anyhow::ensure!(!question.is_empty(), "decision {n}: question is empty");
        let options = clean(&d.options);
        let recommended = d
            .recommended
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let (Some(r), false) = (&recommended, options.is_empty()) {
            anyhow::ensure!(
                options.contains(r),
                "decision {n}: recommended `{r}` is not one of its options"
            );
        }
        let id = match d.id.trim() {
            "" => n.to_string(),
            id => id.to_owned(),
        };
        anyhow::ensure!(
            decisions.iter().all(|o: &Decision| o.id != id),
            "decision {n}: id `{id}` is used twice"
        );
        decisions.push(Decision {
            id,
            question: question.into(),
            options,
            recommended,
            reason: d.reason.trim().into(),
        });
    }
    Ok(Body {
        outcome: b.outcome.trim().into(),
        commits: clean(&b.commits),
        files: clean(&b.files),
        checks: clean(&b.checks),
        risks: clean(&b.risks),
        decisions,
        hold_merge: b.hold_merge,
    })
}

/// The body as plain `key: value` text for the bot. Empty fields are left out.
pub fn render_body(b: &Body) -> String {
    let mut out = String::new();
    if !b.outcome.is_empty() {
        out.push_str(&format!("outcome: {}\n", b.outcome));
    }
    for (name, list) in [
        ("commits", &b.commits),
        ("files", &b.files),
        ("checks", &b.checks),
        ("risks", &b.risks),
    ] {
        if !list.is_empty() {
            out.push_str(&format!("{name}:\n"));
            for l in list {
                out.push_str(&format!("- {l}\n"));
            }
        }
    }
    if !b.decisions.is_empty() {
        out.push_str("decisions:\n");
        for d in &b.decisions {
            out.push_str(&format!("- [{}] {}\n", d.id, d.question));
            if !d.options.is_empty() {
                out.push_str(&format!("  options: {}\n", d.options.join(" | ")));
            }
            if let Some(r) = &d.recommended {
                out.push_str(&format!("  recommended: {r}\n"));
            }
            if !d.reason.is_empty() {
                out.push_str(&format!("  reason: {}\n", d.reason));
            }
        }
    }
    out.trim_end().to_owned()
}

fn origin(e: &Entry) -> String {
    match (e.task_id, &e.task_title) {
        (Some(id), Some(title)) => format!("task #{id} \"{title}\""),
        (Some(id), None) => format!("task #{id}"),
        (None, _) => "the bot itself".into(),
    }
}

/// One line for `queue list`.
pub fn line(e: &Entry) -> String {
    let first = e.body.outcome.lines().next().unwrap_or("");
    let mut cut: String = first.chars().take(120).collect();
    if first.chars().count() > 120 {
        cut.push('…');
    }
    format!(
        "#{} {} {} from {}, {} decision(s){}",
        e.id,
        e.status,
        e.kind,
        origin(e),
        e.body.decisions.len(),
        if cut.is_empty() {
            String::new()
        } else {
            format!(": {cut}")
        }
    )
}

/// A closed or open entry read back without changing it (`queue show`): status, the bot's note, the body.
pub fn show(e: &Entry) -> String {
    let mut out = format!(
        "Queue entry #{} ({}, {}) from {}.\n",
        e.id,
        e.kind,
        e.status,
        origin(e)
    );
    if !e.note.is_empty() {
        out.push_str(&format!("note: {}\n", e.note));
    }
    let body = render_body(&e.body);
    out.push_str(if body.is_empty() { &e.raw } else { &body });
    if let Some(t) = e.task_id {
        out.push_str(&format!("\nFull final message: task_get {{\"id\": {t}}}."));
    }
    out
}

/// The whole entry for the bot: header, structured body, and how to answer. A body without any structure
/// (the task never filed one) falls back to the raw final message.
pub fn render(e: &Entry) -> String {
    let mut out = format!("Queue entry #{} ({}) from {}.\n", e.id, e.kind, origin(e));
    let body = render_body(&e.body);
    if body.is_empty() {
        out.push_str(&e.raw);
    } else {
        out.push_str(&body);
    }
    if let Some(t) = e.task_id {
        out.push_str(&format!(
            "\nFull final message: task_get {{\"id\": {t}}}. Explain this to the user in the chat, then put the \
             decisions to the user as a form with ask_user {{\"entry_id\": {id}, ...}} and end your turn. When the \
             answers arrive, pass them to the task with task_message {{\"id\": {t}, ...}} (quote the decision \
             ids), then call queue {{\"action\": \"resolve\", \"id\": {id}}}.",
            id = e.id
        ));
    } else {
        out.push_str(&format!(
            "\nExplain this to the user in the chat, then put the decisions to the user as a form with ask_user \
             {{\"entry_id\": {id}, ...}} and end your turn. When the answers arrive, act on them and call queue \
             {{\"action\": \"resolve\", \"id\": {id}}}.",
            id = e.id
        ));
    }
    out
}

fn get_in(c: &Connection, id: i64) -> anyhow::Result<Entry> {
    c.query_row(&format!("{SELECT} WHERE r.id = ?1"), [id], row)
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("queue entry #{id} not found"))
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Entry> {
    core.db.with(|c| get_in(c, id))
}

/// Queued and taken entries of the bot (`None` = every bot), oldest first, then the newest `closed` resolved
/// or dismissed ones.
pub fn list(core: &Core, bot_id: Option<i64>, closed: usize) -> anyhow::Result<Vec<Entry>> {
    core.db.with(|c| {
        let mut out: Vec<Entry> = c
            .prepare(&format!(
                "{SELECT} WHERE (?1 IS NULL OR r.bot_id = ?1) AND r.status IN ('queued','taken') ORDER BY r.id"
            ))?
            .query_map([bot_id], row)?
            .collect::<rusqlite::Result<_>>()?;
        let old: Vec<Entry> = c
            .prepare(&format!(
                "{SELECT} WHERE (?1 IS NULL OR r.bot_id = ?1) AND r.status IN ('resolved','dismissed')
                 ORDER BY r.closed_at DESC, r.id DESC LIMIT ?2"
            ))?
            .query_map(params![bot_id, closed as i64], row)?
            .collect::<rusqlite::Result<_>>()?;
        out.extend(old);
        Ok(out)
    })
}

/// bot id → queued entries.
pub fn queued_counts(core: &Core) -> anyhow::Result<HashMap<i64, i64>> {
    core.db.with(|c| {
        Ok(c.prepare(
            "SELECT bot_id, COUNT(*) FROM task_reports WHERE status = 'queued' GROUP BY bot_id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
    })
}

/// Puts a task's report or question into the queue. The task's queued entry, if any, is reused: a `report`
/// replaces its content, an `ask` adds its decisions (same id = replaced). A new `report` entry resolves the
/// task's taken entries. Never starts a bot turn; a new entry raises a needs_input notification.
pub fn enqueue(
    core: &Arc<Core>,
    task_id: i64,
    kind: &str,
    body: &Body,
    raw: &str,
) -> anyhow::Result<Entry> {
    anyhow::ensure!(matches!(kind, "report" | "ask"), "unknown kind `{kind}`");
    let body = validate(body)?;
    anyhow::ensure!(!body.decisions.is_empty(), "nothing to decide");
    let task = tasks::get(core, task_id)?;
    let now = now_ms();
    let (id, new) = core.db.with(|c| {
        let tx = c.transaction()?;
        let queued: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, body FROM task_reports WHERE task_id = ?1 AND status = 'queued' ORDER BY id DESC LIMIT 1",
                [task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let out = match queued {
            Some((id, old)) => {
                let merged = if kind == "ask" {
                    let mut m: Body = serde_json::from_str(&old).unwrap_or_default();
                    if !body.outcome.is_empty() {
                        m.outcome = body.outcome.clone();
                    }
                    m.decisions
                        .retain(|d| body.decisions.iter().all(|n| n.id != d.id));
                    m.decisions.extend(body.decisions.iter().cloned());
                    m
                } else {
                    body.clone()
                };
                // An `ask` on top of a queued report keeps the report's kind and final message.
                tx.execute(
                    "UPDATE task_reports SET body = ?2, updated_at = ?3,
                       kind = CASE WHEN ?4 = 'report' THEN 'report' ELSE kind END,
                       raw = CASE WHEN ?4 = 'report' THEN ?5 ELSE raw END
                     WHERE id = ?1",
                    params![id, serde_json::to_string(&merged)?, now, kind, raw],
                )?;
                (id, false)
            }
            None => {
                tx.execute(
                    "INSERT INTO task_reports(bot_id, task_id, kind, body, raw, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                    params![task.bot_id, task_id, kind, serde_json::to_string(&body)?, raw, now],
                )?;
                (tx.last_insert_rowid(), true)
            }
        };
        if kind == "report" {
            tx.execute(
                "UPDATE task_reports SET status = 'resolved', closed_at = ?3, note = 'superseded by #' || ?2
                 WHERE task_id = ?1 AND status = 'taken'",
                params![task_id, out.0, now],
            )?;
        }
        tx.commit()?;
        Ok(out)
    })?;
    let e = get(core, id)?;
    changed(core, &e);
    if new {
        notify_new(core, &e);
    }
    Ok(e)
}

fn notify_new(core: &Arc<Core>, e: &Entry) {
    let name = bots::get(core, e.bot_id)
        .map(|b| b.name)
        .unwrap_or_default();
    let lang = i18n::lang(core);
    let topic = match &e.task_title {
        Some(t) => t.clone(),
        None => Msg::ReportQueue.text(lang),
    };
    let note = Notification {
        kind: NotificationKind::NeedsInput,
        title: format!("{name}: {topic}"),
        body: Msg::ReportDecisions {
            n: e.body.decisions.len(),
        }
        .text(lang),
        link: Some(format!("harness://bot/{}", e.bot_id)),
        bot_id: Some(e.bot_id),
    };
    // Discord may retry for a while; the writing turn must not wait for it.
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let core = core.clone();
        rt.spawn(async move {
            if let Err(e) = notify::send(&core, note).await {
                tracing::warn!("queue notification failed: {e:#}");
            }
        });
    }
}

/// Marks one queued entry of the bot taken and returns it: `id`, or the oldest. None when nothing is queued.
/// Taking a taken entry again returns it as it is (the bot rereads it); closed ones are an error.
pub fn take(core: &Core, bot_id: i64, id: Option<i64>) -> anyhow::Result<Option<Entry>> {
    let e = core.db.with(|c| {
        let tx = c.transaction()?;
        let id = match id {
            Some(id) => Some(id),
            None => tx
                .query_row(
                    "SELECT id FROM task_reports WHERE bot_id = ?1 AND status = 'queued' ORDER BY id LIMIT 1",
                    [bot_id],
                    |r| r.get(0),
                )
                .optional()?,
        };
        let Some(id) = id else { return Ok(None) };
        let e = get_in(&tx, id)?;
        anyhow::ensure!(e.bot_id == bot_id, "queue entry #{id} not found");
        anyhow::ensure!(
            matches!(e.status.as_str(), "queued" | "taken"),
            "queue entry #{id} is already {}",
            e.status
        );
        tx.execute(
            "UPDATE task_reports SET status = 'taken', taken_at = COALESCE(taken_at, ?2) WHERE id = ?1",
            params![id, now_ms()],
        )?;
        let e = get_in(&tx, id)?;
        tx.commit()?;
        Ok(Some(e))
    })?;
    if let Some(e) = &e {
        changed(core, e);
    }
    Ok(e)
}

/// The user's click in the task tray: takes the entry (`id`, or the oldest queued) and hands it to the bot's
/// main thread as system input, which starts a bot turn.
pub fn hand_over(core: &Arc<Core>, bot_id: i64, id: Option<i64>) -> anyhow::Result<Option<Entry>> {
    let Some(e) = take(core, bot_id, id)? else {
        return Ok(None);
    };
    bots::enqueue_system_input(
        core,
        bot_id,
        format!(
            "The user handed you this from the report queue.\n{}",
            render(&e)
        ),
    )?;
    Ok(Some(e))
}

/// Puts a taken entry back to queued ("later"): `taken_at` is cleared and its open answer forms are withdrawn,
/// so nothing about it waits on the user until it is taken again. `bot_id` None = any bot (UI). Nobody is told.
pub fn release(core: &Core, bot_id: Option<i64>, id: i64) -> anyhow::Result<Entry> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE task_reports SET status = 'queued', taken_at = NULL
             WHERE id = ?1 AND status = 'taken' AND (?2 IS NULL OR bot_id = ?2)",
            params![id, bot_id],
        )?)
    })?;
    let e = get(core, id)?;
    anyhow::ensure!(
        bot_id.is_none_or(|b| b == e.bot_id),
        "queue entry #{id} not found"
    );
    anyhow::ensure!(n == 1, "queue entry #{id} is {}, not taken", e.status);
    changed(core, &e);
    forms::close_for_entry(core, e.id, e.bot_id)?;
    Ok(e)
}

fn close(
    core: &Core,
    bot_id: Option<i64>,
    id: i64,
    status: &str,
    note: &str,
) -> anyhow::Result<Entry> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE task_reports SET status = ?2, closed_at = ?3, note = ?4
             WHERE id = ?1 AND status IN ('queued','taken') AND (?5 IS NULL OR bot_id = ?5)",
            params![id, status, now_ms(), note.trim(), bot_id],
        )?)
    })?;
    let e = get(core, id)?;
    anyhow::ensure!(
        bot_id.is_none_or(|b| b == e.bot_id),
        "queue entry #{id} not found"
    );
    anyhow::ensure!(n == 1, "queue entry #{id} is already {}", e.status);
    changed(core, &e);
    // The task's last open entry may have been what kept its worktree.
    if let Some(task_id) = e.task_id
        && let Err(err) = crate::worktree::settle(core, task_id)
    {
        tracing::warn!("task {task_id} worktree clean-up: {err:#}");
    }
    forms::close_for_entry(core, e.id, e.bot_id)?;
    Ok(e)
}

/// The bot handled the entry (answers passed on, or nothing left to do). `bot_id` None = any bot (UI).
pub fn resolve(core: &Core, bot_id: Option<i64>, id: i64, note: &str) -> anyhow::Result<Entry> {
    close(core, bot_id, id, "resolved", note)
}

/// Closes the entry without handling it. Nobody is told: the task is not reopened.
pub fn dismiss(core: &Core, bot_id: Option<i64>, id: i64) -> anyhow::Result<Entry> {
    close(core, bot_id, id, "dismissed", "")
}

fn changed(core: &Core, e: &Entry) {
    core.emit(CoreEvent::ReportChanged {
        report_id: e.id,
        bot_id: e.bot_id,
        status: e.status.clone(),
    });
    if let Err(e) = notify::refresh_badge(core) {
        tracing::warn!("badge refresh failed: {e:#}");
    }
}

/// M12 → queue: moves `reports`, `report_sections` and `report_items` into `task_reports` and drops them.
/// open → queued, answered → resolved, dismissed → dismissed. Sections become `raw` (joined, under the title),
/// items become decisions (the answer, if any, goes into `note`). The entry's task is the first section's.
pub(crate) fn migrate_m12(conn: &Connection) -> anyhow::Result<()> {
    let old: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'reports'",
        [],
        |r| r.get(0),
    )?;
    if !old {
        return Ok(());
    }
    let has_note: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('report_items') WHERE name = 'answer_note'",
        [],
        |r| r.get(0),
    )?;
    let note_col = if has_note { "answer_note" } else { "NULL" };
    type Old = (i64, i64, String, String, i64, i64, Option<i64>);
    let reports: Vec<Old> = conn
        .prepare("SELECT id, bot_id, title, status, created_at, updated_at, answered_at FROM reports ORDER BY id")?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, bot_id, title, status, created_at, updated_at, answered_at) in reports {
        let sections: Vec<(Option<i64>, String)> = conn
            .prepare("SELECT task_id, body FROM report_sections WHERE report_id = ?1 ORDER BY id")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut answers = Vec::new();
        let decisions: Vec<Decision> = conn
            .prepare(&format!(
                "SELECT key, question, context, options, recommended, answer, {note_col} FROM report_items WHERE report_id = ?1 ORDER BY id"
            ))?
            .query_map([id], |r| {
                Ok((
                    Decision {
                        id: r.get(0)?,
                        question: r.get(1)?,
                        reason: r.get(2)?,
                        options: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                        recommended: r.get(4)?,
                    },
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(d, answer, note)| {
                let parts: Vec<String> = answer.into_iter().chain(note).collect();
                if !parts.is_empty() {
                    answers.push(format!("[{}] {}", d.id, parts.join(" / ")));
                }
                d
            })
            .collect();
        let task_id = sections.iter().find_map(|(t, _)| *t);
        let mut raw = format!("# {title}");
        for (_, body) in &sections {
            raw.push_str("\n\n");
            raw.push_str(body);
        }
        let body = Body {
            outcome: title,
            decisions,
            ..Default::default()
        };
        let status = match status.as_str() {
            "open" => "queued",
            "answered" => "resolved",
            _ => "dismissed",
        };
        conn.execute(
            "INSERT INTO task_reports(bot_id, task_id, kind, status, body, raw, note, created_at, updated_at, closed_at)
             VALUES (?1, ?2, 'report', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                bot_id,
                task_id,
                status,
                serde_json::to_string(&body)?,
                raw,
                answers.join("\n"),
                created_at,
                updated_at,
                answered_at
            ],
        )?;
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS report_items; DROP TABLE IF EXISTS report_sections; DROP TABLE reports;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use router::ScriptedLlm;
    use serde_json::{Value, json};

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::agent::{Tool, ToolCx};
    use crate::bots::BotInput;
    use crate::tasks::TaskInput;
    use crate::tools;

    const NOOP: &str = r#"{"ops":[]}"#;

    fn cx() -> ToolCx {
        ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            web: None,
        }
    }

    async fn call(tools: &[Arc<dyn Tool>], name: &str, args: Value) -> (String, bool) {
        let tool = tools.iter().find(|t| t.def().name == name).unwrap();
        let out = tool.call(args, &cx()).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (text, out.is_error)
    }

    fn decision(id: &str) -> Value {
        json!({"id": id, "question": format!("{id}?"), "options": ["a", "b"], "recommended": "a"})
    }

    #[test]
    fn validate_trims_numbers_and_rejects() {
        let b = validate(&Body {
            outcome: "  done ".into(),
            files: vec![" a.rs ".into(), " ".into()],
            decisions: vec![Decision {
                question: " Go? ".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        assert_eq!((b.outcome.as_str(), b.files.len()), ("done", 1));
        assert_eq!(
            (b.decisions[0].id.as_str(), b.decisions[0].question.as_str()),
            ("1", "Go?")
        );
        let bad = |d: Value| {
            validate(&Body {
                decisions: serde_json::from_value(d).unwrap(),
                ..Default::default()
            })
            .unwrap_err()
            .to_string()
        };
        assert!(bad(json!([{"question": " "}])).contains("question is empty"));
        assert!(
            bad(json!([{"question": "q", "options": ["a"], "recommended": "z"}]))
                .contains("not one of its options")
        );
        assert!(
            bad(json!([{"id": "x", "question": "q"}, {"id": "x", "question": "r"}]))
                .contains("used twice")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ask_queues_and_the_bot_takes_resolves_and_dismisses() {
        // Each task turn: a final text and two unanswered report-step reminders, then the owner's turn and
        // memory pass. Plain text only, so the order does not matter.
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let new_bot = |name: &str| {
            let input = BotInput {
                name: name.into(),
                model: "test/m".into(),
                ..Default::default()
            };
            bots::create(&core, &input).unwrap()
        };
        let (bot, other) = (new_bot("Ann"), new_bot("Bob"));
        let new_task = |title: &str| {
            let input = TaskInput {
                title: title.into(),
                instruction: "go".into(),
                ..Default::default()
            };
            tasks::create(&core, bot.id, &input).unwrap()
        };
        let (a, b) = (new_task("A"), new_task("B"));
        eventually(|| {
            tasks::get(&core, a.id).unwrap().status == "done"
                && tasks::get(&core, b.id).unwrap().status == "done"
        })
        .await;
        let sub_a = tools::sub_agent_tools(&core, bot.id, a.id);
        let sub_b = tools::sub_agent_tools(&core, bot.id, b.id);
        let main = tools::task_tools(&core, bot.id);
        let theirs = tools::task_tools(&core, other.id);

        let (out, err) = call(&main, "queue", json!({"action": "take"})).await;
        assert!(!err && out == "Nothing is queued.", "{out}");
        let (out, err) = call(&sub_a, "ask", json!({"context": "c", "decisions": []})).await;
        assert!(err && out.contains("nothing to decide"), "{out}");

        let mut events = core.events.subscribe();
        let ask = |ctx: &str, ids: &[&str]| json!({"context": ctx, "decisions": ids.iter().map(|i| decision(i)).collect::<Vec<_>>()});
        let (out, err) = call(&sub_a, "ask", ask("first", &["x"])).await;
        assert!(!err && out.starts_with("Queued as #1 (1 open"), "{out}");
        // A second ask of the same task joins its queued entry; the same id is replaced.
        let (out, _) = call(&sub_a, "ask", ask("second", &["x", "y"])).await;
        assert!(out.starts_with("Queued as #1 (2 open"), "{out}");
        call(&sub_b, "ask", ask("other task", &["z"])).await;
        let mut notified = 0;
        while let Ok(ev) = events.try_recv() {
            if matches!(ev, CoreEvent::Notification(n) if n.kind == NotificationKind::NeedsInput) {
                notified += 1;
            }
        }
        assert!(notified <= 2, "one notification per new entry");

        let (out, _) = call(&main, "queue", json!({"action": "list"})).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(
            lines[0].starts_with("#1 queued ask from task #1 \"A\", 2 decision(s): second"),
            "{out}"
        );
        // Another bot sees and takes nothing.
        let (out, _) = call(&theirs, "queue", json!({"action": "list"})).await;
        assert_eq!(out, "The report queue is empty.");
        let (out, err) = call(&theirs, "queue", json!({"action": "take", "id": 1})).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(&theirs, "queue", json!({"action": "resolve", "id": 1})).await;
        assert!(err, "{out}");
        assert_eq!(get(&core, 1).unwrap().status, "queued");

        // Oldest first, one at a time.
        let (out, _) = call(&main, "queue", json!({"action": "take"})).await;
        assert!(
            out.starts_with(
                "Queue entry #1 (ask) from task #1 \"A\".\noutcome: second\ndecisions:\n- [x] x?"
            ) && out.contains("- [y] y?")
                && out.contains("\"action\": \"resolve\", \"id\": 1"),
            "{out}"
        );
        assert_eq!(queued_counts(&core).unwrap()[&bot.id], 1);
        // An ask after the take opens a new entry instead of changing what the bot already read.
        call(&sub_a, "ask", ask("third", &["w"])).await;
        assert_eq!(get(&core, 1).unwrap().body.decisions.len(), 2);
        assert_eq!(get(&core, 3).unwrap().status, "queued");

        // "Later": the taken entry goes back to queued, its open form is withdrawn, and it can be taken again.
        let form = json!({"entry_id": 1, "questions": [{"id": "x", "question": "x?", "options": ["a", "b"]}]});
        call(&main, "ask_user", form).await;
        assert_eq!(crate::forms::list(&core, Some(bot.id)).unwrap().len(), 1);
        let (out, err) = call(&theirs, "queue", json!({"action": "release", "id": 1})).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(&main, "queue", json!({"action": "release", "id": 3})).await;
        assert!(err && out.contains("is queued, not taken"), "{out}");
        let (out, _) = call(&main, "queue", json!({"action": "release", "id": 1})).await;
        assert!(out.starts_with("Released #1"), "{out}");
        let e = get(&core, 1).unwrap();
        assert!(e.status == "queued" && e.taken_at.is_none());
        assert!(crate::forms::list(&core, Some(bot.id)).unwrap().is_empty());
        assert_eq!(queued_counts(&core).unwrap()[&bot.id], 3);
        let (out, _) = call(&main, "queue", json!({"action": "take"})).await;
        assert!(out.starts_with("Queue entry #1 (ask)"), "{out}");

        let (out, err) = call(&main, "queue", json!({"action": "resolve"})).await;
        assert!(err && out.contains("needs `id`"), "{out}");
        let resolve = json!({"action": "resolve", "id": 1, "note": "x: a, y: b"});
        let (out, _) = call(&main, "queue", resolve.clone()).await;
        assert_eq!(out, "Resolved #1. 2 queued.");
        let e = get(&core, 1).unwrap();
        assert_eq!(
            (e.status.as_str(), e.note.as_str()),
            ("resolved", "x: a, y: b")
        );
        assert!(e.closed_at.is_some() && e.taken_at.is_some());
        let (out, err) = call(&main, "queue", resolve).await;
        assert!(err && out.contains("already resolved"), "{out}");
        let (out, _) = call(&main, "queue", json!({"action": "dismiss", "id": 2})).await;
        assert_eq!(out, "Dismissed #2.");
        let (out, err) = call(&main, "queue", json!({"action": "take", "id": 2})).await;
        assert!(err && out.contains("already dismissed"), "{out}");

        // Closed entries stay readable for the bot.
        let (out, _) = call(&main, "queue", json!({"action": "history"})).await;
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines.len() == 2
                && lines[0].starts_with("#2 dismissed")
                && lines[1].starts_with("#1 resolved"),
            "{out}"
        );
        let (out, _) = call(&main, "queue", json!({"action": "show", "id": 1})).await;
        assert!(
            out.starts_with("Queue entry #1 (ask, resolved) from task #1 \"A\".\nnote: x: a, y: b\noutcome: second"),
            "{out}"
        );
        assert_eq!(get(&core, 3).unwrap().status, "queued");
        let (out, err) = call(&theirs, "queue", json!({"action": "show", "id": 1})).await;
        assert!(err && out.contains("not found"), "{out}");

        let all = list(&core, Some(bot.id), 1).unwrap();
        let ids: Vec<i64> = all.iter().map(|e| e.id).collect();
        assert_eq!(ids.len(), 2, "the open entry and the newest closed one");
        assert_eq!(ids[0], 3);
    }
}
