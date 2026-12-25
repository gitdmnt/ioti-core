//! Routine tools (routine_list, routine_create, routine_update, routine_delete, routine_run).
//!
//! A conversation reaches only its own routines: those queued to its thread (`routines::list_in`; in the ioti app,
//! the bot's default conversation's) and to the conversations with a channel on the same connection
//! (`Destinations`, design-multi-speaker 7.2): another's routine answers as if it did not exist, so a bot can neither
//! read nor break it. A routine of a channel's conversation is named by the channel's address (`channel`); its reply
//! goes to that channel like any of that conversation's. Deleting cannot be undone, so the result repeats the
//! deleted routine in full.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::routines::{self, Routine, RoutineInput};
use crate::thread::{self, Channel};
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
    channel: Option<String>,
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
    channel: Option<String>,
}

/// The conversations with a channel whose connection's main conversation is the tool's (`Core::connection_of`,
/// `Core::main_thread`): where its routines may go besides its own thread. A channel has one once someone wrote to
/// the bot there.
pub(super) struct Destinations(pub(super) Vec<(i64, Channel)>);

impl Destinations {
    pub(super) fn of(core: &Core, main: i64) -> Self {
        let all = core.conversations().unwrap_or_default();
        Self(
            all.into_iter()
                .filter_map(|t| {
                    let ch = thread::channel(core, t).ok()??;
                    let main_of = core.main_thread(core.connection_of(t)?).ok()?;
                    (main_of == main).then_some((t, ch))
                })
                .collect(),
        )
    }

    pub(super) fn get(&self, thread_id: i64) -> Option<&Channel> {
        self.0.iter().find(|(t, _)| *t == thread_id).map(|(_, c)| c)
    }

    /// `channel: "1/50" #general, ...` for the model to name one by, or how one comes to be; `what` is what posts
    /// (`routine`, `schedule`).
    pub(super) fn listed(&self, what: &str) -> String {
        if self.0.is_empty() {
            return "No channel has a conversation with you yet (one starts when someone writes to you there)."
                .into();
        }
        let all: Vec<String> = (self.0.iter())
            .map(|(_, c)| format!("`{}` {}", c.address, c.label))
            .collect();
        format!(
            "Channels a {what} can post in (`channel`): {}",
            all.join(", ")
        )
    }

