//! The report queue's tools. Sub-agent tasks: `task_report` (the structured report of a turn, asked for by
//! the report step in `tasks.rs`) and `ask` (decisions needed while the work goes on). The bot: `queue`
//! (list, take, release, resolve, dismiss, history, show) and `ask_user` (show, list or withdraw forms for the user's decisions, or record their Discord reply as an answer, `forms.rs`).

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::forms::{self, Answer, Question};
use crate::reports::{self, Body, Decision};
use crate::{Core, tasks};

pub const REPORT: &str = "task_report";
pub const ASK: &str = "ask";
pub const QUEUE: &str = "queue";
pub const ASK_USER: &str = "ask_user";

fn decisions_schema(description: &str) -> Value {
    json!({
        "type": "array",
        "description": description,
        "items": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Short key, unique here; quoted back with the answer." },
                "question": { "type": "string" },
                "options": { "type": "array", "items": { "type": "string" }, "description": "The choices; omit for a free-text answer." },
                "recommended": { "type": "string", "description": "The option you recommend." },
                "reason": { "type": "string", "description": "What the decision affects and why you recommend that option." }
            },
            "required": ["id", "question"]
        }
    })
}

fn strings(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

fn report_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "outcome": { "type": "string", "description": "What this turn did and found, in a few sentences. Say plainly what is not done." },
            "commits": strings("Commits made this turn: `<short hash> <subject>`."),
            "files": strings("Files changed (paths)."),
            "checks": strings("Checks run and their results, e.g. `cargo test --workspace: 412 passed`. Name the ones you skipped."),
            "risks": strings("Risks, unverified points, known gaps."),
            "decisions": decisions_schema("Every decision only the user can make that is still open, including ones you asked earlier and got no answer to. Empty when there is none."),
            "hold_merge": { "type": "boolean", "description": "Only for a task in a git worktree: true keeps the harness from integrating this turn's commits into the default branch (say why in `outcome`). Default false." },
        },
        "required": ["outcome", "decisions"]
    })
}

/// `task_report`: files the structured report of the task's current turn (`tasks::file_report`).
pub struct TaskReport {
    pub core: Arc<Core>,
    pub task_id: i64,
}

impl Tool for TaskReport {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: REPORT.into(),
            description: "Files the structured report of your turn. Call it once, when the report step asks for it \
                          after your final message (calling it again replaces the report). Without decisions it goes \
                          to the orchestrator at once; with decisions it waits in the report queue until the \
                          orchestrator takes it."
                .into(),
            parameters: report_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let body: Body = match parse(REPORT, args, &report_schema()) {
                Ok(b) => b,
                Err(e) => return e,
            };
            let filed = reports::validate(&body)
                .and_then(|b| tasks::file_report(&self.core, self.task_id, b));
            match filed {
                Ok(()) => ToolOutput::text(
                    "Report filed. End your turn now: reply with `Reported.` only.",
                ),
                Err(e) => ToolOutput::error(format!("{REPORT} failed: {e:#}")),
            }
        })
    }
}

#[derive(Deserialize)]
struct AskArgs {
    #[serde(default)]
    context: String,
    decisions: Vec<Decision>,
}

fn ask_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "context": { "type": "string", "description": "The situation: what you found and why you need the decisions." },
            "decisions": decisions_schema("The decisions, at least one."),
        },
        "required": ["context", "decisions"]
    })
}

/// `ask`: decisions a task needs while it keeps working.
pub struct Ask {
    pub core: Arc<Core>,
    pub task_id: i64,
}

impl Tool for Ask {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: ASK.into(),
            description: "Asks the user for decisions while you keep working. They wait in the report queue until the \
                          orchestrator takes them up with the user; the answer comes back later as a message to you \
                          (a finished task is reopened). It does not block: continue with what does not depend on \
                          the answer, or end your turn. Decisions that only come up at the end belong in \
                          `task_report` instead."
                .into(),
            parameters: ask_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: AskArgs = match parse(ASK, args, &ask_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let body = Body {
                outcome: a.context,
                decisions: a.decisions,
                ..Default::default()
            };
            match reports::enqueue(&self.core, self.task_id, "ask", &body, "") {
                Ok(e) => ToolOutput::text(format!(
                    "Queued as #{} ({} open decision(s)). Do not wait: continue other work or end your turn.",
                    e.id,
                    e.body.decisions.len()
                )),
                Err(e) => ToolOutput::error(format!("{ASK} failed: {e:#}")),
            }
        })
    }
}

