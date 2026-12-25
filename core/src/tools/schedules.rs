//! Schedule tools (schedule_create, schedule_list, schedule_cancel; the actions of the `schedule` group).
//!
//! A conversation reaches the same schedules as its routines (`routines::Destinations`): those queued to its thread
//! and to the conversations with a channel on the same connection; another's answers as if it did not exist. Every
//! time is shown in local time with its offset, next to the current time, since a bot may not know the date.

use std::sync::Arc;

use chrono::Local;
use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use super::routines::Destinations;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::schedules::{self, Schedule, span, stamp, stamp_ms};
use crate::thread::Channel;
use crate::{Core, now_ms};

pub const NAMES: [&str; 3] = ["schedule_create", "schedule_list", "schedule_cancel"];

/// One of the schedule tools (`name` in `NAMES`) over the schedules of the conversation on `thread_id`.
pub struct Schedules {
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
    prompt: String,
    after: Option<String>,
    at: Option<String>,
    channel: Option<String>,
}

impl Schedules {
    fn schema(&self) -> Value {
        let id = |d: &str| json!({ "type": "integer", "description": d });
        match self.name {
            "schedule_create" => json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "The message queued to you at that time. Write it so it makes sense with no other context." },
                    "after": { "type": "string", "description": "How long from now: number-unit pairs with s, m, h or d, like `90s`, `15m`, `2h30m` or `1d`. Give this or `at`." },
                    "at": { "type": "string", "description": "When: `YYYY-MM-DD HH:MM` or `YYYY-MM-DD HH:MM:SS` in local time, or RFC 3339 with an offset (`2026-05-01T09:00:00+09:00`). Give this or `after`." },
                    "channel": { "type": "string", "description": "Post in this channel instead (its address, as the list action shows): the prompt goes to your conversation there and your reply is posted there. Omit for this conversation." }
                },
                "required": ["prompt"]
            }),
            "schedule_list" => json!({
                "type": "object",
                "properties": { "id": id("One schedule's details. Omit to list all of yours.") }
            }),
            _ => json!({
                "type": "object",
                "properties": { "id": id("Schedule id.") },
                "required": ["id"]
            }),
        }
    }

    fn description(&self) -> &'static str {
        match self.name {
            "schedule_create" => {
                "Wake yourself once later: `prompt` is queued to you at one time (`after` a duration from now, or \
                 `at` a date and time), here or, with `channel`, in your conversation in that channel. Use it \
                 instead of waiting inside a tool (such as `sleep` in bash) when you need to check back later: end \
                 your turn, and the prompt starts a new one. It runs once and then goes away by itself; for a \
                 repeating schedule use routine (action create). If the app was not running at that time, it runs \
                 as soon as the app starts again and the prompt says how late it is. Write the prompt so it makes \
                 sense with no other context."
            }
            "schedule_list" => {
                "List your schedules that have not run yet (one-time prompts queued to you later, from the create \
                 action): the current local time, then `#id time (in ...)` with the start of the prompt and the \
                 channel for one that posts in a channel, then the channels a schedule can post in. With `id`: the \
                 full prompt. A schedule goes away once it has run; its prompt and your reply stay in the \
                 conversation. You cannot see other bots' schedules."
            }
            _ => {
                "Cancel a schedule that has not run yet. The result shows it in full, so it can be created again."
            }
        }
    }

    /// The schedule `id`, if it is this conversation's or one of its channels'.
    fn own(&self, id: i64, to: &Destinations) -> Result<Schedule, ToolOutput> {
        schedules::get(&self.core, id)
            .ok()
            .filter(|s| s.thread_id == self.thread_id || to.get(s.thread_id).is_some())
            .ok_or_else(|| {
                ToolOutput::error(format!(
                    "Schedule #{id} does not exist. Call schedule (action list) for your schedules."
                ))
            })
    }

    async fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{} failed: {e:#}", self.name));
        let schema = self.schema();
        let to = Destinations::of(&self.core, self.thread_id);
        match self.name {
            "schedule_create" => {
                let a: CreateArgs = parse(self.name, args, &schema)?;
                let now = Local::now();
                let at = schedules::when(a.after.as_deref(), a.at.as_deref(), now)
                    .map_err(|e| ToolOutput::error(e.to_string()))?;
                if a.prompt.trim().is_empty() {
                    return Err(ToolOutput::error("`prompt` is empty.".to_string()));
                }
                let thread_id = to.thread_of(
                    self.thread_id,
                    a.channel.as_deref().unwrap_or(""),
                    "schedule",
                )?;
                let s =
                    schedules::create_in(&self.core, thread_id, at.timestamp_millis(), &a.prompt)
                        .map_err(fail)?;
                let channel = to.get(s.thread_id).map_or(String::new(), |c| {
                    format!(", in `{}` {}", c.address, c.label)
                });
                Ok(format!(
                    "Created: #{} {} (in {}){channel}. Now {}.",
                    s.id,
                    stamp_ms(s.run_at),
                    span(s.run_at - now.timestamp_millis()),
                    stamp(now)
                ))
            }
            "schedule_list" => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                if let Some(id) = a.id {
                    let s = self.own(id, &to)?;
                    return Ok(details(&s, to.get(s.thread_id), now_ms()));
                }
                let mut all = schedules::list_in(&self.core, Some(self.thread_id)).map_err(fail)?;
                for (t, _) in &to.0 {
                    all.extend(schedules::list_in(&self.core, Some(*t)).map_err(fail)?);
                }
                all.sort_by_key(|s| (s.run_at, s.id));
                let now = Local::now();
                let mut out = vec![format!("Now {}.", stamp(now))];
                match all.is_empty() {
                    true => out.push(
                        "No schedules. Create one with schedule (action create).".to_string(),
                    ),
                    false => out.extend(
                        (all.iter()).map(|s| line(s, to.get(s.thread_id), now.timestamp_millis())),
                    ),
                }
                if !to.0.is_empty() {
                    out.push(to.listed("schedule"));
                }
                Ok(out.join("\n"))
            }
            _ => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                let id =
                    a.id.ok_or_else(|| ToolOutput::error("`id` is required.".to_string()))?;
                let s = self.own(id, &to)?;
                if s.fired_at.is_some() {
                    return Err(ToolOutput::error(format!(
                        "Schedule #{id} has already fired; its prompt is queued to the conversation and cannot be taken back."
                    )));
                }
                schedules::cancel(&self.core, id).map_err(fail)?;
                Ok(format!(
                    "Cancelled. It was:\n{}",
                    details(&s, to.get(s.thread_id), now_ms())
                ))
            }
        }
    }
}

