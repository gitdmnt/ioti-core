//! OWNER: CoreBots. Reports: everything the user must answer or act on, from tasks and bots alike.
//!
//! One entry = one report that carries decisions: a task's end-of-turn report (`task_report`, kind `report`),
//! a task's report while it keeps working (its `report` tool, kind `ask`), or a bot's own report (the bot's
//! `report` tool, kind `report`, no task). Reports without decisions never come here; a task's go straight to
//! the owner bot as system input (`tasks.rs`). The author writes the entry for the user: an explanation in the
//! user's language and the decisions, and the harness shows them as they are. A new entry gets its answer form
//! (`forms.rs`) and a report card in the owner bot's main thread at once: a harness note
//! (`thread::append_note`) the chat renders as the explanation, with a button that opens the form in the form
//! panel of the right column, and the bot reads in a compact form as context. No bot turn starts.
//!
//! One open entry per subject: a task has at most one (its next report supersedes it), and a bot's report
//! may name one of its open reports to add to, its own or one of its tasks'. Adding to a task's report keeps
//! it the task's (the answers go to the task) and marks the added decisions `by_bot`. Adding never edits a
//! card the user may be reading: the old entry is resolved as superseded and a new card carries the merged
//! decisions (an end-of-turn report replaces the task's own decisions instead, since it lists every one
//! still open, and keeps the bot's).
//!
//! `queued` (open) → `resolved` (answered, superseded, or settled by the bot) | `dismissed` (closed without an
//! answer). The answer to a task's card goes to the task as a message (a finished task reopens) and a note in
//! the bot's thread records it: no bot turn. The answer to a bot's own card reaches the bot as system input.
//!
//! The harness adds one decision of its own (`hold_for_scope`, id `SCOPE_ID`): the task's branch changes
//! files outside its scope and was not merged. 「取り込む」 widens the scope by those files, so the turn the
//! answer reopens ends in the merge; any other answer leaves the branch held and tells the task to take the
//! changes back.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::i18n::{self, Msg};
use crate::scope::{self, Change};
use crate::{
    Core, CoreEvent, Notification, NotificationKind, bots, forms, notify, now_ms, tasks, thread,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    /// Short key, unique in the entry; the answer quotes it.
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
    /// Several options may be chosen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multi: bool,
    /// The owner bot added it to a task's report (`report` with the task's report `id`). The answer still
    /// goes to the task, and the task's next end-of-turn report keeps it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_bot: bool,
}

/// The structured report, as `task_report` and `ask` take it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Body {
    /// For the user, in their language (Markdown): what the task did or found and what is to be decided. The
    /// report card shows it above the form. Empty: the card falls back to `outcome`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub explanation: String,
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
    /// `task_report` only: at most `LEARNED_MAX` short lines a later agent doing the same kind of work would
    /// want and could not get from the repository (design-skills 6.3). Read by the skill review, not the bot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub learned: Vec<String>,
    /// `task_report` only: how each skill the task read served it (design-skills 6.3, `skill_feedback`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_feedback: Vec<SkillFeedback>,
    /// Set by the harness only (`hold_for_scope`): the files outside the task's scope that the decision
    /// `SCOPE_ID` asks about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_of_scope: Vec<Change>,
}

/// Id of the harness's decision about a branch that left its task's scope.
pub const SCOPE_ID: &str = "out_of_scope";
/// How many `learned` lines a report keeps.
pub const LEARNED_MAX: usize = 3;
/// A `skill_feedback` note is cut to this many characters.
const NOTE_CHARS: usize = 200;
/// How the message with the user's answers to a task's card starts. The skill review's difficulty judgement
/// leaves these out of the user's direct messages to the task (`skills::judge`).
pub const ANSWER_LEAD: &str = "The user answered the decisions of your";

/// What a task's report says of one skill it read.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SkillFeedback {
    pub name: String,
    pub verdict: Verdict,
    #[serde(default)]
    pub note: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Helped,
    Partial,
    Wrong,
    Outdated,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Helped => "helped",
            Verdict::Partial => "partial",
            Verdict::Wrong => "wrong",
            Verdict::Outdated => "outdated",
        }
    }

    /// The skill misled the task: the review looks at it to improve it (design-skills 6.3, 7).
    pub fn needs_fix(self) -> bool {
        matches!(self, Verdict::Wrong | Verdict::Outdated)
    }
}