#[derive(Deserialize)]
struct QueueArgs {
    action: String,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    note: String,
}

fn queue_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["list", "take", "release", "resolve", "dismiss", "history", "show"] },
            "id": { "type": "integer", "description": "take: the entry (default: the oldest queued). release, resolve, dismiss, show: required." },
            "note": { "type": "string", "description": "resolve: one line on what the user decided." }
        },
        "required": ["action"]
    })
}

/// Closed entries `queue history` lists.
const HISTORY: usize = 20;

/// `queue`: the bot's side of the report queue.
pub struct Queue {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

impl Queue {
    fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let a: QueueArgs = parse(QUEUE, args, &queue_schema())?;
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{QUEUE} failed: {e:#}"));
        let need_id = || {
            a.id.ok_or_else(|| ToolOutput::error(format!("{} needs `id`.", a.action)))
        };
        match a.action.as_str() {
            "list" => {
                let open: Vec<String> = reports::list(&self.core, Some(self.bot_id), 0)
                    .map_err(fail)?
                    .iter()
                    .map(reports::line)
                    .collect();
                if open.is_empty() {
                    return Ok("The report queue is empty.".into());
                }
                Ok(open.join("\n"))
            }
            "take" => match reports::take(&self.core, self.bot_id, a.id).map_err(fail)? {
                Some(e) => Ok(reports::render(&e)),
                None => Ok("Nothing is queued.".into()),
            },
            "release" => {
                let e =
                    reports::release(&self.core, Some(self.bot_id), need_id()?).map_err(fail)?;
                Ok(format!(
                    "Released #{}: it is queued again and its open form is withdrawn.",
                    e.id
                ))
            }
            "history" => {
                let closed: Vec<String> = reports::list(&self.core, Some(self.bot_id), HISTORY)
                    .map_err(fail)?
                    .iter()
                    .filter(|e| e.closed_at.is_some())
                    .map(|e| {
                        let note = if e.note.is_empty() {
                            String::new()
                        } else {
                            format!(" (note: {})", e.note)
                        };
                        format!("{}{note}", reports::line(e))
                    })
                    .collect();
                if closed.is_empty() {
                    return Ok("No closed entries.".into());
                }
                Ok(closed.join("\n"))
            }
            "show" => {
                let e = reports::get(&self.core, need_id()?).map_err(fail)?;
                if e.bot_id != self.bot_id {
                    return Err(ToolOutput::error(format!(
                        "{QUEUE} failed: queue entry #{} not found",
                        e.id
                    )));
                }
                Ok(reports::show(&e))
            }
            "resolve" => {
                let e = reports::resolve(&self.core, Some(self.bot_id), need_id()?, &a.note)
                    .map_err(fail)?;
                let left = reports::queued_counts(&self.core)
                    .map_err(fail)?
                    .get(&self.bot_id)
                    .copied()
                    .unwrap_or(0);
                Ok(format!("Resolved #{}. {left} queued.", e.id))
            }
            "dismiss" => {
                let e =
                    reports::dismiss(&self.core, Some(self.bot_id), need_id()?).map_err(fail)?;
                Ok(format!("Dismissed #{}.", e.id))
            }
            other => Err(ToolOutput::error(format!(
                "Unknown action `{other}`: use list, take, release, resolve, dismiss, history or show."
            ))),
        }
    }
}

impl Tool for Queue {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: QUEUE.into(),
            description: "The report queue: reports of your tasks that carry decisions for the user. Entries wait \
                          there without starting a turn. `list` shows queued and taken entries. `take` returns one \
                          entry in full (the oldest queued, or `id`) and marks it taken; take one at a time, and \
                          only when the user asks for the next one or hands one over. Then explain it in the chat, \
                          put its decisions to the user with `ask_user`, pass the answers to the task with \
                          `task_message` when they arrive, and `resolve` the entry. `release` puts a taken entry back to \
                          queued and withdraws its open form: use it when the user says \"later\" or wants to set \
                          the entry aside for now. `dismiss` closes an entry that is moot. `history` lists the \
                          newest closed entries and `show` reads any entry in full without changing it."
                .into(),
            parameters: queue_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.run(args) {
                Ok(text) => ToolOutput::text(text),
                Err(e) => e,
            }
        })
    }
}

