//! The tools that put things to the user (`reports.rs`, `forms.rs`). Sub-agent tasks: `task_report` (the
//! structured report of a turn, asked for by the report step in `tasks.rs`) and `report` (decisions needed
//! while the work goes on). Bots: `report` (the default: file a report or add to an open one, read the
//! reports, record a Discord reply as an answer, resolve or dismiss) and `ask_user` (the urgent exception: a
//! quick form, questions only). A report with decisions becomes a report card in the bot's chat; every form
//! waits in the form panel of the right column.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::forms::{self, Answer};
use crate::legwork::{self, Asker};
use crate::reports::{self, Author, Body, Decision};
use crate::{Core, tasks};

pub const TASK_REPORT: &str = "task_report";
/// The task's mid-turn report and the bot's report share the name: one way to ask the user anything.
pub const REPORT: &str = "report";
/// The bot's quick form (`forms::create`).
pub const ASK_USER: &str = "ask_user";

fn decisions_schema(description: &str) -> Value {
    json!({
        "type": "array",
        "description": description,
        "items": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Short key, unique here; quoted back with the answer." },
                "question": { "type": "string", "description": "For the user, in the user's language as USER.md gives it (NEVER English when USER.md names another language): understandable without knowing the work." },
                "options": { "type": "array", "items": { "type": "string" }, "description": "The choices, for the user, in their language; omit for a free-text answer. Every question gets an \"Other\" free-text field by itself: NEVER add your own." },
                "recommended": { "type": "string", "description": "The option you recommend." },
                "reason": { "type": "string", "description": "For the user, in their language: what the decision affects and why you recommend that option." },
                "multi": { "type": "boolean", "description": "Several options may be chosen. Default false." }
            },
            "required": ["id", "question"]
        }
    })
}