impl Body {
    /// What the report card shows above the form.
    pub fn card_text(&self) -> &str {
        if self.explanation.is_empty() {
            &self.outcome
        } else {
            &self.explanation
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub bot_id: i64,
    /// None: the bot's own report.
    pub task_id: Option<i64>,
    pub task_title: Option<String>,
    /// report|ask
    pub kind: String,
    /// queued|resolved|dismissed
    pub status: String,
    pub body: Body,
    /// The task's final message of that turn, verbatim (empty for `ask`).
    pub raw: String,
    /// What was decided (the answers in one line), or why it closed.
    pub note: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub closed_at: Option<i64>,
    /// The entry's answer form, made with it.
    pub form_id: Option<i64>,
}

const SELECT: &str = "SELECT r.id, r.bot_id, r.task_id, t.title, r.kind, r.status, r.body, r.raw, r.note, r.created_at, r.updated_at, r.closed_at,
       (SELECT f.id FROM user_forms f WHERE f.entry_id = r.id ORDER BY f.id DESC LIMIT 1)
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
        closed_at: r.get(11)?,
        form_id: r.get(12)?,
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
            multi: d.multi,
            by_bot: false,
        });
    }
    // One line per skill, the last word on a skill named twice; empty names dropped.
    let mut skill_feedback: Vec<SkillFeedback> = Vec::new();
    for f in &b.skill_feedback {
        let name = f.name.trim();
        if name.is_empty() {
            continue;
        }
        skill_feedback.retain(|o| o.name != name);
        let line = f.note.trim().lines().next().unwrap_or("").trim();
        skill_feedback.push(SkillFeedback {
            name: name.into(),
            verdict: f.verdict,
            note: line.chars().take(NOTE_CHARS).collect(),
        });
    }
    let mut learned = clean(&b.learned);
    learned.truncate(LEARNED_MAX);
    Ok(Body {
        explanation: b.explanation.trim().into(),
        outcome: b.outcome.trim().into(),
        commits: clean(&b.commits),
        files: clean(&b.files),
        checks: clean(&b.checks),
        risks: clean(&b.risks),
        decisions,
        hold_merge: b.hold_merge,
        learned,
        skill_feedback,
        out_of_scope: b.out_of_scope.clone(),
    })
}

/// The task's branch changes `files` outside its scope and was not merged: adds the decision about them
/// (`SCOPE_ID`, first option = merge them) and what happened to the explanation, in the user's language.
pub fn hold_for_scope(core: &Core, body: &mut Body, files: Vec<Change>) {
    let lang = i18n::lang(core);
    let list: String = files
        .iter()
        .map(|c| format!("- {}: `{}`\n", Msg::ScopeKind(c.kind).text(lang), c.path))
        .collect();
    let held = Msg::ScopeHeld { list: &list }.text(lang);
    body.explanation = match body.explanation.trim() {
        "" => held,
        text => format!("{text}\n\n{held}"),
    };
    let send_back = Msg::ScopeSendBack.text(lang);
    body.decisions.retain(|d| d.id != SCOPE_ID);
    body.decisions.push(Decision {
        id: SCOPE_ID.into(),
        question: Msg::ScopeQuestion.text(lang),
        options: vec![Msg::ScopeAccept.text(lang), send_back.clone()],
        recommended: Some(send_back),
        reason: Msg::ScopeReason.text(lang),
        ..Default::default()
    });
    body.out_of_scope = files;
}

/// `task_merge` ran into the scope: asks the user on the task's report card, unless its open card asks
/// about the same files already.
pub fn ask_scope(core: &Arc<Core>, task_id: i64, files: Vec<Change>) -> anyhow::Result<()> {
    let asked = list(core, None, 0)?
        .iter()
        .any(|e| e.task_id == Some(task_id) && e.body.out_of_scope == files);
    if asked {
        return Ok(());
    }
    let mut body = Body::default();
    hold_for_scope(core, &mut body, files);
    submit(core, Author::Task(task_id), "ask", &body, "")?;
    Ok(())
}

/// The user's answer to the decision `SCOPE_ID` of a task's card, as the lines the task gets after the
/// answers. The first option (merge them) widens the task's scope by the files the card showed.
fn scope_answer(core: &Core, e: &Entry, f: &forms::Form) -> anyhow::Result<Option<String>> {
    let (Some(task_id), Some(q)) = (e.task_id, f.questions.iter().find(|q| q.id == SCOPE_ID))
    else {
        return Ok(None);
    };
    if e.body.out_of_scope.is_empty() {
        return Ok(None);
    }
    let accepted = f
        .answers
        .iter()
        .find(|a| a.id == SCOPE_ID)
        .is_some_and(|a| a.selected.len() == 1 && q.options.first() == a.selected.first());
    Ok(Some(if accepted {
        scope::widen_task(core, task_id, &e.body.out_of_scope)?;
        format!(
            "(harness) [{SCOPE_ID}] The user allows these changes, so your scope now includes those files and \
             the end of this turn merges your branch. Change nothing for this decision."
        )
    } else {
        format!(
            "(harness) [{SCOPE_ID}] The changes outside your scope are not merged. Unless the user's answer \
             says otherwise, take them back in a new commit (restore the deleted files, undo the edits and \
             additions outside the scope), then end your turn: the harness checks the branch again."
        )
    }))
}

/// The body as plain `key: value` text for the bot. Empty fields are left out.
pub fn render_body(b: &Body) -> String {
    let mut out = String::new();
    if !b.explanation.is_empty() {
        out.push_str(&format!("explanation (for the user): {}\n", b.explanation));
    }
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
            out.push_str(&format!(
                "- [{}] {}{}\n",
                d.id,
                d.question,
                if d.by_bot { " (added by the bot)" } else { "" }
            ));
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
        (None, _) => "you".into(),
    }
}