#[derive(Deserialize)]
struct AskUserArgs {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    entry_id: Option<i64>,
    #[serde(default)]
    task_id: Option<i64>,
    #[serde(default)]
    questions: Vec<Question>,
    #[serde(default)]
    answers: Vec<Answer>,
}

fn ask_user_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["show", "withdraw", "list", "answer"], "description": "show (default): show a new form, or add the questions to the entry's open form. withdraw: close the open form `id` without an answer; its queue entry stays as it is. list: your unanswered forms with their questions and lettered options, and how to record a reply. answer: record the user's reply in Discord as the answer to form `id` (only after the user wrote from Discord)." },
            "id": { "type": "integer", "description": "withdraw, answer: the form." },
            "title": { "type": "string", "description": "A short heading: what is being decided." },
            "entry_id": { "type": "integer", "description": "The report queue entry the questions come from, when there is one." },
            "task_id": { "type": "integer", "description": "The task the answers are for, when there is no queue entry." },
            "questions": {
                "type": "array",
                "description": "show: the questions, at least one. Keep forms short: a few questions, 2 to 5 options each.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Short key, unique here; quoted back with the answer. For a queue entry use its decision ids." },
                        "question": { "type": "string" },
                        "options": { "type": "array", "items": { "type": "string" }, "description": "The choices; omit for a free-text answer." },
                        "recommended": { "type": "string", "description": "The option you recommend." },
                        "reason": { "type": "string", "description": "What the decision affects and why you recommend that option." },
                        "multi": { "type": "boolean", "description": "Several options may be chosen. Default false." }
                    },
                    "required": ["id", "question"]
                }
            },
            "answers": {
                "type": "array",
                "description": "answer: one entry per question of the form, what the user said in Discord.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "The question id." },
                        "selected": { "type": "array", "items": { "type": "string" }, "description": "The chosen options, exactly as the form lists them (at most one unless the question takes several)." },
                        "other": { "type": "string", "description": "The user's own words for this question, verbatim, when they wrote anything beyond picking an option, or the whole answer of a free-text question." }
                    },
                    "required": ["id"]
                }
            }
        }
    })
}

