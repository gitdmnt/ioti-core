//! Routine tools (routine_list, routine_create, routine_update, routine_delete, routine_run).
//!
//! A conversation reaches only its own routines (`routines::list_in`, those queued to its thread: in the ioti app, the
//! bot's default conversation's): another's routine answers as if it did not exist, so a bot can neither read nor
//! break it. Deleting cannot be undone, so the result repeats the deleted routine in full.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::routines::{self, Routine, RoutineInput};
use crate::{Core, now_ms};

pub const NAMES: [&str; 5] = [
    "routine_create",
    "routine_delete",
    "routine_list",
    "routine_run",
    "routine_update",
];

/// One of the routine tools (`name` in `NAMES`) over the routines of the conversation on `thread_id`.
pub struct Routines {
    pub core: Arc<Core>,
    pub thread_id: i64,
    pub name: &'static str,
}

#[derive(Deserialize)]
struct IdArgs {
    id: Option<i64>,
}

#[derive(Deserialize)]
struct CreateArgs {
    cron: String,
    prompt: String,
    #[serde(default = "yes")]
    enabled: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct UpdateArgs {
    id: i64,
    cron: Option<String>,
    prompt: Option<String>,
    enabled: Option<bool>,
}

impl Routines {
    fn schema(&self) -> Value {
        let id = |d: &str| json!({ "type": "integer", "description": d });
        match self.name {
            "routine_list" => json!({
                "type": "object",
                "properties": { "id": id("One routine's details. Omit to list all of yours.") }
            }),
            "routine_create" => json!({
                "type": "object",
                "properties": {
                    "cron": { "type": "string", "description": "5 fields `min hour day-of-month month day-of-week`, or 6/7 fields with leading seconds. Local time. Example: `0 9 * * 1-5`." },
                    "prompt": { "type": "string", "description": "The message queued to you each time the routine runs. Write it so it makes sense with no other context." },
                    "enabled": { "type": "boolean", "description": "Default true." }
                },
                "required": ["cron", "prompt"]
            }),
            "routine_update" => json!({
                "type": "object",
                "properties": {
                    "id": id("Routine id."),
                    "cron": { "type": "string" },
                    "prompt": { "type": "string" },
                    "enabled": { "type": "boolean", "description": "false pauses the routine, true resumes it." }
                },
                "required": ["id"]
            }),
            _ => json!({
                "type": "object",
                "properties": { "id": id("Routine id.") },
                "required": ["id"]
            }),
        }
    }

    fn description(&self) -> &'static str {
        match self.name {
            "routine_list" => {
                "List your routines (prompts queued to you on a cron schedule; each result is sent to the user as \
                 a notification): `#id cron, enabled|paused, last run`. With `id`: the full prompt and the last \
                 result. You cannot see other bots' routines."
            }
            "routine_create" => {
                "Create a routine: `prompt` is queued to you whenever `cron` matches (local time). Occurrences \
                 missed while the app is closed are skipped. Ask the user before creating one they did not request."
            }
            "routine_update" => {
                "Change a routine's cron, prompt or enabled state; only the given fields change. Use \
                 `enabled: false` to pause instead of deleting."
            }
            "routine_delete" => {
                "Delete a routine for good. This cannot be undone: the result shows the deleted routine so it \
                 can be recreated. Confirm with the user first unless they asked for it; to stop one for now, \
                 pause it with routine_update."
            }
            _ => {
                "Run a routine now, in addition to its schedule. Its prompt is queued to you and the result is \
                 sent to the user as a notification."
            }
        }
    }

    /// The routine `id`, if it is this bot's.
    fn own(&self, id: i64) -> Result<Routine, ToolOutput> {
        routines::get(&self.core, id)
            .ok()
            .filter(|r| r.thread_id == self.thread_id)
            .ok_or_else(|| {
                ToolOutput::error(format!(
                    "Routine #{id} does not exist. Call routine_list for your routines."
                ))
            })
    }

