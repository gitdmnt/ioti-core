//! OWNER: CoreBots. Reports to the user (`report_to_user`), one per topic.
//!
//! A report is a title, Markdown sections and decision items the user answers in one form (choice, multi_choice,
//! text, yes_no). The bot and its sub-agent tasks write them directly: `create` starts a topic, `append` adds a
//! section (and more items) to an open one, so related work lands in one place instead of one report per task.
//! Each section and item records the thread that wrote it. Writing never blocks: the report stays `open` in the
//! bot's Reports tab. On submit every answer goes back, as system input, to the thread that asked it (several
//! items of one thread in one input); a finished task reopens like on `task_message`. A report without items is
//! closed by marking it read, which delivers nothing. Answered or dismissed reports take no more appends.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Core, CoreEvent, Notification, NotificationKind, bots, notify, now_ms, tasks};

pub const KINDS: [&str; 4] = ["choice", "multi_choice", "text", "yes_no"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub id: i64,
    pub bot_id: i64,
    pub title: String,
    /// open|answered|dismissed
    pub status: String,
    pub created_at: i64,
    /// Last append.
    pub updated_at: i64,
    pub answered_at: Option<i64>,
    pub sections: Vec<Section>,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Section {
    pub id: i64,
    pub thread_id: i64,
    /// The sub-agent task that wrote it; None = the bot itself.
    pub task_id: Option<i64>,
    /// Markdown.
    pub body: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Item {
    /// The asker's id for the item, unique per report.
    pub id: String,
    pub section_id: i64,
    /// The asking thread: it gets the answer.
    pub thread_id: i64,
    pub task_id: Option<i64>,
    pub question: String,
    pub context: String,
    /// choice|multi_choice|text|yes_no
    pub kind: String,
    pub options: Vec<String>,
    pub recommended: Option<String>,
    pub default: Option<String>,
    pub required: bool,
    /// The chosen option or text; multi_choice: a JSON array of options. None = no option chosen.
    pub answer: Option<String>,
    /// Free text the user wrote besides the options (choice, multi_choice, yes_no). With no option chosen it
    /// stands alone as an "other" answer.
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ItemInput {
    #[serde(default)]
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub context: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub recommended: Option<String>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default = "yes")]
    pub required: bool,
}

fn default_kind() -> String {
    "choice".into()
}

fn yes() -> bool {
    true
}

/// The thread writing to a report: the bot's own (`task_id` None) or one of its tasks.
#[derive(Clone, Copy, Debug)]
pub struct Writer {
    pub bot_id: i64,
    pub task_id: Option<i64>,
}

impl Writer {
    fn thread_id(&self, core: &Core) -> anyhow::Result<i64> {
        Ok(match self.task_id {
            Some(t) => {
                let task = tasks::get(core, t)?;
                anyhow::ensure!(
                    task.bot_id == self.bot_id,
                    "task {t} belongs to another bot"
                );
                task.thread_id
            }
            None => bots::get(core, self.bot_id)?.thread_id,
        })
    }
}

const SELECT: &str =
    "SELECT id, bot_id, title, status, created_at, updated_at, answered_at FROM reports";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Report> {
    Ok(Report {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        title: r.get(2)?,
        status: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        answered_at: r.get(6)?,
        sections: Vec::new(),
        items: Vec::new(),
    })
}

fn hydrate(c: &Connection, r: &mut Report) -> rusqlite::Result<()> {
    r.sections = c
        .prepare_cached(
            "SELECT id, thread_id, task_id, body, created_at FROM report_sections WHERE report_id = ?1 ORDER BY id",
        )?
        .query_map([r.id], |r| {
            Ok(Section {
                id: r.get(0)?,
                thread_id: r.get(1)?,
                task_id: r.get(2)?,
                body: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    r.items = c
        .prepare_cached(
            "SELECT key, section_id, thread_id, task_id, question, context, kind, options, recommended, default_value, required, answer, answer_note
             FROM report_items WHERE report_id = ?1 ORDER BY id",
        )?
        .query_map([r.id], |r| {
            Ok(Item {
                id: r.get(0)?,
                section_id: r.get(1)?,
                thread_id: r.get(2)?,
                task_id: r.get(3)?,
                question: r.get(4)?,
                context: r.get(5)?,
                kind: r.get(6)?,
                options: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
                recommended: r.get(8)?,
                default: r.get(9)?,
                required: r.get(10)?,
                answer: r.get(11)?,
                note: r.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(())
}

fn trimmed(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Checks and normalizes one item; `n` = its 1-based position in the report, for messages and the default id.
fn validate_item(n: usize, it: &ItemInput) -> anyhow::Result<ItemInput> {
    let question = it.question.trim();
    anyhow::ensure!(!question.is_empty(), "item {n}: question is empty");
    let kind = it.kind.trim();
    anyhow::ensure!(
        KINDS.contains(&kind),
        "item {n}: kind must be one of {}",
        KINDS.join(", ")
    );
    let mut options: Vec<String> = it
        .options
        .iter()
        .map(|o| o.trim().to_owned())
        .filter(|o| !o.is_empty())
        .collect();
    match kind {
        "yes_no" => options = vec!["yes".into(), "no".into()],
        "text" => options.clear(),
        _ => anyhow::ensure!(
            options.len() >= 2,
            "item {n}: {kind} needs at least two options"
        ),
    }
    let (recommended, default) = (trimmed(&it.recommended), trimmed(&it.default));
    if kind != "text" {
        for (what, v) in [("recommended", &recommended), ("default", &default)] {
            if let Some(v) = v {
                anyhow::ensure!(
                    options.contains(v),
                    "item {n}: {what} `{v}` is not one of its options"
                );
            }
        }
    }
    let id = it.id.trim();
    Ok(ItemInput {
        id: if id.is_empty() {
            n.to_string()
        } else {
            id.into()
        },
        question: question.into(),
        context: it.context.trim().into(),
        kind: kind.into(),
        options,
        recommended,
        default,
        required: it.required,
    })
}

/// Starts a report on a new topic with its first section.
pub fn create(
    core: &Arc<Core>,
    w: Writer,
    title: &str,
    body: &str,
    items: &[ItemInput],
) -> anyhow::Result<Report> {
    let title = title.trim();
    anyhow::ensure!(!title.is_empty(), "title is empty");
    let thread_id = w.thread_id(core)?;
    let now = now_ms();
    let id = core.db.with(|c| {
        c.execute(
            "INSERT INTO reports(bot_id, title, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
            params![w.bot_id, title, now],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    // One transaction would be tidier; a failed section insert leaves the report empty, so remove it.
    if let Err(e) = add_section(core, id, w, thread_id, body, items) {
        core.db
            .with(|c| Ok(c.execute("DELETE FROM reports WHERE id = ?1", [id])?))?;
        return Err(e);
    }
    written(core, id, w, !items.is_empty())
}

/// Adds a section (and more items) to an open report of the same bot.
pub fn append(
    core: &Arc<Core>,
    w: Writer,
    report_id: i64,
    body: &str,
    items: &[ItemInput],
) -> anyhow::Result<Report> {
    let r = get(core, report_id)?;
    anyhow::ensure!(
        r.bot_id == w.bot_id,
        "report #{report_id} belongs to another bot"
    );
    anyhow::ensure!(
        r.status == "open",
        "report #{report_id} is already {}; create a new report instead",
        r.status
    );
    let thread_id = w.thread_id(core)?;
    add_section(core, report_id, w, thread_id, body, items)?;
    written(core, report_id, w, !items.is_empty())
}

fn add_section(
    core: &Core,
    report_id: i64,
    w: Writer,
    thread_id: i64,
    body: &str,
    items: &[ItemInput],
) -> anyhow::Result<()> {
    let body = body.trim();
    anyhow::ensure!(
        !body.is_empty() || !items.is_empty(),
        "give a body or decision items"
    );
    core.db.with(|c| {
        let tx = c.transaction()?;
        let status: String =
            tx.query_row("SELECT status FROM reports WHERE id = ?1", [report_id], |r| r.get(0))?;
        anyhow::ensure!(status == "open", "report #{report_id} is already {status}; create a new report instead");
        let mut keys: Vec<String> = tx
            .prepare("SELECT key FROM report_items WHERE report_id = ?1")?
            .query_map([report_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let now = now_ms();
        tx.execute(
            "INSERT INTO report_sections(report_id, thread_id, task_id, body, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![report_id, thread_id, w.task_id, body, now],
        )?;
        let section_id = tx.last_insert_rowid();
        for it in items {
            let it = validate_item(keys.len() + 1, it)?;
            anyhow::ensure!(!keys.contains(&it.id), "item id `{}` is already used in report #{report_id}", it.id);
            tx.execute(
                "INSERT INTO report_items(report_id, section_id, thread_id, task_id, key, question, context, kind, options, recommended, default_value, required)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    report_id,
                    section_id,
                    thread_id,
                    w.task_id,
                    it.id,
                    it.question,
                    it.context,
                    it.kind,
                    serde_json::to_string(&it.options)?,
                    it.recommended,
                    it.default,
                    it.required
                ],
            )?;
            keys.push(it.id);
        }
        tx.execute("UPDATE reports SET updated_at = ?2 WHERE id = ?1", params![report_id, now])?;
        tx.commit()?;
        Ok(())
    })
}

/// After a create or append: event, badge, and a notification when new decisions wait.
fn written(core: &Arc<Core>, id: i64, w: Writer, decisions: bool) -> anyhow::Result<Report> {
    let r = get(core, id)?;
    changed(core, &r);
    if decisions {
        let bot = bots::get(core, w.bot_id)?;
        let open = r.items.iter().filter(|i| i.answer.is_none()).count();
        let note = Notification {
            kind: NotificationKind::NeedsInput,
            title: format!("{}: {}", bot.name, r.title),
            body: format!(
                "{open} decision{} waiting in the Reports tab.",
                if open == 1 { "" } else { "s" }
            ),
            link: Some(format!("harness://bot/{}", w.bot_id)),
            issue_id: None,
            bot_id: Some(w.bot_id),
        };
        // Discord may retry for a while; the writing turn must not wait for it.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let core = core.clone();
            rt.spawn(async move {
                if let Err(e) = notify::send(&core, note).await {
                    tracing::warn!("report notification failed: {e:#}");
                }
            });
        }
    }
    Ok(r)
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Report> {
    core.db.with(|c| {
        let mut r = c
            .query_row(&format!("{SELECT} WHERE id = ?1"), [id], row)
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("report {id} does not exist"))?;
        hydrate(c, &mut r)?;
        Ok(r)
    })
}

/// Open reports (last updated first), then up to `closed` answered or dismissed ones (newest first).
/// `bot_id` None = every bot.
pub fn list(core: &Core, bot_id: Option<i64>, closed: usize) -> anyhow::Result<Vec<Report>> {
    core.db.with(|c| {
        let mut out: Vec<Report> = c
            .prepare(&format!(
                "{SELECT} WHERE status = 'open' AND (?1 IS NULL OR bot_id = ?1) ORDER BY updated_at DESC, id DESC"
            ))?
            .query_map([bot_id], row)?
            .collect::<rusqlite::Result<_>>()?;
        let rest = c
            .prepare(&format!(
                "{SELECT} WHERE status != 'open' AND (?1 IS NULL OR bot_id = ?1) ORDER BY answered_at DESC, id DESC LIMIT ?2"
            ))?
            .query_map(params![bot_id, closed as i64], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.extend(rest);
        for r in &mut out {
            hydrate(c, r)?;
        }
        Ok(out)
    })
}

/// Number of open reports per bot (tab badges).
pub fn open_counts(core: &Core) -> anyhow::Result<HashMap<i64, i64>> {
    core.db.with(|c| {
        Ok(
            c.prepare(
                "SELECT bot_id, COUNT(*) FROM reports WHERE status = 'open' GROUP BY bot_id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?,
        )
    })
}

/// First line of the first section's text, without Markdown heading marks (for compact listings).
pub fn summary(r: &Report) -> String {
    let line = r
        .sections
        .iter()
        .flat_map(|s| s.body.lines())
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut s: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        s.push('…');
    }
    s
}

/// Reports the task wrote to or appended to at or after `since` (ms): (id, title, unanswered items).
pub fn touched_by_task(
    core: &Core,
    task_id: i64,
    since: i64,
) -> anyhow::Result<Vec<(i64, String, i64)>> {
    core.db.with(|c| {
        Ok(c.prepare(
            "SELECT r.id, r.title, (SELECT COUNT(*) FROM report_items i WHERE i.report_id = r.id AND i.answer IS NULL)
             FROM reports r WHERE r.status = 'open' AND r.id IN
               (SELECT report_id FROM report_sections WHERE task_id = ?1 AND created_at >= ?2)
             ORDER BY r.id",
        )?
        .query_map(params![task_id, since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
    })
}

/// Normalizes one submitted answer (string, or array for multi_choice); None = unanswered.
fn answer_value(it: &Item, v: Option<&Value>) -> anyhow::Result<Option<String>> {
    let q = &it.question;
    match (it.kind.as_str(), v) {
        (_, None | Some(Value::Null)) => Ok(None),
        ("multi_choice", Some(Value::Array(vs))) => {
            let picked = vs
                .iter()
                .map(|v| {
                    let s = v.as_str().unwrap_or_default();
                    anyhow::ensure!(
                        it.options.iter().any(|o| o == s),
                        "`{s}` is not an option of \"{q}\""
                    );
                    Ok(s.to_owned())
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok((!picked.is_empty())
                .then(|| serde_json::to_string(&picked))
                .transpose()?)
        }
        ("multi_choice", Some(_)) => anyhow::bail!("\"{q}\" takes a list of options"),
        (kind, Some(Value::String(s))) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            anyhow::ensure!(
                kind == "text" || it.options.iter().any(|o| o == s),
                "`{s}` is not an option of \"{q}\""
            );
            Ok(Some(s.to_owned()))
        }
        (_, Some(_)) => anyhow::bail!("\"{q}\" takes a string"),
    }
}

/// Normalizes one submitted free-text note; only option kinds take one (a text item's answer is free text).
fn note_value(it: &Item, v: Option<&String>) -> anyhow::Result<Option<String>> {
    let Some(v) = v.map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    anyhow::ensure!(
        it.kind != "text",
        "\"{}\" is a text item; put the text in its answer",
        it.question
    );
    Ok(Some(v.to_owned()))
}

/// Readable answer for the delivered text (multi_choice JSON → comma list), keeping the chosen options apart
/// from the user's own words: `A (note: …)`, or `other: …` when only free text was given.
fn display(it: &Item) -> String {
    let picked = it.answer.as_ref().map(|a| {
        if it.kind == "multi_choice" {
            serde_json::from_str::<Vec<String>>(a)
                .map(|v| v.join(", "))
                .unwrap_or_else(|_| a.clone())
        } else {
            a.clone()
        }
    });
    // Continuation lines stay inside the item's bullet.
    let note = it.note.as_ref().map(|n| n.replace('\n', "\n    "));
    match (picked, note) {
        (None, None) => "(no answer)".into(),
        (Some(p), None) => p,
        (Some(p), Some(n)) => format!("{p} (note: {n})"),
        (None, Some(n)) => format!("other: {n}"),
    }
}

/// Items grouped by the asking thread, in order of first appearance.
fn by_thread(items: &[Item]) -> Vec<(i64, Option<i64>, Vec<&Item>)> {
    let mut groups: Vec<(i64, Option<i64>, Vec<&Item>)> = Vec::new();
    for it in items {
        match groups.iter_mut().find(|g| g.0 == it.thread_id) {
            Some(g) => g.2.push(it),
            None => groups.push((it.thread_id, it.task_id, vec![it])),
        }
    }
    groups
}

/// The user's form from the Reports tab: item id → answer (string, or array for multi_choice), and item id →
/// free-text note for option kinds. A required item needs an option or a note (free text alone counts as
/// "other"). Marks the report answered and sends each asking thread its answers as one system input
/// (a finished task reopens). A report without items is just marked read; nothing is delivered.
pub fn submit(
    core: &Arc<Core>,
    id: i64,
    answers: &HashMap<String, Value>,
    notes: &HashMap<String, String>,
) -> anyhow::Result<Report> {
    let r = get(core, id)?;
    anyhow::ensure!(r.status == "open", "report #{id} is already {}", r.status);
    let mut values = Vec::new();
    for it in &r.items {
        let v = answer_value(it, answers.get(&it.id))?;
        let note = note_value(it, notes.get(&it.id))?;
        anyhow::ensure!(
            v.is_some() || note.is_some() || !it.required,
            "\"{}\" needs an answer",
            it.question
        );
        values.push((it.id.clone(), v, note));
    }
    let now = now_ms();
    let n = core.db.with(|c| {
        let tx = c.transaction()?;
        let n = tx.execute(
            "UPDATE reports SET status = 'answered', answered_at = ?2 WHERE id = ?1 AND status = 'open'",
            params![id, now],
        )?;
        for (key, v, note) in &values {
            let answered = (v.is_some() || note.is_some()).then_some(now);
            tx.execute(
                "UPDATE report_items SET answer = ?3, answer_note = ?4, answered_at = ?5 WHERE report_id = ?1 AND key = ?2",
                params![id, key, v, note, answered],
            )?;
        }
        tx.commit()?;
        Ok(n)
    })?;
    // An append between the read above and the update would add an item the form never showed.
    anyhow::ensure!(n == 1, "report #{id} is no longer open");
    let r = get(core, id)?;
    changed(core, &r);
    for (thread_id, task_id, items) in by_thread(&r.items) {
        let mut text = format!("The user answered report #{} \"{}\":", r.id, r.title);
        for it in items {
            text.push_str(&format!(
                "\n- [{}] {} → {}",
                it.id,
                it.question,
                display(it)
            ));
        }
        if let Err(e) = send(core, &r, thread_id, task_id, text, true) {
            tracing::warn!("report #{id}: delivering answers to thread {thread_id} failed: {e:#}");
        }
    }
    Ok(r)
}

/// Closes an open report without answers. `by_user` (the Reports tab) tells the threads that asked items, except
/// tasks that have finished (they are not reopened for this). The bot dismissing a report (consolidation, moot)
/// tells nobody.
pub fn dismiss(core: &Arc<Core>, id: i64, by_user: bool) -> anyhow::Result<Report> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE reports SET status = 'dismissed', answered_at = ?2 WHERE id = ?1 AND status = 'open'",
            params![id, now_ms()],
        )?)
    })?;
    let r = get(core, id)?;
    anyhow::ensure!(n == 1, "report #{id} is already {}", r.status);
    changed(core, &r);
    if by_user {
        for (thread_id, task_id, _) in by_thread(&r.items) {
            let text = format!(
                "The user dismissed report #{} \"{}\" without answering. Do not wait for it; decide yourself or report again later if it still matters.",
                r.id, r.title
            );
            if let Err(e) = send(core, &r, thread_id, task_id, text, false) {
                tracing::warn!("report #{id}: dismissal notice failed: {e:#}");
            }
        }
    }
    Ok(r)
}

/// To the asking task (`reopen`: also when it has finished) or the bot's own thread.
fn send(
    core: &Arc<Core>,
    r: &Report,
    thread_id: i64,
    task_id: Option<i64>,
    text: String,
    reopen: bool,
) -> anyhow::Result<()> {
    match task_id {
        Some(t) if reopen => tasks::send_system(core, t, &text),
        Some(t) => tasks::deliver_system(core, t, &text).map(|_| ()),
        None => {
            anyhow::ensure!(
                bots::get(core, r.bot_id)?.thread_id == thread_id,
                "thread {thread_id} is not the bot's"
            );
            bots::enqueue_system_input(core, r.bot_id, text)
        }
    }
}

fn changed(core: &Core, r: &Report) {
    core.emit(CoreEvent::ReportChanged {
        report_id: r.id,
        bot_id: r.bot_id,
        status: r.status.clone(),
    });
    if let Err(e) = notify::refresh_badge(core) {
        tracing::warn!("badge refresh failed: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use router::{Content, Message, ScriptedLlm};
    use serde_json::json;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::agent::{ToolCx, ToolOutput};
    use crate::bots::{Bot, BotInput};
    use crate::tasks::TaskInput;
    use crate::thread;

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

    fn bot_w(bot: &Bot) -> Writer {
        Writer {
            bot_id: bot.id,
            task_id: None,
        }
    }

    fn inputs(core: &Core, thread_id: i64) -> Vec<String> {
        thread::load_live(core, thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .map(thread::visible_text)
            .collect()
    }

    fn item(id: &str, kind: &str, options: &[&str]) -> ItemInput {
        ItemInput {
            id: id.into(),
            question: format!("{id}?"),
            kind: kind.into(),
            options: options.iter().map(|s| s.to_string()).collect(),
            required: true,
            ..Default::default()
        }
    }

    fn cx(core: &Core) -> ToolCx {
        ToolCx {
            thread_id: 0,
            cwd: core.data_dir.clone(),
            cancel: Default::default(),
            spill_dir: None,
            web: None,
        }
    }

    fn text(out: &ToolOutput) -> String {
        out.content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn create_and_append_validate() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = new_bot(&core);
        let w = bot_w(&bot);
        let bad =
            |items: Vec<ItemInput>| create(&core, w, "T", "b", &items).unwrap_err().to_string();
        assert!(bad(vec![item("a", "choice", &["x"])]).contains("at least two"));
        assert!(bad(vec![item("a", "nope", &[])]).contains("kind must be"));
        let mut rec = item("a", "choice", &["x", "y"]);
        rec.recommended = Some("z".into());
        assert!(bad(vec![rec]).contains("not one of its options"));
        assert!(bad(vec![item("a", "text", &[]), item("a", "text", &[])]).contains("already used"));
        assert!(
            list(&core, None, 10).unwrap().is_empty(),
            "failed creates leave nothing"
        );

        let r = create(
            &core,
            w,
            "DB",
            "# Findings\nSQLite is enough.",
            &[item("go", "yes_no", &[])],
        )
        .unwrap();
        assert_eq!(r.items[0].options, ["yes", "no"]);
        assert_eq!(summary(&r), "Findings");
        let r = append(&core, w, r.id, "More.", &[item("", "text", &["ignored"])]).unwrap();
        assert_eq!(r.sections.len(), 2);
        assert_eq!(
            (r.items[1].id.as_str(), r.items[1].section_id),
            ("2", r.sections[1].id)
        );
        assert!(
            append(&core, w, r.id, "", &[item("go", "text", &[])])
                .unwrap_err()
                .to_string()
                .contains("already used")
        );

        let other = new_bot(&core);
        assert!(append(&core, bot_w(&other), r.id, "x", &[]).is_err());
        dismiss(&core, r.id, false).unwrap();
        let err = append(&core, w, r.id, "late", &[]).unwrap_err().to_string();
        assert!(err.contains("create a new report"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_checks_answers_and_delivers_to_the_bot() {
        let (core, _llm, _dir) = testutil::core(
            vec![ScriptedLlm::text("noted"), ScriptedLlm::text(NOOP)],
            200_000,
        );
        let bot = new_bot(&core);
        let mut db = item("db", "choice", &["sqlite", "postgres"]);
        db.recommended = Some("sqlite".into());
        let mut note = item("note", "text", &[]);
        note.required = false;
        let r = create(
            &core,
            bot_w(&bot),
            "DB choice",
            "body",
            &[db, item("feat", "multi_choice", &["a", "b", "c"]), note],
        )
        .unwrap();
        assert_eq!(open_counts(&core).unwrap()[&bot.id], 1);

        let err = submit(
            &core,
            r.id,
            &HashMap::from([("db".into(), json!("sqlite"))]),
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("\"feat?\" needs an answer"),
            "{err}"
        );
        let err = submit(
            &core,
            r.id,
            &HashMap::from([("db".into(), json!("mysql")), ("feat".into(), json!(["a"]))]),
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not an option"), "{err}");

        let answers = HashMap::from([
            ("db".into(), json!("sqlite")),
            ("feat".into(), json!(["a", "c"])),
        ]);
        let r = submit(&core, r.id, &answers, &HashMap::new()).unwrap();
        assert_eq!(r.status, "answered");
        assert_eq!(r.items[1].answer.as_deref(), Some(r#"["a","c"]"#));
        assert!(
            submit(&core, r.id, &answers, &HashMap::new())
                .unwrap_err()
                .to_string()
                .contains("already answered")
        );
        assert!(open_counts(&core).unwrap().is_empty());

        eventually(|| inputs(&core, bot.thread_id).len() == 1).await;
        let got = &inputs(&core, bot.thread_id)[0];
        assert!(
            got.contains(&format!("report #{} \"DB choice\"", r.id))
                && got.contains("- [db] db? → sqlite")
                && got.contains("- [feat] feat? → a, c")
                && got.contains("- [note] note? → (no answer)"),
            "{got}"
        );
    }

    /// Free text next to the options: alone it is an "other" answer that satisfies a required item, with an
    /// option it is a note; the delivered text keeps the two apart.
    #[tokio::test(flavor = "multi_thread")]
    async fn free_text_notes_alone_and_with_options() {
        let (core, _llm, _dir) = testutil::core(
            vec![ScriptedLlm::text("noted"), ScriptedLlm::text(NOOP)],
            200_000,
        );
        let bot = new_bot(&core);
        let mut text = item("why", "text", &[]);
        text.required = false;
        let r = create(
            &core,
            bot_w(&bot),
            "Notes",
            "body",
            &[
                item("db", "choice", &["sqlite", "postgres"]),
                item("feat", "multi_choice", &["a", "b"]),
                item("go", "yes_no", &[]),
                text,
            ],
        )
        .unwrap();
        let note = |k: &str, v: &str| (k.to_string(), v.to_string());

        // A blank note does not count; a required item still needs an option or real text.
        let err = submit(
            &core,
            r.id,
            &HashMap::from([("feat".into(), json!(["a"])), ("go".into(), json!("yes"))]),
            &HashMap::from([note("db", "  ")]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("\"db?\" needs an answer"), "{err}");
        // A text item's answer already is free text.
        let err = submit(
            &core,
            r.id,
            &HashMap::from([
                ("db".into(), json!("sqlite")),
                ("feat".into(), json!(["a"])),
                ("go".into(), json!("yes")),
            ]),
            &HashMap::from([note("why", "x")]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("text item"), "{err}");

        let r = submit(
            &core,
            r.id,
            &HashMap::from([
                ("feat".into(), json!(["a", "b"])),
                ("go".into(), json!("no")),
            ]),
            &HashMap::from([
                note("db", " duckdb, it is embedded \n and columnar "),
                note("feat", "b only later"),
            ]),
        )
        .unwrap();
        assert_eq!(r.status, "answered");
        assert_eq!(r.items[0].answer, None);
        assert_eq!(
            r.items[0].note.as_deref(),
            Some("duckdb, it is embedded \n and columnar")
        );
        assert_eq!(r.items[1].note.as_deref(), Some("b only later"));
        assert_eq!(r.items[2].note, None);

        eventually(|| inputs(&core, bot.thread_id).len() == 1).await;
        let got = &inputs(&core, bot.thread_id)[0];
        assert!(
            got.contains("- [db] db? → other: duckdb, it is embedded \n     and columnar")
                && got.contains("- [feat] feat? → a, b (note: b only later)")
                && got.contains("- [go] go? → no\n")
                && got.contains("- [why] why? → (no answer)"),
            "{got}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn report_without_items_and_dismissal() {
        let (core, _llm, _dir) = testutil::core(
            vec![ScriptedLlm::text("ok"), ScriptedLlm::text(NOOP)],
            200_000,
        );
        let bot = new_bot(&core);
        let w = bot_w(&bot);
        let pure = create(&core, w, "Status", "All good.", &[]).unwrap();
        assert_eq!(
            submit(&core, pure.id, &HashMap::new(), &HashMap::new())
                .unwrap()
                .status,
            "answered"
        );
        let own = create(&core, w, "A", "", &[item("a", "yes_no", &[])]).unwrap();
        dismiss(&core, own.id, false).unwrap();
        let by_user = create(&core, w, "B", "", &[item("a", "yes_no", &[])]).unwrap();
        assert_eq!(
            dismiss(&core, by_user.id, true).unwrap().status,
            "dismissed"
        );
        assert!(dismiss(&core, by_user.id, true).is_err());

        eventually(|| inputs(&core, bot.thread_id).len() == 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let got = inputs(&core, bot.thread_id);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(
            got[0].contains(&format!("dismissed report #{}", by_user.id)),
            "{got:?}"
        );
        assert_eq!(list(&core, Some(bot.id), 10).unwrap().len(), 3);
    }

    /// A task writes a report during its turn (the bot then gets a one-line pointer), the bot appends its own
    /// item, and on submit each asking thread gets only its own answers; the finished task reopens.
    #[tokio::test(flavor = "multi_thread")]
    async fn answers_route_to_each_asking_thread() {
        let mut turns = vec![
            ScriptedLlm::tool_call(
                "c1",
                "report_to_user",
                json!({"action": "create", "title": "Storage", "body": "A found two options.",
                       "items": [{"id": "db", "question": "DB?", "options": ["sqlite", "pg"], "recommended": "sqlite"}]}),
            ),
            ScriptedLlm::text("A waits"),
            ScriptedLlm::text("bot relays A"),
            ScriptedLlm::text(NOOP),
        ];
        // After the submit the reopened task and the bot run concurrently; NOOP serves both as a reply and a memory pass.
        turns.extend((0..10).map(|_| ScriptedLlm::text(NOOP)));
        let (core, llm, _dir) = testutil::core(turns, 200_000);
        let bot = new_bot(&core);
        let a = tasks::create(
            &core,
            bot.id,
            &TaskInput {
                title: "A".into(),
                instruction: "do A".into(),
                ..Default::default()
            },
        )
        .unwrap();
        eventually(|| inputs(&core, bot.thread_id).len() == 1).await;
        let rid = list(&core, Some(bot.id), 0).unwrap()[0].id;
        let pointer = &inputs(&core, bot.thread_id)[0];
        assert!(
            pointer.contains(&format!(
                "Task #{} \"A\" done → report #{rid} \"Storage\" (1 open decisions)",
                a.id
            )) && !pointer.contains("A waits"),
            "{pointer}"
        );
        eventually(|| llm.seen.lock().unwrap().len() == 4).await;

        // The bot lists the open report and appends its own decision.
        let tool_bot = crate::tools::task_tools(&core, bot.id)
            .into_iter()
            .find(|t| t.def().name == "report_to_user")
            .unwrap();
        let listed = text(&tool_bot.call(json!({"action": "list"}), &cx(&core)).await);
        assert!(
            listed.contains(&format!("#{rid} Storage (1 sections, 1 open decisions"))
                && listed.contains("A found two options."),
            "{listed}"
        );
        let out = tool_bot
            .call(json!({"action": "append", "report_id": rid, "body": "Also:", "items": [{"id": "ui", "question": "Theme?", "kind": "text"}]}), &cx(&core))
            .await;
        assert!(!out.is_error, "{}", text(&out));
        let r = get(&core, rid).unwrap();
        assert_eq!(
            (r.sections[0].task_id, r.sections[1].task_id),
            (Some(a.id), None)
        );
        assert_eq!(
            (r.items[0].thread_id, r.items[1].thread_id),
            (a.thread_id, bot.thread_id)
        );
        let tool_a = crate::tools::sub_agent_tools(&core, bot.id, a.id)
            .into_iter()
            .find(|t| t.def().name == "report_to_user")
            .unwrap();
        assert!(
            tool_a
                .call(json!({"action": "dismiss", "report_id": rid}), &cx(&core))
                .await
                .is_error
        );

        submit(
            &core,
            rid,
            &HashMap::from([("db".into(), json!("pg")), ("ui".into(), json!("dark"))]),
            &HashMap::new(),
        )
        .unwrap();
        eventually(|| inputs(&core, a.thread_id).len() == 2).await;
        let to_a = &inputs(&core, a.thread_id)[1];
        assert!(
            to_a.starts_with("<system-input>")
                && to_a.contains("- [db] DB? → pg")
                && !to_a.contains("Theme"),
            "{to_a}"
        );
        eventually(|| {
            inputs(&core, bot.thread_id)
                .iter()
                .any(|i| i.contains("- [ui] Theme? → dark"))
        })
        .await;
        let to_bot = inputs(&core, bot.thread_id)
            .into_iter()
            .find(|i| i.contains("Theme"))
            .unwrap();
        assert!(!to_bot.contains("DB?"), "{to_bot}");
        // The reopened task finishes again; this turn wrote no report, so the bot gets its full result.
        eventually(|| {
            inputs(&core, bot.thread_id)
                .iter()
                .filter(|i| i.contains(&format!("Task #{}", a.id)))
                .count()
                == 2
        })
        .await;
        let second = inputs(&core, bot.thread_id)
            .into_iter()
            .rfind(|i| i.contains(&format!("Task #{}", a.id)))
            .unwrap();
        assert!(
            second.contains("Result:") && !second.contains("→ report"),
            "{second}"
        );
    }
}
