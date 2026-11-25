//! The report queue's tools. Sub-agent tasks: `task_report` (the structured report of a turn, asked for by
//! the report step in `tasks.rs`) and `ask` (decisions needed while the work goes on). The bot: `queue`
//! (list, take, resolve, dismiss).

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::reports::{self, Body, Decision};
use crate::{Core, tasks};

pub const REPORT: &str = "task_report";
pub const ASK: &str = "ask";
pub const QUEUE: &str = "queue";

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
            "action": { "type": "string", "enum": ["list", "take", "resolve", "dismiss"] },
            "id": { "type": "integer", "description": "take: the entry (default: the oldest queued). resolve, dismiss: required." },
            "note": { "type": "string", "description": "resolve: one line on what the user decided." }
        },
        "required": ["action"]
    })
}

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
                "Unknown action `{other}`: use list, take, resolve or dismiss."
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
                          ask the user its decisions, pass the answers to the task with `task_message`, and \
                          `resolve` the entry. `dismiss` closes an entry that is moot."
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