/// One line for `queue list`.
pub fn line(e: &Entry) -> String {
    let first = e.body.card_text().lines().next().unwrap_or("");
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

/// An entry read back in full (`queue show`): status, note, the body.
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

/// The report card as the bot reads it in its thread: where it comes from, that the harness handles the
/// answer, the task's explanation and the form's questions (lettered as Discord shows them).
fn render_card(e: &Entry, f: &forms::Form, superseded: &[i64]) -> String {
    let then = match e.task_id {
        Some(_) => {
            "The harness passes the user's answers to the task and resolves the report: nothing to do \
                    unless the user asks you about it."
        }
        None => "The user's answers arrive as <system-input>.",
    };
    let mut out = format!(
        "Report card #{} from {}, shown to the user in the chat; its answer form #{} waits in the form panel. {then}",
        e.id,
        origin(e),
        f.id
    );
    if !superseded.is_empty() {
        let ids: Vec<String> = superseded.iter().map(|s| format!("#{s}")).collect();
        out.push_str(&format!(
            " It replaces report card {}, now closed.",
            ids.join(", ")
        ));
    }
    out.push_str("\n\n");
    out.push_str(e.body.card_text());
    out.push_str("\n\n");
    out.push_str(&forms::render_questions(f));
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

/// Open entries of the bot (`None` = every bot), oldest first, then the newest `closed` resolved or
/// dismissed ones.
pub fn list(core: &Core, bot_id: Option<i64>, closed: usize) -> anyhow::Result<Vec<Entry>> {
    core.db.with(|c| {
        let mut out: Vec<Entry> = c
            .prepare(&format!(
                "{SELECT} WHERE (?1 IS NULL OR r.bot_id = ?1) AND r.status = 'queued' ORDER BY r.id"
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

/// bot id → open entries.
pub fn queued_counts(core: &Core) -> anyhow::Result<HashMap<i64, i64>> {
    core.db.with(|c| {
        Ok(c.prepare(
            "SELECT bot_id, COUNT(*) FROM task_reports WHERE status = 'queued' GROUP BY bot_id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
    })
}

/// Who a report is from.
#[derive(Clone, Copy, Debug)]
pub enum Author {
    Task(i64),
    /// The bot itself; `into` names one of the bot's open reports to add to: its own or one of its tasks'.
    Bot {
        bot_id: i64,
        into: Option<i64>,
    },
}

/// Files a report and shows it to the user: a new entry with its answer form, a report card in the owner
/// bot's thread and one needs_input notification. Never starts a bot turn. The subject's open entry (the
/// task's, or the bot's `into`) is superseded: an end-of-turn report (`kind` report from a task) replaces its
/// decisions, any other report adds to them (same id: replaced).
pub fn submit(
    core: &Arc<Core>,
    author: Author,
    kind: &str,
    body: &Body,
    raw: &str,
) -> anyhow::Result<Entry> {
    anyhow::ensure!(matches!(kind, "report" | "ask"), "unknown kind `{kind}`");
    let mut body = validate(body)?;
    anyhow::ensure!(!body.decisions.is_empty(), "nothing to decide");
    let prev: Vec<Entry> = match author {
        Author::Task(t) => core.db.with(|c| {
            Ok(c.prepare(&format!(
                "{SELECT} WHERE r.task_id = ?1 AND r.status IN ('queued','taken') ORDER BY r.id"
            ))?
            .query_map([t], row)?
            .collect::<rusqlite::Result<_>>()?)
        })?,
        Author::Bot { into: None, .. } => Vec::new(),
        Author::Bot {
            bot_id,
            into: Some(id),
        } => {
            let e = get(core, id)
                .ok()
                .filter(|e| e.bot_id == bot_id && e.status == "queued");
            vec![e.ok_or_else(|| {
                anyhow::anyhow!(
                    "report #{id} is not an open report of yours or of your tasks (report list shows them)"
                )
            })?]
        }
    };
    // Adding to a task's report keeps it the task's: the answers go to the task.
    let (bot_id, task_id) = match author {
        Author::Task(t) => (tasks::get(core, t)?.bot_id, Some(t)),
        Author::Bot { bot_id, .. } => (bot_id, prev.first().and_then(|p| p.task_id)),
    };
    if matches!(author, Author::Bot { .. }) && task_id.is_some() {
        for d in &mut body.decisions {
            d.by_bot = true;
        }
    }
    let replaces = matches!(author, Author::Task(_)) && kind == "report";
    // A task's end-of-turn report was localized when `task_report` filed it (`tasks::file_report`); its
    // fallback body is the final message, not something the task can fix any more.
    if !replaces {
        let thread_id = match author {
            Author::Task(t) => tasks::get(core, t)?.thread_id,
            Author::Bot { bot_id, .. } => bots::get(core, bot_id)?.thread_id,
        };
        crate::report_images::localize(core, thread_id, &mut body)?;
    }

    if replaces {
        // The task lists its own open decisions; the ones the bot added stay unless the task answers them
        // by id.
        let kept: Vec<Decision> = prev
            .iter()
            .flat_map(|p| p.body.decisions.iter())
            .filter(|d| d.by_bot && body.decisions.iter().all(|n| n.id != d.id))
            .cloned()
            .collect();
        body.decisions.extend(kept);
    }
    let mut kind = if matches!(author, Author::Bot { .. }) && task_id.is_some() {
        // Upgraded to `report` below when the task's open entry is an end-of-turn report.
        "ask"
    } else {
        kind
    };
    let mut raw = raw.to_owned();
    if !prev.is_empty() && !replaces {
        let mut decisions: Vec<Decision> = Vec::new();
        let mut explanation: Vec<&str> = Vec::new();
        for p in &prev {
            decisions.extend(p.body.decisions.iter().cloned());
            explanation.push(p.body.card_text());
            if p.kind == "report" {
                kind = "report";
                if raw.is_empty() {
                    raw = p.raw.clone();
                }
            }
        }
        decisions.retain(|d| body.decisions.iter().all(|n| n.id != d.id));
        decisions.extend(body.decisions);
        explanation.push(&body.explanation);
        explanation.retain(|t| !t.trim().is_empty());
        let outcome = match body.outcome.as_str() {
            "" => prev
                .last()
                .map(|p| p.body.outcome.clone())
                .unwrap_or_default(),
            o => o.to_owned(),
        };
        // The decision about the scope stays with its files.
        let out_of_scope = match body.out_of_scope.is_empty() {
            true if decisions.iter().any(|d| d.id == SCOPE_ID) => prev
                .iter()
                .rev()
                .map(|p| p.body.out_of_scope.clone())
                .find(|f| !f.is_empty())
                .unwrap_or_default(),
            _ => std::mem::take(&mut body.out_of_scope),
        };
        body = Body {
            explanation: explanation.join("\n\n"),
            outcome,
            decisions,
            out_of_scope,
            ..body
        };
    }
    let now = now_ms();
    let id = core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO task_reports(bot_id, task_id, kind, body, raw, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![bot_id, task_id, kind, serde_json::to_string(&body)?, raw, now],
        )?;
        let id = tx.last_insert_rowid();
        for p in &prev {
            tx.execute(
                "UPDATE task_reports SET status = 'resolved', closed_at = ?2, note = 'superseded by #' || ?3 WHERE id = ?1",
                params![p.id, now, id],
            )?;
        }
        tx.commit()?;
        Ok(id)
    })?;
    let superseded: Vec<i64> = prev.iter().map(|p| p.id).collect();
    for s in &superseded {
        forms::close_for_entry(core, *s, bot_id)?;
        changed(core, &get(core, *s)?);
    }
    post_card(core, &get(core, id)?, &superseded)?;
    let e = get(core, id)?;
    changed(core, &e);
    notify_new(core, &e);
    Ok(e)
}

/// Makes the entry's answer form and puts its report card into the bot's thread.
fn post_card(core: &Arc<Core>, e: &Entry, superseded: &[i64]) -> anyhow::Result<()> {
    let f = forms::create_for_entry(core, e)?;
    let thread_id = bots::get(core, e.bot_id)?.thread_id;
    let event = thread::append_note(
        core,
        thread_id,
        &format!("kind=\"report\" entry=\"{}\" form=\"{}\"", e.id, f.id),
        &render_card(e, &f, superseded),
    )?;
    core.db.with(|c| {
        Ok(c.execute(
            "UPDATE task_reports SET card_event = ?2 WHERE id = ?1",
            params![e.id, event],
        )?)
    })?;
    Ok(())
}

/// Open entries from before report cards (taken by the bot or still queued) get theirs now: the forms the
/// bot made for them are withdrawn, and each gets its own form and card, oldest first. Open quick forms of
/// `ask_user` stay as they are. Runs at startup.
pub fn post_missing_cards(core: &Arc<Core>) -> anyhow::Result<()> {
    let ids: Vec<i64> = core.db.with(|c| {
        c.execute(
            "UPDATE task_reports SET status = 'queued', taken_at = NULL WHERE status = 'taken'",
            [],
        )?;
        Ok(c.prepare(
            "SELECT id FROM task_reports WHERE status = 'queued' AND card_event IS NULL ORDER BY id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
    })?;
    for id in ids {
        let e = get(core, id)?;
        forms::close_for_entry(core, e.id, e.bot_id)?;
        if e.body.decisions.is_empty() {
            close(core, None, id, "dismissed", "nothing to decide")?;
            continue;
        }
        post_card(core, &e, &[])?;
        changed(core, &get(core, id)?);
    }
    Ok(())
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

/// The user answered the entry's form `f` (in the app or, recorded by the bot, in Discord), and the entry is
/// resolved with the answers as its note. A task's report: the answers go to the task as a message from the
/// user (a finished task reopens) and a note in the bot's thread records it; no bot turn starts, unless the
/// bot added decisions to the report (`by_bot`): then the answers also reach the bot as system input, its
/// own marked, so it acts on them. The bot's own report: the answers reach the bot as system input, which
/// starts its turn. So does an answer the task could not take, for the bot to pass on with `task_message`.
pub(crate) fn answered(core: &Arc<Core>, entry_id: i64, f: &forms::Form) -> anyhow::Result<()> {
    let e = get(core, entry_id)?;
    let via = if f.via.as_deref() == Some("discord") {
        " in Discord"
    } else {
        ""
    };
    let answers = forms::render_answer_lines(f);
    let thread_id = bots::get(core, e.bot_id)?.thread_id;
    let added: Vec<&str> = e
        .body
        .decisions
        .iter()
        .filter(|d| d.by_bot)
        .map(|d| d.id.as_str())
        .collect();
    let added = format!("[{}]", added.join("], ["));
    let bot_added = e.body.decisions.iter().any(|d| d.by_bot);
    // Sent before the entry closes: a finished task is queued again first, so closing the entry never
    // frees its worktree (task #77).
    let passed = match e.task_id {
        Some(t) => {
            let mut text = format!(
                "{ANSWER_LEAD} {} (report card #{}){via}:\n{answers}",
                if e.kind == "ask" {
                    "question"
                } else {
                    "report"
                },
                e.id
            );
            if bot_added {
                text.push_str(&format!(
                    "\n(Your owner bot added {added} to your report; it gets these answers too.)"
                ));
            }
            if let Some(note) = scope_answer(core, &e, f)? {
                text.push_str(&format!("\n{note}"));
            }
            tasks::send(core, t, text).map_err(|err| (Some(t), err))
        }
        None => Err((None, anyhow::anyhow!("your own report"))),
    };
    close(core, None, e.id, "resolved", &forms::answer_summary(f))?;
    match passed {
        Ok(()) if bot_added => {
            bots::enqueue_system_input(
                core,
                e.bot_id,
                format!(
                    "The user answered report #{} ({}){via}; the harness passed all the answers to the task \
                     and resolved the report. You added {added}: act on those answers now (the task has them \
                     too, do not pass them again).\n{answers}",
                    e.id,
                    origin(&e)
                ),
            )?;
        }
        Ok(()) => {
            thread::append_note(
                core,
                thread_id,
                &format!("kind=\"answer\" entry=\"{}\" form=\"{}\"", e.id, f.id),
                &format!(
                    "The user answered report #{} ({}){via}; the harness passed the answers to the task and \
                     resolved the report.\n{answers}",
                    e.id,
                    origin(&e)
                ),
            )?;
        }
        Err((task, err)) => {
            let todo = match task {
                Some(t) => format!(
                    "The harness could not pass them to the task ({err:#}): pass them with task_message \
                     {{\"id\": {t}, ...}} (quote the ids)."
                ),
                None => "Act on them now; the report is resolved.".into(),
            };
            bots::enqueue_system_input(
                core,
                e.bot_id,
                format!(
                    "The user answered {}{via}{}:\n{answers}\n{todo}",
                    match e.task_id {
                        Some(_) => format!("report #{} ({})", e.id, origin(&e)),
                        None => format!("your report #{}", e.id),
                    },
                    if via.is_empty() {
                        ""
                    } else {
                        " (you recorded their reply with report answer)"
                    }
                ),
            )?;
        }
    }
    Ok(())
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

/// The bot settled the entry itself (the user decided in the chat and the bot passed it on). `bot_id` None =
/// any bot.
pub fn resolve(core: &Core, bot_id: Option<i64>, id: i64, note: &str) -> anyhow::Result<Entry> {
    close(core, bot_id, id, "resolved", note)
}

/// Closes the entry and its card without an answer; the task is not told. `bot_id` None = the user (UI, the
/// card's 「破棄」): a note in the bot's thread records it. The bot's own dismiss needs no note.
pub fn dismiss(core: &Core, bot_id: Option<i64>, id: i64) -> anyhow::Result<Entry> {
    let e = close(core, bot_id, id, "dismissed", "")?;
    if bot_id.is_none() {
        let thread_id = bots::get(core, e.bot_id)?.thread_id;
        thread::append_note(
            core,
            thread_id,
            &format!("kind=\"dismissed\" entry=\"{}\"", e.id),
            &format!(
                "The user dismissed report card #{} ({}) without answering; nobody was told.",
                e.id,
                origin(&e)
            ),
        )?;
    }
    Ok(e)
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
                        multi: false,
                        by_bot: false,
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
    use ioti_router::ScriptedLlm;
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
            model: None,
        }
    }

    async fn call(tools: &[Arc<dyn Tool>], name: &str, args: Value) -> (String, bool) {
        let tool = tools.iter().find(|t| t.def().name == name).unwrap();
        let out = tool.call(args, &cx()).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                ioti_router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (text, out.is_error)
    }

    fn decision(id: &str) -> Value {
        json!({"id": id, "question": format!("{id}?"), "options": ["a", "b"], "recommended": "a"})
    }

    fn report(explanation: &str, ids: &[&str]) -> Value {
        json!({"explanation": explanation, "decisions": ids.iter().map(|i| decision(i)).collect::<Vec<_>>()})
    }

    fn notes(core: &Core, bot: &bots::Bot) -> Vec<String> {
        thread::load_live(core, bot.thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| thread::is_note(m))
            .map(thread::visible_text)
            .collect()
    }

    #[test]
    fn validate_trims_numbers_and_rejects() {
        let b = validate(&Body {
            explanation: " why ".into(),
            outcome: "  done ".into(),
            files: vec![" a.rs ".into(), " ".into()],
            decisions: vec![Decision {
                question: " Go? ".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            (b.explanation.as_str(), b.outcome.as_str(), b.files.len()),
            ("why", "done", 1)
        );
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

    #[test]
    fn validate_keeps_three_learned_and_one_line_per_skill() {
        let b: Body = serde_json::from_value(json!({
            "learned": ["a", " ", "b", "c", "d"],
            "skill_feedback": [
                {"name": " greet ", "verdict": "helped", "note": "first"},
                {"name": "", "verdict": "wrong"},
                {"name": "greet", "verdict": "outdated", "note": " line one \nline two"}
            ]
        }))
        .unwrap();
        let b = validate(&b).unwrap();
        assert_eq!(b.learned, ["a", "b", "c"]);
        assert_eq!(
            b.skill_feedback,
            [SkillFeedback {
                name: "greet".into(),
                verdict: Verdict::Outdated,
                note: "line one".into(),
            }]
        );
        assert!(
            serde_json::from_value::<Body>(
                json!({"skill_feedback": [{"name": "x", "verdict": "great"}]})
            )
            .is_err()
        );
    }

    /// The path a localized link names (`file://`, percent-encoded), as the transcript reads it.
    fn linked(text: &str) -> String {
        let i = text.rfind("](file://").unwrap() + 9;
        let end = i + text[i..].find(')').unwrap();
        urlencoding::decode(&text[i..end]).unwrap().into_owned()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_copy_the_local_images_they_show_into_the_data_folder() {
        let (core, _llm, _dir) =
            testutil::core((0..10).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let input = BotInput {
            name: "Ann".into(),
            model: "test/m".into(),
            ..Default::default()
        };
        let bot = bots::create(&core, &input).unwrap();
        let task = tasks::create(&core, bot.id, &TaskInput::brief("A", "go")).unwrap();
        eventually(|| tasks::get(&core, task.id).unwrap().status == "done").await;
        let main = tools::task_tools(&core, bot.id);
        let sub = tools::sub_agent_tools(&core, bot.id, task.id);

        // Outside the data folder, a name with a space as a screenshot folder may have.
        let shots = tempfile::tempdir().unwrap();
        let png = b"\x89PNG\r\n\x1a\nimage".to_vec();
        let (shot, text) = (
            shots.path().join("a shot.png"),
            shots.path().join("notes.png"),
        );
        std::fs::write(&shot, &png).unwrap();
        std::fs::write(&text, "not an image").unwrap();
        let url = format!("file://{}/a%20shot.png", shots.path().display());
        let explanation = format!(
            "Before ![shot](<{}>) and `![code](/missing.png)`, [the file]({}) ![notes](/x/notes.txt) after.",
            shot.display(),
            text.display()
        );
        let args = json!({
            "explanation": explanation,
            "decisions": [{"id": "q", "question": format!("Like ![s]({url})?"), "options": ["a"]}],
        });
        let (out, err) = call(&main, "report", args).await;
        assert!(!err, "{out}");
        let e = get(&core, 1).unwrap();
        let copy = linked(&e.body.explanation);
        let outputs = crate::agent::spill_dir(&core, bot.thread_id);
        assert!(copy.starts_with(&outputs.display().to_string()), "{copy}");
        assert_eq!(linked(&e.body.decisions[0].question), copy);
        // Only the link changed.
        let i = e.body.explanation.find("](").unwrap() + 2;
        let end = i + e.body.explanation[i..].find(')').unwrap();
        assert_eq!(
            format!("{}{}", &e.body.explanation[..i], &e.body.explanation[end..]),
            explanation.replacen(&format!("<{}>", shot.display()), "", 1)
        );
        // The copy stays readable after the original is gone.
        std::fs::remove_file(&shot).unwrap();
        assert_eq!(crate::tools::image::read_output(&core, &copy).unwrap(), png);

        // Missing images and files that are not images refuse the report, copying nothing.
        let before = std::fs::read_dir(&outputs).unwrap().count();
        let (out, err) = call(&main, "report", report(&explanation, &["r"])).await;
        assert!(
            err && out.contains(&shot.display().to_string()) && out.contains("Take them again"),
            "{out}"
        );
        let not_image = format!("![n]({})", text.display());
        let (out, err) = call(&sub, "report", report(&not_image, &["r"])).await;
        assert!(err && out.contains("notes.png"), "{out}");
        assert_eq!(std::fs::read_dir(&outputs).unwrap().count(), before);
        assert_eq!(list(&core, None, 0).unwrap().len(), 1);

        // An image already in the data folder stays where it is.
        let inside = format!(
            "![copy]({copy}) ![again](file://{})",
            copy.replace(' ', "%20")
        );
        let (out, err) = call(&sub, "report", report(&inside, &["r"])).await;
        assert!(!err, "{out}");
        let e = list(&core, Some(bot.id), 0)
            .unwrap()
            .into_iter()
            .find(|e| e.task_id.is_some())
            .unwrap();
        assert_eq!(e.body.explanation, inside);
        assert_eq!(std::fs::read_dir(&outputs).unwrap().count(), before);

        // A task's own report copies into the task's thread folder.
        let other = shots.path().join("b.png");
        std::fs::write(&other, &png).unwrap();
        let (out, err) = call(
            &sub,
            "report",
            report(&format!("![b]({})", other.display()), &["s"]),
        )
        .await;
        assert!(!err, "{out}");
        let e = list(&core, Some(bot.id), 0)
            .unwrap()
            .into_iter()
            .find(|e| e.task_id.is_some())
            .unwrap();
        let task_copy = linked(&e.body.explanation);
        assert!(
            task_copy.starts_with(
                &crate::agent::spill_dir(&core, task.thread_id)
                    .display()
                    .to_string()
            ),
            "{task_copy}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_of_tasks_and_bots_become_cards() {
        let (core, _llm, _dir) =
            testutil::core((0..30).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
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
            let input = TaskInput::brief(title, "go");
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
        for removed in ["ask", "queue"] {
            assert!(
                main.iter().chain(&sub_a).all(|t| t.def().name != removed),
                "{removed} is gone"
            );
        }
        // ask_user is the main bot's only.
        assert!(main.iter().any(|t| t.def().name == "ask_user"));
        assert!(sub_a.iter().all(|t| t.def().name != "ask_user"));

        let (out, err) = call(
            &sub_a,
            "report",
            json!({"explanation": "c", "decisions": []}),
        )
        .await;
        assert!(err && out.contains("nothing to decide"), "{out}");
        let (out, err) = call(&sub_a, "report", report("first", &["x"])).await;
        assert!(
            !err && out.starts_with("Shown to the user as report card #1 (1 decision"),
            "{out}"
        );
        // A task has one open report: the next one supersedes it with everything in one new card.
        let (out, _) = call(&sub_a, "report", report("second", &["x", "y"])).await;
        assert!(
            out.starts_with("Shown to the user as report card #2 (2 decision"),
            "{out}"
        );
        let old = get(&core, 1).unwrap();
        assert_eq!(
            (old.status.as_str(), old.note.as_str()),
            ("resolved", "superseded by #2")
        );
        assert_eq!(
            crate::forms::get(&core, old.form_id.unwrap())
                .unwrap()
                .status,
            "dismissed"
        );
        let e = get(&core, 2).unwrap();
        assert_eq!(e.body.explanation, "first\n\nsecond");
        call(&sub_b, "report", report("other task", &["z"])).await;
        assert_eq!(queued_counts(&core).unwrap()[&bot.id], 2);
        let cards = notes(&core, &bot);
        assert_eq!(cards.len(), 3);
        assert!(
            cards[1].contains("Report card #2 from task #1 \"A\"")
                && cards[1].contains("It replaces report card #1, now closed.")
                && cards[1].contains("first\n\nsecond\n\n1. [x] x? (one option)"),
            "{}",
            cards[1]
        );

        let (out, _) = call(&main, "report", json!({"action": "list"})).await;
        assert!(
            out.starts_with(
                "#2 queued ask from task #1 \"A\", 2 decision(s): first\n#3 queued ask from task #2"
            ) && out.contains("You have 2 unanswered form(s):\nReport #2 (task #1 \"A\"):"),
            "{out}"
        );
        let (out, _) = call(&theirs, "report", json!({"action": "list"})).await;
        assert_eq!(out, "No report or form is open.");
        let (out, err) = call(&theirs, "report", json!({"action": "dismiss", "id": 2})).await;
        assert!(err, "{out}");

        // The bot's own report: a card like a task's; adding to it supersedes it. Another bot's cannot be added to.
        let (out, err) = call(&main, "report", report("merge?", &["m"])).await;
        assert!(
            !err && out.starts_with("Shown to the user as report card #4"),
            "{out}"
        );
        let (out, err) = call(
            &theirs,
            "report",
            json!({"id": 4, "explanation": "e", "decisions": [decision("q")]}),
        )
        .await;
        assert!(err && out.contains("not an open report of yours"), "{out}");
        let (out, err) = call(
            &main,
            "report",
            json!({"id": 4, "explanation": "and samples", "decisions": [decision("s")]}),
        )
        .await;
        assert!(
            !err && out.contains("#5") && out.contains("replacing report #4"),
            "{out}"
        );
        let mine = get(&core, 5).unwrap();
        assert_eq!((mine.task_id, mine.body.decisions.len()), (None, 2));
        assert_eq!(get(&core, 4).unwrap().status, "resolved");
        assert!(notes(&core, &bot)[4].contains("Report card #5 from you"));

        // Its answer reaches the bot as system input and resolves it.
        let answers = |ids: &[&str]| {
            ids.iter()
                .map(|i| crate::forms::Answer {
                    id: (*i).into(),
                    selected: vec!["b".into()],
                    other: String::new(),
                })
                .collect::<Vec<_>>()
        };
        crate::forms::answer(&core, mine.form_id.unwrap(), &answers(&["m", "s"])).unwrap();
        assert_eq!(get(&core, 5).unwrap().note, "m: b; s: b");
        eventually(|| {
            thread::load_live(&core, bot.thread_id)
                .unwrap()
                .1
                .iter()
                .any(|m| {
                    thread::visible_text(m)
                        .contains("The user answered your report #5:\n- [m] m?\n  answer: b")
                })
        })
        .await;

        // The user's 「破棄」 dismisses the card and leaves a note; the task is not told.
        dismiss(&core, None, 3).unwrap();
        assert!(
            notes(&core, &bot)
                .last()
                .unwrap()
                .contains("The user dismissed report card #3")
        );
        let (out, _) = call(
            &main,
            "report",
            json!({"action": "resolve", "id": 2, "note": "x: a"}),
        )
        .await;
        assert_eq!(out, "Resolved #2. 0 open.");
        let (out, err) = call(&main, "report", json!({"action": "resolve", "id": 2})).await;
        assert!(err && out.contains("already resolved"), "{out}");
        let (out, _) = call(&main, "report", json!({"action": "history"})).await;
        assert!(
            out.lines()
                .any(|l| l.starts_with("#2 resolved ask from task #1 \"A\"")
                    && l.ends_with("(note: x: a)")),
            "{out}"
        );
        let (out, _) = call(&main, "report", json!({"action": "show", "id": 2})).await;
        assert!(
            out.starts_with("Queue entry #2 (ask, resolved) from task #1 \"A\".\nnote: x: a\nexplanation (for the user): first"),
            "{out}"
        );
        let (out, err) = call(&theirs, "report", json!({"action": "show", "id": 2})).await;
        assert!(err && out.contains("not found"), "{out}");

        // The bot adds to a task's open report: it stays the task's, the added decisions are marked.
        call(&sub_b, "report", report("b again", &["z"])).await;
        let (out, err) = call(
            &main,
            "report",
            json!({"id": 6, "explanation": "also", "decisions": [decision("q")]}),
        )
        .await;
        assert!(
            !err && out.contains("#7") && out.contains("stays task #2's report"),
            "{out}"
        );
        let added = get(&core, 7).unwrap();
        assert_eq!((added.task_id, added.kind.as_str()), (Some(b.id), "ask"));
        let marks: Vec<(&str, bool)> = added
            .body
            .decisions
            .iter()
            .map(|d| (d.id.as_str(), d.by_bot))
            .collect();
        assert_eq!(marks, vec![("z", false), ("q", true)]);
        // The task's end-of-turn report replaces its own decisions and keeps the bot's.
        let body = Body {
            explanation: "final".into(),
            decisions: vec![Decision {
                id: "w".into(),
                question: "w?".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let last = submit(&core, Author::Task(b.id), "report", &body, "").unwrap();
        let ids: Vec<&str> = last.body.decisions.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["w", "q"]);
        // The answers go to the task, and the bot gets them too for the decisions it added.
        let free = |id: &str| crate::forms::Answer {
            id: id.into(),
            selected: vec![],
            other: "ok".into(),
        };
        crate::forms::answer(&core, last.form_id.unwrap(), &[free("w"), free("q")]).unwrap();
        let task_b = tasks::get(&core, b.id).unwrap();
        eventually(|| {
            thread::load_live(&core, task_b.thread_id)
                .unwrap()
                .1
                .iter()
                .any(|m| {
                    thread::visible_text(m).contains("Your owner bot added [q] to your report")
                })
        })
        .await;
        eventually(|| {
            thread::load_live(&core, bot.thread_id)
                .unwrap()
                .1
                .iter()
                .any(|m| {
                    thread::visible_text(m).contains("You added [q]: act on those answers now")
                })
        })
        .await;
    }

    /// Open reports from before cards get one at startup; open quick forms of `ask_user` stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn old_open_entries_and_forms_get_cards() {
        let (core, _llm, _dir) =
            testutil::core((0..10).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = bots::create(
            &core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let body = serde_json::to_string(&Body {
            outcome: "old".into(),
            decisions: vec![Decision {
                id: "x".into(),
                question: "x?".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO task_reports(bot_id, status, body, taken_at, created_at, updated_at) VALUES (?1, 'taken', ?2, 1, 1, 1)",
                    params![bot.id, body],
                )?;
                c.execute(
                    "INSERT INTO user_forms(bot_id, title, questions, created_at) VALUES (?1, 'Pick', '[{\"id\":\"q\",\"question\":\"q?\",\"options\":[],\"multi\":false,\"reason\":\"\"}]', 1)",
                    [bot.id],
                )?;
                Ok(())
            })
            .unwrap();
        post_missing_cards(&core).unwrap();
        let open = list(&core, Some(bot.id), 0).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].status.as_str(), open[0].body.card_text()),
            ("queued", "old")
        );
        // The quick form of `ask_user` stays open as it is.
        let quick = crate::forms::get(&core, 1).unwrap();
        assert_eq!((quick.status.as_str(), quick.entry_id), ("open", None));
        assert_eq!(notes(&core, &bot).len(), 1);
        // Run again: nothing more.
        post_missing_cards(&core).unwrap();
        assert_eq!(notes(&core, &bot).len(), 1);
    }
}