fn strings(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

/// The user-facing explanation every report takes.
const EXPLANATION: &str = "For the user, in the user's language as USER.md gives it (NEVER English when USER.md \
     names another language), following USER.md (Markdown): what you did or found \
     and what is to be decided, so the decisions make sense without knowing the work. The user reads it as you \
     write it, in the report card; nobody rewrites it. It MUST NOT contain any question to the user and MUST NOT \
     invite their opinion or confirmation: everything that needs the user's answer goes into `decisions`.";

/// The rule the bot's `report` and `ask_user` state.
const BOT_ONE_WAY: &str = "Anything the user must answer or act on (a choice, a confirmation, a go-ahead, a \
     merge, an opinion on samples or drafts) MUST go through `report` (by default) or `ask_user` (only when urgent): \
     NEVER ask it, or invite it, in chat prose. The only exception is free-form discussion the user started. \
     Explanations, questions, options and reasons MUST be in the user's language as USER.md gives it, NEVER \
     English when USER.md names another language. Do not ask what USER.md or ordinary judgement already \
     settles: decide it and say why.";

/// The rule every task report tool states.
const ONE_WAY: &str = "Anything the user must answer or act on (a choice, a confirmation, a go-ahead, a merge, \
     an opinion on samples or drafts) MUST be a decision in a report: NEVER ask it, or invite it, in prose \
     (the explanation, a chat reply, a final message). No decisions = no question to the user at all. The \
     explanation and the decisions MUST be in the user's language as USER.md gives it, NEVER English when \
     USER.md names another language. Do not ask what USER.md or ordinary judgement already settles: decide it \
     and say why.";

fn task_report_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "explanation": { "type": "string", "description": format!("With decisions: {EXPLANATION}") },
            "outcome": { "type": "string", "description": "What this turn did and found, in a few sentences. Say plainly what is not done." },
            "commits": strings("Commits made this turn: `<short hash> <subject>`."),
            "files": strings("Files changed (paths)."),
            "checks": strings("Checks run and their results, e.g. `cargo test --workspace: 412 passed`. Name the ones you skipped."),
            "risks": strings("Risks, unverified points, known gaps."),
            "decisions": decisions_schema("Every decision only the user can make that is still open, including ones you reported earlier and got no answer to (this report replaces your open one). Every question, choice or confirmation for the user MUST be a decision here (it becomes the answer form); NEVER ask anything in `explanation`, `outcome` or your final message instead. Not what USER.md or ordinary judgement settles: decide that yourself and say why in the outcome. Empty when there is none, and then you ask the user nothing at all."),
            "hold_merge": { "type": "boolean", "description": "Only for a task in a git worktree: true keeps the harness from integrating this turn's commits into the default branch (say why in `outcome`). Default false." },
            "learned": strings("0 to 3 short lines: steps or pitfalls a later agent doing this kind of work would want to know and could not get from reading the repository. Empty when there are none."),
            "skill_feedback": {
                "type": "array",
                "description": "One entry per skill you read with `skill` in this task: how it served you. Empty when you read none.",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "The skill's name." },
                        "verdict": { "type": "string", "enum": ["helped", "partial", "wrong", "outdated"] },
                        "note": { "type": "string", "description": "One line: what helped, or what was missing, wrong or out of date." }
                    },
                    "required": ["name", "verdict"]
                }
            },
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
            name: TASK_REPORT.into(),
            description: format!(
                "Files the structured report of your turn. Call it once, when the report step asks for it after \
                 your final message (calling it again replaces the report). Without decisions it goes to the \
                 orchestrator. With decisions the user sees your `explanation` as a report card in the chat and \
                 the decisions as its answer form, word for word, and their answers come back to you as a message \
                 (a finished task is reopened). {ONE_WAY}"
            ),
            parameters: task_report_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let body: Body = match parse(TASK_REPORT, args, &task_report_schema()) {
                Ok(b) => b,
                Err(e) => return e,
            };
            let body = match reports::validate(&body) {
                Ok(b) => b,
                Err(e) => return ToolOutput::error(format!("{TASK_REPORT} failed: {e:#}")),
            };
            if !body.decisions.is_empty()
                && let Some(refusal) = review(
                    &self.core,
                    Asker::Task(self.task_id),
                    cx,
                    &body.explanation,
                    &body.decisions,
                )
                .await
            {
                return ToolOutput::error(refusal);
            }
            match tasks::file_report(&self.core, self.task_id, body) {
                Ok(()) => ToolOutput::text(
                    "Report filed. End your turn now: reply with `Reported.` only.",
                ),
                Err(e) => ToolOutput::error(format!("{TASK_REPORT} failed: {e:#}")),
            }
        })
    }
}

#[derive(Deserialize)]
struct TaskReportArgs {
    #[serde(default)]
    explanation: String,
    decisions: Vec<Decision>,
}

fn task_mid_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "explanation": { "type": "string", "description": EXPLANATION },
            "decisions": decisions_schema("The decisions, at least one."),
        },
        "required": ["explanation", "decisions"]
    })
}

/// A task's `report`: decisions it needs while it keeps working.
pub struct TaskMidReport {
    pub core: Arc<Core>,
    pub task_id: i64,
}

impl Tool for TaskMidReport {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: REPORT.into(),
            description: format!(
                "Puts decisions to the user while you keep working. The user sees your `explanation` as a \
                 report card in the chat and the decisions as its answer form, word for word; the answer comes back \
                 later as a message to you (a finished task is reopened). A task has one open report: calling it \
                 again adds to it (a decision with the same id replaces the earlier one), and the user sees one \
                 card with all of them. It does not block: continue with what does not depend on the answer, or \
                 end your turn. Decisions that only come up at the end belong in `task_report` instead. {ONE_WAY}"
            ),
            parameters: task_mid_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: TaskReportArgs = match parse(REPORT, args, &task_mid_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let body = Body {
                explanation: a.explanation,
                decisions: a.decisions,
                ..Default::default()
            };
            if !body.decisions.is_empty()
                && let Some(refusal) = review(
                    &self.core,
                    Asker::Task(self.task_id),
                    cx,
                    &body.explanation,
                    &body.decisions,
                )
                .await
            {
                return ToolOutput::error(refusal);
            }
            match reports::submit(&self.core, Author::Task(self.task_id), "ask", &body, "") {
                Ok(e) => ToolOutput::text(format!(
                    "Shown to the user as report card #{} ({} decision(s)). Do not wait: continue other work or end your turn.",
                    e.id,
                    e.body.decisions.len()
                )),
                Err(e) => ToolOutput::error(format!("{REPORT} failed: {e:#}")),
            }
        })
    }
}

