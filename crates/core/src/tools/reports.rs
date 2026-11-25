//! `report_to_user`: list open reports, create one per topic, append sections and decisions, dismiss.

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::reports::{self, ItemInput, Report, Writer};
use crate::{Core, now_ms};

pub const NAME: &str = "report_to_user";

/// Writes as the bot (`task_id` None) or as one of its sub-agent tasks.
pub struct ReportToUser {
    pub core: Arc<Core>,
    pub bot_id: i64,
    pub task_id: Option<i64>,
}

#[derive(Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    report_id: Option<i64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    items: Vec<ItemInput>,
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["list", "create", "append", "dismiss"] },
            "report_id": { "type": "integer", "description": "append, dismiss: the report." },
            "title": { "type": "string", "description": "create: short topic title." },
            "body": { "type": "string", "description": "create, append: Markdown section explaining the situation first: what happened, findings, trade-offs, what each decision affects." },
            "items": {
                "type": "array",
                "description": "create, append: decisions for the user, answered in one form. Omit when there is nothing to decide.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Short key, unique in the report, echoed with the answer." },
                        "question": { "type": "string" },
                        "context": { "type": "string", "description": "One or two lines specific to this decision." },
                        "kind": { "type": "string", "enum": ["choice", "multi_choice", "text", "yes_no"], "description": "Default choice." },
                        "options": { "type": "array", "items": { "type": "string" }, "description": "choice, multi_choice: at least two." },
                        "recommended": { "type": "string", "description": "The option you recommend." },
                        "default": { "type": "string", "description": "Prefilled answer (an option, or text)." },
                        "required": { "type": "boolean", "description": "Default true." }
                    },
                    "required": ["id", "question"]
                }
            }
        },
        "required": ["action"]
    })
}

fn ago(ms: i64) -> String {
    let min = (now_ms() - ms).max(0) / 60_000;
    match min {
        0 => "just now".into(),
        m if m < 60 => format!("{m}m ago"),
        m if m < 48 * 60 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / (24 * 60)),
    }
}

fn line(r: &Report) -> String {
    let open = r.items.iter().filter(|i| i.answer.is_none()).count();
    let mut s = format!(
        "#{} {} ({} sections, {open} open decisions, updated {})",
        r.id,
        r.title,
        r.sections.len(),
        ago(r.updated_at)
    );
    let summary = reports::summary(r);
    if !summary.is_empty() {
        s.push_str(&format!("\n  {summary}"));
    }
    s
}

impl ReportToUser {
    fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let schema = schema();
        let a: Args = parse(NAME, args, &schema)?;
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{NAME} failed: {e:#}"));
        let w = Writer {
            bot_id: self.bot_id,
            task_id: self.task_id,
        };
        let need_id = || {
            a.report_id
                .ok_or_else(|| ToolOutput::error(format!("{} needs `report_id`.", a.action)))
        };
        let done = |verb: &str, r: &Report| {
            let open = r.items.iter().filter(|i| i.answer.is_none()).count();
            if open == 0 {
                format!(
                    "{verb} report #{} \"{}\" in the user's Reports tab.",
                    r.id, r.title
                )
            } else {
                format!(
                    "{verb} report #{} \"{}\"; {open} decision(s) wait in the user's Reports tab. Answers to your \
                     items arrive later as <system-input>; do not wait: continue other work or end your turn.",
                    r.id, r.title
                )
            }
        };
        match a.action.as_str() {
            "list" => {
                let open: Vec<Report> = reports::list(&self.core, Some(self.bot_id), 0)
                    .map_err(fail)?
                    .into_iter()
                    .filter(|r| r.status == "open")
                    .collect();
                if open.is_empty() {
                    return Ok("No open reports.".into());
                }
                Ok(open.iter().map(line).collect::<Vec<_>>().join("\n"))
            }
            "create" => {
                let r =
                    reports::create(&self.core, w, &a.title, &a.body, &a.items).map_err(fail)?;
                Ok(done("Created", &r))
            }
            "append" => {
                let r =
                    reports::append(&self.core, w, need_id()?, &a.body, &a.items).map_err(fail)?;
                Ok(done("Appended to", &r))
            }
            "dismiss" => {
                let id = need_id()?;
                if self.task_id.is_some() {
                    return Err(ToolOutput::error(
                        "Only the bot itself can dismiss reports; append a note instead.",
                    ));
                }
                match reports::get(&self.core, id) {
                    Ok(r) if r.bot_id == self.bot_id => {}
                    _ => {
                        return Err(ToolOutput::error(format!(
                            "Report #{id} is not one of yours. Call {NAME} with action list for valid ids."
                        )));
                    }
                }
                reports::dismiss(&self.core, id, false).map_err(fail)?;
                Ok(format!("Report #{id} dismissed."))
            }
            other => Err(ToolOutput::error(format!(
                "Unknown action `{other}`: use list, create, append or dismiss."
            ))),
        }
    }
}

impl Tool for ReportToUser {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: NAME.into(),
            description: "Reports to the user, one per topic: Markdown sections explaining the situation, then \
                decision items the user answers in one form (choice, multi_choice, text, yes_no; mark the option you \
                recommend; the user may also answer an option item in free text, alone or beside the options). Put user-facing findings and every decision here instead of asking in prose, especially \
                several decisions at once. Before `create`, call `list`: if an open report covers a related topic, \
                `append` a section (and items) to it; otherwise create a new one. Keep the user's Reports tab short. \
                It does not block: each answer arrives later as <system-input> to the thread that asked it (a \
                finished task is reopened). `dismiss` (bot only) closes a report, e.g. after consolidating it into \
                another; its unanswered items are dropped, so re-ask them in the new report."
                .into(),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { self.run(args).map_or_else(|e| e, ToolOutput::text) })
    }
}