    /// The thread of `channel`, an address of these (empty: `here`, the tool's own conversation's); `what` as
    /// in `listed`.
    pub(super) fn thread_of(
        &self,
        here: i64,
        channel: &str,
        what: &str,
    ) -> Result<i64, ToolOutput> {
        let channel = channel.trim();
        if channel.is_empty() {
            return Ok(here);
        }
        (self.0.iter())
            .find(|(_, c)| c.address == channel)
            .map(|(t, _)| *t)
            .ok_or_else(|| {
                ToolOutput::error(format!("No channel `{channel}`. {}", self.listed(what)))
            })
    }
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
                    "enabled": { "type": "boolean", "description": "Default true." },
                    "channel": { "type": "string", "description": "Post in this channel instead (its address, as routine_list shows): the prompt goes to your conversation there and your reply is posted there. Omit for this conversation." }
                },
                "required": ["cron", "prompt"]
            }),
            "routine_update" => json!({
                "type": "object",
                "properties": {
                    "id": id("Routine id."),
                    "cron": { "type": "string" },
                    "prompt": { "type": "string" },
                    "enabled": { "type": "boolean", "description": "false pauses the routine, true resumes it." },
                    "channel": { "type": "string", "description": "A channel's address to move it there; empty to move it to this conversation." }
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
                 a notification): `#id cron, enabled|paused, last run`, and the channel for one that posts in a \
                 channel, then the channels a routine can post in. With `id`: the full prompt and the last \
                 result. You cannot see other bots' routines."
            }
            "routine_create" => {
                "Create a routine: `prompt` is queued to you whenever `cron` matches (local time), here or, with \
                 `channel`, in your conversation in that channel. Occurrences missed while the app is closed are \
                 skipped. Ask the user before creating one they did not request. For a single run at one time, \
                 use schedule (action create) instead."
            }
            "routine_update" => {
                "Change a routine's cron, prompt, enabled state or channel; only the given fields change. Use \
                 `enabled: false` to pause instead of deleting."
            }
            "routine_delete" => {
                "Delete a routine for good. This cannot be undone: the result shows the deleted routine so it \
                 can be recreated. Confirm with the user first unless they asked for it; to stop one for now, \
                 pause it with routine_update."
            }
            _ => {
                "Run a routine now, in addition to its schedule. Its prompt is queued to you (in its channel's \
                 conversation for one with a channel) and the result is sent to the user as a notification."
            }
        }
    }

    /// The routine `id`, if it is this conversation's or one of its channels'.
    fn own(&self, id: i64, to: &Destinations) -> Result<Routine, ToolOutput> {
        routines::get(&self.core, id)
            .ok()
            .filter(|r| r.thread_id == self.thread_id || to.get(r.thread_id).is_some())
            .ok_or_else(|| {
                ToolOutput::error(format!(
                    "Routine #{id} does not exist. Call routine_list for your routines."
                ))
            })
    }

    /// The thread of `channel` (an address of `to`; empty: this conversation).
    fn thread_of(&self, channel: &str, to: &Destinations) -> Result<i64, ToolOutput> {
        to.thread_of(self.thread_id, channel, "routine")
    }

    async fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{} failed: {e:#}", self.name));
        let schema = self.schema();
        let to = Destinations::of(&self.core, self.thread_id);
        let line = |r: &Routine| line(r, to.get(r.thread_id));
        match self.name {
            "routine_list" => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                if let Some(id) = a.id {
                    let r = self.own(id, &to)?;
                    return Ok(details(&r, to.get(r.thread_id)));
                }
                let mut all = routines::list_in(&self.core, Some(self.thread_id)).map_err(fail)?;
                for (t, _) in &to.0 {
                    all.extend(routines::list_in(&self.core, Some(*t)).map_err(fail)?);
                }
                all.sort_by_key(|r| r.id);
                let mut out = match all.is_empty() {
                    true => "No routines. Create one with routine_create.".to_string(),
                    false => all.iter().map(line).collect::<Vec<_>>().join("\n"),
                };
                // Without a channel the list reads as before channels could have routines.
                if !to.0.is_empty() {
                    out = format!("{out}\n{}", to.listed("routine"));
                }
                Ok(out)
            }
            "routine_create" => {
                let a: CreateArgs = parse(self.name, args, &schema)?;
                let thread_id = self.thread_of(a.channel.as_deref().unwrap_or(""), &to)?;
                let r = routines::create_in(
                    &self.core,
                    thread_id,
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
                let old = self.own(a.id, &to)?;
                let thread_id = match a.channel.as_deref() {
                    Some(c) => self.thread_of(c, &to)?,
                    None => old.thread_id,
                };
                let r = routines::update_in(
                    &self.core,
                    a.id,
                    thread_id,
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
                let id =
                    a.id.ok_or_else(|| ToolOutput::error("`id` is required.".to_string()))?;
                let r = self.own(id, &to)?;
                routines::delete(&self.core, r.id).map_err(fail)?;
                Ok(format!(
                    "Deleted. It was:\n{}",
                    details(&r, to.get(r.thread_id))
                ))
            }
            _ => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                let id =
                    a.id.ok_or_else(|| ToolOutput::error("`id` is required.".to_string()))?;
                let r = self.own(id, &to)?;
                tokio::spawn(routines::fire(self.core.clone(), r.clone()));
                Ok(match to.get(r.thread_id) {
                    None => format!(
                        "Routine #{} was started; its prompt is queued to you and the result goes to the user as a notification.",
                        r.id
                    ),
                    Some(c) => format!(
                        "Routine #{} was started; its prompt is queued to your conversation in {}, which posts its reply there, and the result goes to the user as a notification.",
                        r.id, c.label
                    ),
                })
            }
        }
    }
}