#[derive(Deserialize)]
struct BotReportArgs {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    explanation: String,
    #[serde(default)]
    decisions: Vec<Decision>,
    #[serde(default)]
    answers: Vec<Answer>,
    #[serde(default)]
    note: String,
}

fn bot_report_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["new", "list", "show", "history", "answer", "resolve", "dismiss"], "description": "new (default): file a report (with `id`: add to that open report, yours or one of your tasks'). list: the open reports, yours and your tasks', with their questions lettered as Discord shows them. show: one report in full. history: the newest closed reports. answer: record the user's reply in Discord as the answer to report `id`. resolve: close report `id` that the user settled in the chat. dismiss: close report `id` that is moot." },
            "id": { "type": "integer", "description": "new: an open report to add to, yours or one of your tasks' (omit for a new subject). show, answer, resolve, dismiss: the report." },
            "explanation": { "type": "string", "description": format!("new: {EXPLANATION}") },
            "decisions": decisions_schema("new: the decisions, at least one. Keep reports short: a few decisions, 2 to 5 options each."),
            "answers": {
                "type": "array",
                "description": "answer: one entry per question of the report, what the user said in Discord.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "The decision id." },
                        "selected": { "type": "array", "items": { "type": "string" }, "description": "The chosen options, exactly as listed (at most one unless the question takes several)." },
                        "other": { "type": "string", "description": "The user's own words for this question, verbatim, when they wrote anything beyond picking an option, or the whole answer of a free-text question." }
                    },
                    "required": ["id"]
                }
            },
            "note": { "type": "string", "description": "resolve: one line on what the user decided." }
        }
    })
}

/// Closed reports `report history` lists.
const HISTORY: usize = 20;

/// The bot's `report`.
pub struct BotReport {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

impl BotReport {
    fn own(&self, id: i64) -> Result<reports::Entry, ToolOutput> {
        reports::get(&self.core, id)
            .ok()
            .filter(|e| e.bot_id == self.bot_id)
            .ok_or_else(|| ToolOutput::error(format!("{REPORT} failed: report #{id} not found")))
    }