/// `#id time (in ...): prompt's first line` at `now` (ms); `channel`: the channel it posts in (None: the tool's
/// own conversation).
fn line(s: &Schedule, channel: Option<&Channel>, now: i64) -> String {
    let state = match s.fired_at {
        Some(_) => ", fired, waiting for the conversation to take it".to_string(),
        None => format!(" (in {})", span(s.run_at - now)),
    };
    let first = s.prompt.trim().lines().next().unwrap_or_default();
    let head = match first.chars().count() > 80 {
        true => format!("{}…", first.chars().take(80).collect::<String>()),
        false => first.to_string(),
    };
    let line = format!("#{} {}{state}: {head}", s.id, stamp_ms(s.run_at));
    match channel {
        None => line,
        Some(c) => format!("{line}, in `{}` {}", c.address, c.label),
    }
}

fn details(s: &Schedule, channel: Option<&Channel>, now: i64) -> String {
    format!(
        "{}\ncreated: {}\nprompt:\n{}",
        line(s, channel, now),
        stamp_ms(s.created_at),
        s.prompt
    )
}

impl Tool for Schedules {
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
    use crate::thread;

    async fn call(tools: &[Arc<dyn Tool>], action: &str, args: Value) -> (String, bool) {
        let cx = ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        };
        let tool = tools.iter().find(|t| t.def().name == "schedule").unwrap();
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

    /// The tools of the conversation on `t`.
    fn tools(core: &Arc<Core>, t: i64) -> Vec<Arc<dyn Tool>> {
        let turn = crate::turns::turn_of(t, None);
        core.tools.for_turn(core, &turn, &Default::default())
    }

    fn fired(core: &Core, id: i64) {
        core.db
            .with(|c| {
                c.execute("UPDATE schedules SET fired_at = 1 WHERE id = ?1", [id])?;
                Ok(())
            })
            .unwrap();
    }

    #[tokio::test]
    async fn crud_is_limited_to_the_conversations_own_schedules() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let (a, b) = (testutil::conversation(&core), testutil::conversation(&core));
        let mine = tools(&core, a);
        let theirs = tools(&core, b);

