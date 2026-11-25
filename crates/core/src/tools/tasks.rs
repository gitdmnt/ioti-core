//! Orchestrator task tools (task_create, task_list, task_get, task_message, task_cancel) and the
//! sub-agent's task_progress.

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::tasks::{self, Task, TaskInput};
use crate::{Core, bots, roles};

pub const NAMES: [&str; 5] = [
    "task_cancel",
    "task_create",
    "task_get",
    "task_list",
    "task_message",
];
pub const PROGRESS: &str = "task_progress";

/// One of the orchestrator tools (`name` in `NAMES`), scoped to the bot's own tasks.
pub struct Orchestrate {
    pub core: Arc<Core>,
    pub bot_id: i64,
    pub name: &'static str,
}

#[derive(Deserialize)]
struct IdArgs {
    id: i64,
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    include_finished: bool,
}

#[derive(Deserialize)]
struct MessageArgs {
    id: i64,
    text: String,
}

fn id_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "id": { "type": "integer", "description": "Task id." } },
        "required": ["id"]
    })
}

impl Orchestrate {
    fn schema(&self) -> Value {
        match self.name {
            "task_create" => json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short title shown to the user." },
                    "instruction": { "type": "string", "description": "Self-contained instruction: goal, context, constraints, what to report back." },
                    "role": { "type": "string", "description": "Model role (see the tool description); sets model and reasoning effort. Default: `default`." },
                    "model": { "type": "string", "description": "`provider/id`; overrides the role's model. Rarely needed." },
                    "project_id": { "type": "integer", "description": "Work in this project's repository. Default: your workspace." }
                },
                "required": ["title", "instruction"]
            }),
            "task_list" => json!({
                "type": "object",
                "properties": {
                    "include_finished": { "type": "boolean", "description": "Also list done/failed/cancelled tasks. Default false." }
                }
            }),
            "task_message" => json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Task id." },
                    "text": { "type": "string", "description": "Instruction for the sub-agent." }
                },
                "required": ["id", "text"]
            }),
            _ => id_schema(),
        }
    }

    fn description(&self) -> &'static str {
        match self.name {
            "task_create" => {
                "Start a sub-agent task that does the work (code, files, shell, research). Returns its id; \
                 its report arrives as <system-input> when a turn finishes. Sub-agents put user-facing findings and \
                 decisions into `report_to_user` reports themselves; then the report is a one-line pointer."
            }
            "task_list" => "List your tasks: `#id [status] title`, progress note and percent.",
            "task_get" => {
                "A task's details as JSON: status, note, percent, instruction and result (once finished)."
            }
            "task_message" => {
                "Send a follow-up instruction to a task. Interrupts its running turn; reopens a finished task."
            }
            _ => "Cancel a queued or running task.",
        }
    }

    fn own(&self, id: i64) -> Result<Task, ToolOutput> {
        match tasks::get(&self.core, id) {
            Ok(t) if t.bot_id == self.bot_id => Ok(t),
            _ => Err(ToolOutput::error(format!(
                "Task #{id} is not one of your tasks. Call task_list for valid ids."
            ))),
        }
    }

    fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{} failed: {e:#}", self.name));
        let schema = self.schema();
        match self.name {
            "task_create" => {
                let input: TaskInput = parse(self.name, args, &schema)?;
                let t = tasks::create(&self.core, self.bot_id, &input).map_err(fail)?;
                Ok(format!(
                    "Created task #{} \"{}\" ({}, role {}, model {}, effort {}). Its report arrives as <system-input>.",
                    t.id,
                    t.title,
                    t.status,
                    t.role.as_deref().unwrap_or("-"),
                    t.model,
                    t.effort.as_deref().unwrap_or("default")
                ))
            }
            "task_list" => {
                let a: ListArgs = parse(self.name, args, &schema)?;
                let all =
                    tasks::list(&self.core, Some(self.bot_id), a.include_finished).map_err(fail)?;
                if all.is_empty() {
                    return Ok("No tasks.".into());
                }
                Ok(all.iter().map(line).collect::<Vec<_>>().join("\n"))
            }
            "task_get" => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                let t = self.own(a.id)?;
                serde_json::to_string_pretty(&t).map_err(|e| fail(e.into()))
            }
            "task_message" => {
                let a: MessageArgs = parse(self.name, args, &schema)?;
                self.own(a.id)?;
                tasks::send_as(&self.core, a.id, a.text, false).map_err(fail)?;
                Ok(format!("Sent to task #{}; it runs next.", a.id))
            }
            _ => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                self.own(a.id)?;
                tasks::cancel(&self.core, a.id).map_err(fail)?;
                Ok(format!("Task #{} cancelled.", a.id))
            }
        }
    }
}

fn line(t: &Task) -> String {
    let mut s = format!("#{} [{}] {}", t.id, t.status, t.title);
    if let Some(a) = &t.activity {
        s.push_str(&format!(" (running {a})"));
    }
    if !t.note.is_empty() {
        s.push_str(&format!(" — {}", t.note));
    }
    if let Some(p) = t.percent {
        s.push_str(&format!(" ({p}%)"));
    }
    s
}

impl Tool for Orchestrate {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name.into(),
            description: match self.name {
                // The bot's roles change only when the bot is edited, so the tool block stays cacheable.
                "task_create" => format!(
                    "{} Roles (name (model, effort)): {}. Pick `smol` for simple or mechanical work, \
                     `slow` for hard reasoning or design; otherwise omit.",
                    self.description(),
                    bots::get(&self.core, self.bot_id)
                        .map(|b| roles::describe(&b.model_roles, &b.model))
                        .unwrap_or_else(|e| format!("unavailable ({e:#})"))
                ),
                _ => self.description().into(),
            },
            parameters: self.schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { self.run(args).map_or_else(|e| e, ToolOutput::text) })
    }
}

pub struct Progress {
    pub core: Arc<Core>,
    pub task_id: i64,
}

#[derive(Deserialize)]
struct ProgressArgs {
    note: String,
    percent: Option<i64>,
}

fn progress_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "note": { "type": "string", "description": "One short line: what is done, what is next." },
            "percent": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Estimated completion, when you can tell." }
        },
        "required": ["note"]
    })
}

impl Tool for Progress {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: PROGRESS.into(),
            description:
                "Report progress on your task to the user and the orchestrator (shown live).".into(),
            parameters: progress_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ProgressArgs = match parse(PROGRESS, args, &progress_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            match tasks::progress(&self.core, self.task_id, &a.note, a.percent) {
                Ok(()) => ToolOutput::text("Progress recorded."),
                Err(e) => ToolOutput::error(format!("task_progress failed: {e:#}")),
            }
        })
    }
}