    fn run(&self, a: BotReportArgs) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{REPORT} failed: {e:#}"));
        let action = a.action.as_deref().unwrap_or("new");
        let need_id = || {
            a.id.ok_or_else(|| ToolOutput::error(format!("{action} needs `id` (the report).")))
        };
        match action {
            "new" => {
                let body = Body {
                    explanation: a.explanation,
                    decisions: a.decisions,
                    ..Default::default()
                };
                let author = Author::Bot {
                    bot_id: self.bot_id,
                    into: a.id,
                };
                let e = reports::submit(&self.core, author, "report", &body, "").map_err(fail)?;
                let then = match e.task_id {
                    Some(t) => format!(
                        "it stays task #{t}'s report and the harness passes all its answers to the task"
                    ),
                    None => "the answers arrive later as <system-input>".into(),
                };
                let mut out = format!(
                    "Shown to the user as report card #{} ({} decision(s)){}. It does not block: end your turn \
                     now and do not repeat the questions in the chat; {then}.",
                    e.id,
                    e.body.decisions.len(),
                    match a.id {
                        Some(old) =>
                            format!(", replacing report #{old} with everything in one card"),
                        None => String::new(),
                    }
                );
                if crate::discord::in_discord(&self.core, self.bot_id) {
                    out.push_str(
                        " The user is in Discord: the card is posted there with numbered questions and lettered \
                         options, and they may reply in words. When they do, see report {\"action\": \"list\"} for \
                         how to record the reply.",
                    );
                }
                Ok(out)
            }
            "list" => {
                let open = reports::list(&self.core, Some(self.bot_id), 0).map_err(fail)?;
                let forms = forms::list(&self.core, Some(self.bot_id)).map_err(fail)?;
                if open.is_empty() && forms.is_empty() {
                    return Ok("No report or form is open.".into());
                }
                let mut out: Vec<String> = open.iter().map(reports::line).collect();
                if out.is_empty() {
                    out.push("No report is open.".into());
                }
                out.push(String::new());
                out.push(forms::render_unanswered(&forms));
                Ok(out.join("\n"))
            }
            "show" => Ok(reports::show(&self.own(need_id()?)?)),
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
                    return Ok("No closed reports.".into());
                }
                Ok(closed.join("\n"))
            }
            "answer" => {
                let id = need_id()?;
                let e = self.own(id)?;
                let form = e.form_id.ok_or_else(|| {
                    ToolOutput::error(format!("{REPORT} failed: report #{id} has no form"))
                })?;
                let f = forms::answer_from_discord(&self.core, self.bot_id, form, &a.answers)
                    .map_err(|err| {
                        let mut text =
                            format!("{REPORT} failed: {err:#}. Nothing was recorded.");
                        match forms::get(&self.core, form) {
                            Ok(f) if f.status == "open" => text.push_str(
                                " The report stays open: when answers are missing, say in the chat which \
                                 questions are still open and ask about them; record the whole report once the \
                                 user replied.",
                            ),
                            Ok(_) => text.push_str(
                                " Tell the user the report is closed already and their reply was not recorded \
                                 as its answer.",
                            ),
                            Err(_) => {}
                        }
                        ToolOutput::error(text)
                    })?;
                Ok(match e.task_id {
                    Some(t) if e.body.decisions.iter().any(|d| d.by_bot) => format!(
                        "Recorded the user's reply as the answer to report #{id}; the harness passed the answers \
                         to task #{t} and resolved the report. Confirm it briefly in the chat and end your turn: \
                         the answers to the decisions you added arrive as <system-input> and you act on them then."
                    ),
                    Some(t) => format!(
                        "Recorded the user's reply as the answer to report #{id}; the harness passed the answers \
                         to task #{t} and resolved the report. Confirm it briefly in the chat and end your turn."
                    ),
                    None => format!(
                        "Recorded the user's reply as the answer to report #{id} (form #{}); the report is \
                         resolved. Confirm it briefly in the chat and end your turn: the answers arrive as \
                         <system-input> and you act on them then.",
                        f.id
                    ),
                })
            }
            "resolve" => {
                let e = reports::resolve(&self.core, Some(self.bot_id), need_id()?, &a.note)
                    .map_err(fail)?;
                let left = reports::queued_counts(&self.core)
                    .map_err(fail)?
                    .get(&self.bot_id)
                    .copied()
                    .unwrap_or(0);
                Ok(format!("Resolved #{}. {left} open.", e.id))
            }
            "dismiss" => {
                let e =
                    reports::dismiss(&self.core, Some(self.bot_id), need_id()?).map_err(fail)?;
                Ok(format!("Dismissed #{}.", e.id))
            }
            other => Err(ToolOutput::error(format!(
                "Unknown action `{other}`: use new, list, show, history, answer, resolve or dismiss."
            ))),
        }
    }
}