        let (out, err) = call(&mine, "list", json!({})).await;
        assert!(!err && out.starts_with("Now "), "{out}");
        assert!(
            out.ends_with("\nNo schedules. Create one with schedule (action create)."),
            "{out}"
        );
        for (args, want) in [
            (
                json!({"prompt": "x"}),
                "Give exactly one of `after` and `at`.",
            ),
            (
                json!({"prompt": "x", "after": "1.5h"}),
                "`after` must be like",
            ),
            (
                json!({"prompt": "x", "at": "2000-01-01 09:00"}),
                "`at` is in the past. Now ",
            ),
            (json!({"prompt": " ", "after": "15m"}), "`prompt` is empty."),
            (
                json!({"prompt": "x", "after": "15m", "channel": "9/9"}),
                "No channel `9/9`.",
            ),
        ] {
            let (out, err) = call(&mine, "create", args).await;
            assert!(err && out.starts_with(want), "{out}");
        }
        assert!(schedules::list_in(&core, None).unwrap().is_empty());
        let (out, err) = call(
            &mine,
            "create",
            json!({"after": "15m", "prompt": "check the CI of PR #34\nthen report"}),
        )
        .await;
        assert!(
            !err && out.starts_with("Created: #1 ") && out.contains(" (in 15 min). Now "),
            "{out}"
        );

        // The other conversation sees and touches nothing of it.
        let (out, _) = call(&theirs, "list", json!({})).await;
        assert!(out.contains("No schedules"), "{out}");
        for action in ["list", "cancel"] {
            let (out, err) = call(&theirs, action, json!({"id": 1})).await;
            assert!(
                err && out
                    == "Schedule #1 does not exist. Call schedule (action list) for your schedules.",
                "{action}: {out}"
            );
        }
        assert!(schedules::get(&core, 1).is_ok());

        let (out, _) = call(&mine, "list", json!({})).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(
            lines[1].starts_with("#1 ") && lines[1].ends_with(": check the CI of PR #34"),
            "{out}"
        );
        let (out, _) = call(&mine, "list", json!({"id": 1})).await;
        assert!(
            out.contains("\ncreated: ")
                && out.ends_with("prompt:\ncheck the CI of PR #34\nthen report"),
            "{out}"
        );

        let (out, err) = call(&mine, "cancel", json!({"id": 1})).await;
        assert!(
            !err && out.starts_with("Cancelled. It was:\n#1 ") && out.contains("then report"),
            "{out}"
        );
        assert!(schedules::list_in(&core, None).unwrap().is_empty());
        let (_, err) = call(&mine, "cancel", json!({})).await;
        assert!(err);

        // A fired one lists as waiting for the conversation and cannot be cancelled.
        let (_, err) = call(&mine, "create", json!({"after": "1h", "prompt": "later"})).await;
        assert!(!err);
        let id = schedules::list_in(&core, None).unwrap()[0].id;
        fired(&core, id);
        let (out, _) = call(&mine, "list", json!({})).await;
        assert!(
            out.contains(", fired, waiting for the conversation to take it: later"),
            "{out}"
        );
        let (out, err) = call(&mine, "cancel", json!({"id": id})).await;
        assert!(err && out.contains("has already fired"), "{out}");
        assert!(schedules::get(&core, id).is_ok());
    }

    /// The main conversation's schedules may post in its channels' conversations (`channel`, an address); a
    /// channel of another connection, and a schedule there, are not its.
    #[tokio::test]
    async fn a_schedule_may_post_in_a_channel_of_the_connection() {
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

        let (out, _) = call(&tools, "list", json!({})).await;
        assert!(
            out.ends_with(&format!(
                "\nNo schedules. Create one with schedule (action create).\nChannels a schedule can post in (`channel`): `{main}/50` #{main}/50"
            )),
            "{out}"
        );
        let (out, err) = call(
            &tools,
            "create",
            json!({"after": "1h", "prompt": "greet", "channel": format!("{other}/60")}),
        )
        .await;
        assert!(
            err && out.starts_with(&format!("No channel `{other}/60`. Channels a schedule")),
            "{out}"
        );
        let (out, err) = call(
            &tools,
            "create",
            json!({"after": "1h", "prompt": "greet", "channel": format!("{main}/50")}),
        )
        .await;
        assert!(!err, "{out}");
        assert!(
            out.contains(&format!("(in 1 h), in `{main}/50` #{main}/50. Now ")),
            "{out}"
        );
        assert_eq!(schedules::get(&core, 1).unwrap().thread_id, mine);
        let (out, _) = call(&tools, "list", json!({})).await;
        assert!(
            out.contains(&format!(": greet, in `{main}/50` #{main}/50")),
            "{out}"
        );

        // A schedule of another connection's channel is not this conversation's.
        schedules::create_in(&core, theirs, now_ms() + 60_000, "theirs").unwrap();
        let (out, err) = call(&tools, "cancel", json!({"id": 2})).await;
        assert!(err && out.contains("does not exist"), "{out}");
        let (out, err) = call(&tools, "cancel", json!({"id": 1})).await;
        assert!(!err && out.contains("greet"), "{out}");
    }
}