/// `channel`: the channel the routine posts in (None: the tool's own conversation).
fn line(r: &Routine, channel: Option<&Channel>) -> String {
    let state = if r.enabled { "enabled" } else { "paused" };
    let last = r.last_run_at.map_or("never".to_string(), |t| {
        format!("{} min ago", (now_ms() - t).max(0) / 60_000)
    });
    let line = format!("#{} `{}` {state}, last run {last}", r.id, r.cron);
    match channel {
        None => line,
        Some(c) => format!("{line}, in `{}` {}", c.address, c.label),
    }
}

fn details(r: &Routine, channel: Option<&Channel>) -> String {
    format!(
        "{}\nprompt:\n{}\nlast result: {}",
        line(r, channel),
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
            writable: Vec::new(),
        };
        let tool = tools.iter().find(|t| t.def().name == "routine").unwrap();
        let action = name.strip_prefix("routine_").unwrap();
        let out = (tool.call(json!({"action": action, "args": args}), &cx)).await;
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

    /// The main conversation's routines may post in its channels' conversations (`channel`, an address): they list
    /// with their channel, keep it on an update without one and go back with an empty one. A channel of another
    /// connection, and a routine there, are not its.
    #[tokio::test]
    async fn a_routine_may_post_in_a_channel_of_the_connection() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let main = testutil::conversation(&core);
        let other = testutil::conversation(&core);
        let channel = |address: &str| {
            let ch = thread::Channel {
                platform: "discord".into(),
                address: address.into(),
                label: format!("#{address}"),
            };
            thread::ensure_channel(&core, &ch, &[]).unwrap()
        };
        // `testutil::Fixed`: connection `n` (before the `/`) has its main conversation on thread `n`.
        let mine = channel(&format!("{main}/50"));
        let theirs = channel(&format!("{other}/60"));
        let tools = tools(&core, main);

        let (out, err) = call(&tools, "routine_list", json!({})).await;
        assert!(!err, "{out}");
        assert_eq!(
            out,
            format!(
                "No routines. Create one with routine_create.\nChannels a routine can post in (`channel`): `{main}/50` #{main}/50"
            )
        );
        let (out, err) = call(
            &tools,
            "routine_create",
            json!({"cron": "0 8 * * *", "prompt": "greet", "channel": format!("{other}/60")}),
        )
        .await;
        assert!(
            err && out.starts_with(&format!("No channel `{other}/60`")),
            "{out}"
        );
        let (out, err) = call(
            &tools,
            "routine_create",
            json!({"cron": "0 8 * * *", "prompt": "greet", "channel": format!("{main}/50")}),
        )
        .await;
        assert!(
            !err && out.ends_with(&format!(", in `{main}/50` #{main}/50")),
            "{out}"
        );
        assert_eq!(routines::get(&core, 1).unwrap().thread_id, mine);
        let (out, _) = call(
            &tools,
            "routine_update",
            json!({"id": 1, "prompt": "hello"}),
        )
        .await;
        assert!(out.contains(&format!("`{main}/50`")), "{out}");
        assert_eq!(routines::get(&core, 1).unwrap().thread_id, mine);
        let (out, _) = call(&tools, "routine_list", json!({"id": 1})).await;
        assert!(out.contains("hello"), "{out}");
        let (out, _) = call(&tools, "routine_update", json!({"id": 1, "channel": ""})).await;
        assert_eq!(out, "Updated: #1 `0 8 * * *` enabled, last run never");
        assert_eq!(routines::get(&core, 1).unwrap().thread_id, main);

        let input = RoutineInput {
            bot_id: 0,
            cron: "0 9 * * *".into(),
            prompt: "x".into(),
            enabled: true,
        };
        let r = routines::create_in(&core, theirs, &input).unwrap();
        let (out, err) = call(&tools, "routine_delete", json!({"id": r.id})).await;
        assert!(err && out.contains("does not exist"), "{out}");
        let (out, _) = call(&tools, "routine_list", json!({})).await;
        assert!(!out.contains(&format!("#{}", r.id)), "{out}");
    }
}