impl Tool for BotReport {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: REPORT.into(),
            description: format!(
                "Reports: the default way to put anything to the user that they must answer or act on. A report \
                 is an explanation for the user plus decisions; it goes into the user's decision queue: the \
                 explanation shows in this chat as a report card, word for word, and its answer form waits in the \
                 form panel of the right column until the user gets to it. {BOT_ONE_WAY} Your tasks' reports \
                 arrive as cards by themselves (the card is in your thread as a <harness-note>), and the harness \
                 passes their answers to the task: never re-ask them. \
                 `new` files your own report; its answers arrive later as <system-input>. One open report per \
                 subject: when a related report is still open, yours or one of your tasks', pass its `id` to add \
                 to it (a decision with the same id replaces the earlier one): the user then gets one new card \
                 with everything and the old card closes. Adding to a task's report keeps it the task's: all its \
                 answers go to the task, and the answers to the decisions you added also come back to you as \
                 <system-input>. It does not block: end your turn after filing. Every question automatically gets \
                 an \"Other\" free-text field: NEVER add your own \"Other\" option. `list` shows the open reports \
                 and every unanswered form with their questions lettered as Discord shows them; `show` reads one \
                 report in full (a task's structured report included), `history` the newest closed ones. In \
                 Discord there is no form: `answer` with the report `id` and `answers` records the user's reply \
                 there as the report's answer; use it only for what the user wrote there, as `list` explains. \
                 `resolve` closes a report the user settled in the chat instead of the form (pass a task's \
                 decision on with `task_message` first); `dismiss` closes one that is moot or that the user drops."
            ),
            parameters: bot_report_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: BotReportArgs = match parse(REPORT, args, &bot_report_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            if a.action.as_deref().unwrap_or("new") == "new"
                && !a.decisions.is_empty()
                && let Some(refusal) = review(
                    &self.core,
                    Asker::Bot(self.bot_id),
                    cx,
                    &a.explanation,
                    &a.decisions,
                )
                .await
            {
                return ToolOutput::error(refusal);
            }
            match self.run(a) {
                Ok(text) => ToolOutput::text(text),
                Err(e) => e,
            }
        })
    }
}

/// The legwork review of a request about to reach the user (`legwork.rs`): the refusal when it goes back.
async fn review(
    core: &Core,
    asker: Asker,
    cx: &ToolCx,
    head: &str,
    decisions: &[Decision],
) -> Option<String> {
    let request = legwork::render(head, decisions);
    legwork::review(core, asker, cx.thread_id, &request, &cx.cancel).await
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
    questions: Vec<Decision>,
    #[serde(default)]
    answers: Vec<Answer>,
}

fn ask_user_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["show", "list", "answer", "withdraw"], "description": "show (default): open a quick form now. list: your unanswered forms (quick forms and reports) with their questions lettered as Discord shows them, and how to record a reply. answer: record the user's reply in Discord as the answer to quick form `id`. withdraw: close quick form `id` without an answer (a duplicate, a question that became moot)." },
            "id": { "type": "integer", "description": "answer, withdraw: the quick form." },
            "title": { "type": "string", "description": "show: a short heading, in the user's language as USER.md gives it: what is being asked." },
            "questions": decisions_schema("show: the questions, at least one. Keep it short: a few questions, 2 to 5 options each."),
            "answers": {
                "type": "array",
                "description": "answer: one entry per question of the form, what the user said in Discord.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "The question id." },
                        "selected": { "type": "array", "items": { "type": "string" }, "description": "The chosen options, exactly as listed (at most one unless the question takes several)." },
                        "other": { "type": "string", "description": "The user's own words for this question, verbatim, when they wrote anything beyond picking an option, or the whole answer of a free-text question." }
                    },
                    "required": ["id"]
                }
            }
        }
    })
}