/// `ask_user`: the bot puts decisions to the user as a form (`forms.rs`), or withdraws one. Never blocks.
pub struct AskUser {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

impl AskUser {
    fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let a: AskUserArgs = parse(ASK_USER, args, &ask_user_schema())?;
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{ASK_USER} failed: {e:#}"));
        match a.action.as_deref().unwrap_or("show") {
            "show" => {
                // Answers given since the entry was taken: a new form most likely repeats one of them.
                let answered = match a.entry_id {
                    Some(e) => forms::answered_for_entry(&self.core, e).unwrap_or_default(),
                    None => Vec::new(),
                };
                let shown = forms::create(
                    &self.core,
                    self.bot_id,
                    &a.title,
                    a.entry_id,
                    a.task_id,
                    &a.questions,
                )
                .map_err(fail)?;
                let f = &shown.form;
                let ids = |v: &[String]| {
                    v.iter()
                        .map(|i| format!("`{i}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut out = match &shown.merged {
                    None => format!(
                        "Form #{} is shown to the user ({} question(s)).",
                        f.id,
                        f.questions.len()
                    ),
                    Some(m) => {
                        let mut s = format!(
                            "Appended to form #{}: queue entry #{} already had it open, so no new form was shown.",
                            f.id,
                            a.entry_id.unwrap_or_default()
                        );
                        if !m.added.is_empty() {
                            s.push_str(&format!(" Added {}.", ids(&m.added)));
                        }
                        if !m.replaced.is_empty() {
                            s.push_str(&format!(" Replaced {} (same id).", ids(&m.replaced)));
                        }
                        s.push_str(&format!(
                            " The form now has {} question(s).",
                            f.questions.len()
                        ));
                        s
                    }
                };
                out.push_str(
                    " It does not block: end your turn now; the answers arrive later as <system-input>.",
                );
                if shown.merged.is_none() && crate::discord::in_discord(&self.core, self.bot_id) {
                    out.push_str(
                        " The user is in Discord: the form is posted there with numbered questions and lettered \
                         options, and they may reply in words. When they do, see ask_user {\"action\": \"list\"} \
                         for how to record the reply.",
                    );
                }
                if !answered.is_empty() {
                    let ids: Vec<String> = answered.iter().map(|i| format!("#{i}")).collect();
                    out.push_str(&format!(
                        "\nNote: the user already answered form {} for queue entry #{}; those answers are in your \
                         thread or arrive as <system-input>. If form #{} only repeats it, withdraw it now: \
                         ask_user {{\"action\": \"withdraw\", \"id\": {}}}.",
                        ids.join(", "),
                        a.entry_id.unwrap_or_default(),
                        f.id,
                        f.id
                    ));
                }
                Ok(out)
            }
            "withdraw" => {
                let id =
                    a.id.ok_or_else(|| ToolOutput::error("withdraw needs `id` (the form)."))?;
                let f = forms::withdraw(&self.core, Some(self.bot_id), id).map_err(fail)?;
                Ok(match f.entry_id {
                    Some(e) => format!(
                        "Withdrew form #{}: the user no longer sees it. Queue entry #{e} is unchanged.",
                        f.id
                    ),
                    None => format!("Withdrew form #{}: the user no longer sees it.", f.id),
                })
            }
            "list" => {
                let open = forms::list(&self.core, Some(self.bot_id)).map_err(fail)?;
                Ok(forms::render_unanswered(&open))
            }
            "answer" => {
                let id =
                    a.id.ok_or_else(|| ToolOutput::error("answer needs `id` (the form)."))?;
                let f = forms::answer_from_discord(&self.core, self.bot_id, id, &a.answers)
                    .map_err(|e| {
                        let mut text = format!("{ASK_USER} failed: {e:#}. Nothing was recorded.");
                        match forms::get(&self.core, id) {
                            Ok(f) if f.status == "open" => text.push_str(
                                " The form stays open: when answers are missing, say in the chat which \
                                 questions are still open and ask about them; record the whole form once the \
                                 user replied.",
                            ),
                            Ok(_) => text.push_str(
                                " Tell the user the form is closed already and their reply was not recorded \
                                 as its answer.",
                            ),
                            Err(_) => {}
                        }
                        ToolOutput::error(text)
                    })?;
                Ok(format!(
                    "Recorded the user's reply as the answer to form #{}; the form is closed. Confirm it briefly in \
                     the chat and end your turn: the answers arrive as <system-input> and you act on them then.",
                    f.id
                ))
            }
            other => Err(ToolOutput::error(format!(
                "Unknown action `{other}`: use show, withdraw, list or answer."
            ))),
        }
    }
}

impl Tool for AskUser {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: ASK_USER.into(),
            description: "Puts decisions to the user as a form: one question per decision, each with options, your \
                          recommendation and the reason. Ask only for materially different tradeoffs the user must \
                          decide. Use it after you explained a report queue entry in the chat (pass `entry_id`); \
                          the chat text carries the explanation, the form carries the questions, so do not repeat \
                          the options in prose. Every question automatically gets an \"Other\" free-text field: \
                          NEVER add your own \"Other\" option. It does not block: the tool returns at once, so end \
                          your turn. The user's answers arrive later as <system-input>. One form per entry: \
                          asking again for a queue entry whose form is still open adds the questions to that form \
                          (a question with the same id replaces its earlier version), an answer withdraws the \
                          entry's other open forms, and resolving, dismissing or releasing the entry withdraws its \
                          open forms. \
                          `action: \"withdraw\"` with the form `id` closes a form you no longer need (a duplicate, \
                          a question that became moot) without touching its queue entry; use `queue` release only \
                          when the entry itself should wait for later. \
                          `action: \"list\"` shows your unanswered forms (wherever they were shown) with lettered \
                          options, as Discord shows them. `action: \"answer\"` with the form `id` and `answers` \
                          records the user's reply in Discord (where there is no form) as the form's answer; use \
                          it only for what the user wrote there, as `list` explains."
                .into(),
            parameters: ask_user_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.run(args) {
                Ok(text) => ToolOutput::text(text),
                Err(e) => e,
            }
        })
    }
}