    async fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{} failed: {e:#}", self.name));
        let schema = self.schema();
        match self.name {
            "routine_list" => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                if let Some(id) = a.id {
                    return Ok(details(&self.own(id)?));
                }
                let all = routines::list_in(&self.core, Some(self.thread_id)).map_err(fail)?;
                if all.is_empty() {
                    return Ok("No routines. Create one with routine_create.".into());
                }
                let lines: Vec<String> = all.iter().map(line).collect();
                Ok(lines.join("\n"))
            }
            "routine_create" => {
                let a: CreateArgs = parse(self.name, args, &schema)?;
                let r = routines::create_in(
                    &self.core,
                    self.thread_id,
                    &RoutineInput {
                        bot_id: 0,
                        cron: a.cron,
                        prompt: a.prompt,
                        enabled: a.enabled,
                    },
                )
                .map_err(fail)?;
                Ok(format!("Created: {}", line(&r)))
            }
            "routine_update" => {
                let a: UpdateArgs = parse(self.name, args, &schema)?;
                let old = self.own(a.id)?;
                let r = routines::update_in(
                    &self.core,
                    a.id,
                    self.thread_id,
                    &RoutineInput {
                        bot_id: 0,
                        cron: a.cron.unwrap_or(old.cron),
                        prompt: a.prompt.unwrap_or(old.prompt),
                        enabled: a.enabled.unwrap_or(old.enabled),
                    },
                )
                .map_err(fail)?;
                Ok(format!("Updated: {}", line(&r)))
            }
            "routine_delete" => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                let r = self
                    .own(a.id.ok_or_else(|| ToolOutput::error("`id` is required.".to_string()))?)?;
                routines::delete(&self.core, r.id).map_err(fail)?;
                Ok(format!("Deleted. It was:\n{}", details(&r)))
            }
            _ => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                let r = self
                    .own(a.id.ok_or_else(|| ToolOutput::error("`id` is required.".to_string()))?)?;
                tokio::spawn(routines::fire(self.core.clone(), r.clone()));
                Ok(format!(
                    "Routine #{} was started; its prompt is queued to you and the result goes to the user as a notification.",
                    r.id
                ))
            }
        }
    }
}

fn line(r: &Routine) -> String {
    let state = if r.enabled { "enabled" } else { "paused" };
    let last = r.last_run_at.map_or("never".to_string(), |t| {
        format!("{} min ago", (now_ms() - t).max(0) / 60_000)
    });
    format!("#{} `{}` {state}, last run {last}", r.id, r.cron)
}

fn details(r: &Routine) -> String {
    format!(
        "{}\nprompt:\n{}\nlast result: {}",
        line(r),
        r.prompt,
        r.last_result.as_deref().unwrap_or("none")
    )
}

impl Tool for Routines {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name.into(),
            description: self.description().into(),
            parameters: self.schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { self.run(args).await.map_or_else(|e| e, ToolOutput::text) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil;

    async fn call(tools: &[Arc<dyn Tool>], name: &str, args: Value) -> (String, bool) {
        let cx = ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
        };
        let tool = tools.iter().find(|t| t.def().name == name).unwrap();
        let out = tool.call(args, &cx).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                ioti_router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        (text, out.is_error)
    }

    /// The routine tools of the conversation on `t`.
    fn tools(core: &Arc<Core>, t: i64) -> Vec<Arc<dyn Tool>> {
        let turn = crate::turns::turn_of(t, None);
        core.tools.for_turn(core, &turn, &Default::default())
    }

    #[tokio::test]
    async fn crud_is_limited_to_the_conversations_own_routines() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let (a, b) = (testutil::conversation(&core), testutil::conversation(&core));
        let mine = tools(&core, a);
        let theirs = tools(&core, b);

        let (out, err) = call(&mine, "routine_list", json!({})).await;
        assert!(!err && out.starts_with("No routines"), "{out}");
        let (out, err) = call(
            &mine,
            "routine_create",
            json!({"cron": "nope", "prompt": "x"}),
        )
        .await;
        assert!(err && out.contains("invalid cron"), "{out}");
        let (out, err) = call(
            &mine,
            "routine_create",
            json!({"cron": "0 9 * * 1-5", "prompt": "morning news"}),
        )
        .await;
        assert!(!err && out.contains("#1 `0 9 * * 1-5` enabled"), "{out}");

        // The other conversation sees and touches nothing of it.
        let (out, _) = call(&theirs, "routine_list", json!({})).await;
        assert!(out.starts_with("No routines"), "{out}");
        for name in [
            "routine_update",
            "routine_delete",
            "routine_run",
            "routine_list",
        ] {
            let (out, err) = call(&theirs, name, json!({"id": 1, "enabled": false})).await;
            assert!(err && out.contains("does not exist"), "{name}: {out}");
        }
        assert!(routines::get(&core, 1).unwrap().enabled);

        let (out, err) = call(&mine, "routine_update", json!({"id": 1, "enabled": false})).await;
        assert!(!err && out.contains("paused"), "{out}");
        let r = routines::get(&core, 1).unwrap();
        assert_eq!(
            (r.cron.as_str(), r.prompt.as_str()),
            ("0 9 * * 1-5", "morning news")
        );
        let (out, _) = call(&mine, "routine_list", json!({"id": 1})).await;
        assert!(out.contains("morning news"), "{out}");

        let (out, err) = call(&mine, "routine_delete", json!({"id": 1})).await;
        assert!(!err && out.contains("morning news"), "{out}");
        assert!(routines::list_in(&core, None).unwrap().is_empty());
        let (_, err) = call(&mine, "routine_delete", json!({})).await;
        assert!(err);
    }
}