/// The bot's `ask_user`: a quick form, questions only, opened in the form panel at once (`forms::create`).
/// The exception to `report`, for what must be asked right away. Never blocks; the answers reach the bot as
/// system input.
pub struct AskUser {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

impl AskUser {
    fn run(&self, a: AskUserArgs) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{ASK_USER} failed: {e:#}"));
        let need_id = || {
            a.id.ok_or_else(|| ToolOutput::error("this action needs `id` (the quick form)."))
        };
        match a.action.as_deref().unwrap_or("show") {
            "show" => {
                let questions: Vec<forms::Question> = a
                    .questions
                    .iter()
                    .map(|d| forms::Question {
                        id: d.id.clone(),
                        question: d.question.clone(),
                        options: d.options.clone(),
                        recommended: d.recommended.clone(),
                        reason: d.reason.clone(),
                        multi: d.multi,
                    })
                    .collect();
                let f =
                    forms::create(&self.core, self.bot_id, &a.title, &questions).map_err(fail)?;
                let mut out = format!(
                    "Quick form #{} is open in the user's form panel ({} question(s)). It does not block: end \
                     your turn now and do not repeat the questions in the chat; the answers arrive later as \
                     <system-input>.",
                    f.id,
                    f.questions.len()
                );
                if crate::discord::in_discord(&self.core, self.bot_id) {
                    out.push_str(
                        " The user is in Discord: the form is posted there with numbered questions and lettered \
                         options, and they may reply in words. When they do, see ask_user {\"action\": \"list\"} \
                         for how to record the reply.",
                    );
                }
                Ok(out)
            }
            "list" => {
                let open = forms::list(&self.core, Some(self.bot_id)).map_err(fail)?;
                Ok(forms::render_unanswered(&open))
            }
            "answer" => {
                let id = need_id()?;
                let f = forms::get(&self.core, id)
                    .ok()
                    .filter(|f| f.bot_id == self.bot_id)
                    .ok_or_else(|| {
                        ToolOutput::error(format!("{ASK_USER} failed: form #{id} not found"))
                    })?;
                if let Some(e) = f.entry_id {
                    return Err(ToolOutput::error(format!(
                        "{ASK_USER} failed: form #{id} is report #{e}'s: record it with report {{\"action\": \
                         \"answer\", \"id\": {e}, ...}}."
                    )));
                }
                forms::answer_from_discord(&self.core, self.bot_id, id, &a.answers).map_err(|e| {
                    let mut text = format!("{ASK_USER} failed: {e:#}. Nothing was recorded.");
                    match forms::get(&self.core, id) {
                        Ok(f) if f.status == "open" => text.push_str(
                            " The form stays open: when answers are missing, say in the chat which questions \
                             are still open and ask about them; record the whole form once the user replied.",
                        ),
                        Ok(_) => text.push_str(
                            " Tell the user the form is closed already and their reply was not recorded as its \
                             answer.",
                        ),
                        Err(_) => {}
                    }
                    ToolOutput::error(text)
                })?;
                Ok(format!(
                    "Recorded the user's reply as the answer to quick form #{id}; the form is closed. Confirm it \
                     briefly in the chat and end your turn: the answers arrive as <system-input> and you act on \
                     them then."
                ))
            }
            "withdraw" => {
                let f = forms::withdraw(&self.core, Some(self.bot_id), need_id()?).map_err(fail)?;
                Ok(format!(
                    "Withdrew quick form #{}: the user no longer sees it.",
                    f.id
                ))
            }
            other => Err(ToolOutput::error(format!(
                "Unknown action `{other}`: use show, list, answer or withdraw."
            ))),
        }
    }
}

impl Tool for AskUser {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: ASK_USER.into(),
            description: format!(
                "Quick forms: questions only, no explanation card, opened in the user's form panel (right column) \
                 at once with a notification. The exception to `report`: use it only when a form must be opened \
                 right away (urgent: you cannot go on until the user answers, or the answer is needed now). \
                 Everything else the user must decide goes through `report`, into their decision queue. \
                 {BOT_ONE_WAY} Write the title and questions so they make sense without knowing the work. Every \
                 question automatically gets an \"Other\" free-text field: NEVER add your own \"Other\" option. \
                 It does not block: end your turn after `show`; the answers arrive later as <system-input>. \
                 `list` shows your unanswered forms with lettered options, as Discord shows them. In Discord \
                 there is no form: `answer` with the form `id` and `answers` records the user's reply there as the \
                 form's answer; use it only for what the user wrote there, as `list` explains. `withdraw` closes a \
                 quick form you no longer need."
            ),
            parameters: ask_user_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: AskUserArgs = match parse(ASK_USER, args, &ask_user_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            if a.action.as_deref().unwrap_or("show") == "show"
                && !a.questions.is_empty()
                && let Some(refusal) = review(
                    &self.core,
                    Asker::Bot(self.bot_id),
                    cx,
                    &a.title,
                    &a.questions,
                )
                .await
            {
                return ToolOutput::error(refusal);
            }
            match self.run(a) {
                Ok(text) => ToolOutput::text(text),
                Err(e) => e,
            }
        })
    }
}
