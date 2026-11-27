//! Letters between bots: `bot_list` shows the user's bots, `bot_message` puts a letter into another bot's
//! conversation as system input (a header line `Letter from bot #id name:` and the text; the transcript
//! shows it as a letter from that bot) and returns at once. The receiver answers with `bot_message` too.
//!
//! Loop cap: a letter counts one more than the letters that started the sender's turn (`bots::turn_chain`;
//! a user message in that turn's batch starts over at 0). A letter past `letter_chain_max` is not delivered
//! and the sender is told.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::bots::{self, Bot};

pub const LIST: &str = "bot_list";
pub const MESSAGE: &str = "bot_message";
/// Setting: letters between bots in a row without a user message in between.
pub const MAX_KEY: &str = "letter_chain_max";
pub const DEFAULT_MAX: u32 = 10;
/// Role lines in `bot_list` are cut to this many characters.
const ROLE_CHARS: usize = 120;

pub struct BotList {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

impl Tool for BotList {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: LIST.into(),
            description: "List the user's bots you can write to with `bot_message`: `#id name, title — role`."
                .into(),
            parameters: json!({ "type": "object", "properties": {} }),
        }
    }

    fn call<'a>(&'a self, _args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match bots::list(&self.core) {
                Ok(all) => ToolOutput::text(
                    all.iter()
                        .map(|b| line(b, b.id == self.bot_id))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                Err(e) => ToolOutput::error(format!("{LIST} failed: {e:#}")),
            }
        })
    }
}

fn line(b: &Bot, me: bool) -> String {
    let mut s = format!("#{} {}", b.id, b.name);
    if !b.title.is_empty() {
        s.push_str(&format!(", {}", b.title));
    }
    if me {
        s.push_str(" (you)");
    }
    let role = b.role_prompt.trim().lines().next().unwrap_or("");
    if !role.is_empty() {
        let cut: String = role.chars().take(ROLE_CHARS).collect();
        let more = if cut.len() < role.len() { "…" } else { "" };
        s.push_str(&format!(" — {cut}{more}"));
    }
    s
}

pub struct BotMessage {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct MessageArgs {
    to: Value,
    text: String,
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "to": { "type": ["integer", "string"], "description": "The bot's id or name (see `bot_list`)." },
            "text": { "type": "string", "description": "The letter: self-contained, it is all the other bot sees of this conversation." }
        },
        "required": ["to", "text"]
    })
}

impl Tool for BotMessage {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: MESSAGE.into(),
            description: "Write a letter to another of the user's bots. It goes into that bot's conversation \
                 (the user can read it there) and starts its turn; you do not wait for an answer. A reply, \
                 if any, arrives later as a letter to you. Answer a letter only when it needs an answer."
                .into(),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: MessageArgs = match parse(MESSAGE, args, &schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            send(&self.core, self.bot_id, &a.to, &a.text).unwrap_or_else(|e| e)
        })
    }
}

/// Delivers a letter from `from` to the bot `to` names (id or name), unless the chain is at its cap.
fn send(core: &Arc<Core>, from: i64, to: &Value, text: &str) -> Result<ToolOutput, ToolOutput> {
    let err = |s: String| ToolOutput::error(format!("{MESSAGE}: {s}"));
    if text.trim().is_empty() {
        return Err(err("the letter is empty.".into()));
    }
    let sender = bots::get(core, from).map_err(|e| err(format!("{e:#}")))?;
    let target = find(core, to).map_err(err)?;
    if target.id == from {
        return Err(err("you cannot write to yourself.".into()));
    }
    let max = core
        .db
        .setting::<u32>(MAX_KEY)
        .ok()
        .flatten()
        .unwrap_or(DEFAULT_MAX);
    let chain = bots::turn_chain(core, from) + 1;
    if chain > max {
        return Err(err(format!(
            "not delivered. Bots have written {max} letters in a row without a message from the user, \
             the limit for one chain. Do not write again in this chain; tell the user what is left open."
        )));
    }
    let letter = format!(
        "Letter from bot #{} {}:\n{}",
        sender.id,
        sender.name,
        text.trim()
    );
    bots::enqueue_letter(core, target.id, letter, chain).map_err(|e| err(format!("{e:#}")))?;
    Ok(ToolOutput::text(format!(
        "Delivered to #{} {} (letter {chain} of at most {max} in a row without the user).",
        target.id, target.name
    )))
}

fn find(core: &Core, to: &Value) -> Result<Bot, String> {
    let all = bots::list(core).map_err(|e| format!("{e:#}"))?;
    let key = match to {
        Value::String(s) => s.trim().trim_start_matches('#').to_string(),
        v => v.to_string(),
    };
    let found = key
        .parse::<i64>()
        .ok()
        .and_then(|id| all.iter().find(|b| b.id == id))
        .or_else(|| all.iter().find(|b| b.name == key))
        .or_else(|| all.iter().find(|b| b.name.eq_ignore_ascii_case(&key)));
    found
        .cloned()
        .ok_or_else(|| format!("no bot is {to}. Call {LIST} for the bots and their ids."))
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::bots::BotInput;
    use crate::thread;

    const NOOP: &str = "NOOP";

    fn bot(core: &Arc<Core>, name: &str) -> Bot {
        bots::create(
            core,
            &BotInput {
                name: name.into(),
                model: "test/m".into(),
                title: "helper".into(),
                role_prompt: "Keeps the calendar.\nMore lines.".into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn texts(core: &Core, b: &Bot) -> Vec<String> {
        thread::load_live(core, b.thread_id)
            .unwrap()
            .1
            .iter()
            .map(thread::visible_text)
            .collect()
    }

    fn sent(out: &Result<ToolOutput, ToolOutput>) -> bool {
        matches!(out, Ok(o) if !o.is_error)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn letter_lands_in_the_receivers_conversation_and_starts_its_turn() {
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let (ann, bob) = (bot(&core, "Ann"), bot(&core, "Bob"));
        let listed = line(&ann, true);
        assert_eq!(
            listed,
            format!("#{} Ann, helper (you) — Keeps the calendar.", ann.id)
        );

        let out = send(&core, ann.id, &json!("bob"), "  Lunch at noon?  ");
        assert!(sent(&out), "{:?}", out.err().map(|o| o.content));
        eventually(|| texts(&core, &bob).len() == 2).await;
        let t = texts(&core, &bob);
        assert_eq!(
            t[0],
            format!(
                "<system-input>\nLetter from bot #{} Ann:\nLunch at noon?\n</system-input>",
                ann.id
            )
        );
        assert_eq!(t[1], NOOP);
        assert!(
            texts(&core, &ann).is_empty(),
            "the sender's conversation gets nothing"
        );

        assert!(!sent(&send(&core, ann.id, &json!(ann.id), "me")));
        assert!(!sent(&send(&core, ann.id, &json!(999), "nobody")));
        assert!(!sent(&send(&core, ann.id, &json!(bob.id), "  ")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chain_stops_at_the_cap_and_a_user_message_starts_it_over() {
        let (core, _llm, _dir) =
            testutil::core((0..40).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        core.db.set_setting(MAX_KEY, &2).unwrap();
        let (ann, bob) = (bot(&core, "Ann"), bot(&core, "Bob"));

        // Ann starts outside any letter chain: letter 1. Bob's turn continues it: letter 2.
        assert!(sent(&send(&core, ann.id, &json!(bob.id), "one")));
        eventually(|| texts(&core, &bob).len() == 2).await;
        assert_eq!(bots::turn_chain(&core, bob.id), 1);
        assert!(sent(&send(&core, bob.id, &json!(ann.id), "two")));
        eventually(|| texts(&core, &ann).len() == 2).await;
        assert_eq!(bots::turn_chain(&core, ann.id), 2);
        // Letter 3 is past the cap: not delivered, and the sender is told.
        let out = send(&core, ann.id, &json!(bob.id), "three");
        let msg = out
            .as_ref()
            .err()
            .map(|o| format!("{:?}", o.content))
            .unwrap();
        assert!(msg.contains("not delivered"), "{msg}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(texts(&core, &bob).len(), 2);

        // The user writes to Ann: her next letter starts a new chain.
        bots::send_user_message(&core, ann.id, "ask Bob again".into()).unwrap();
        eventually(|| texts(&core, &ann).len() == 4).await;
        assert_eq!(bots::turn_chain(&core, ann.id), 0);
        assert!(sent(&send(&core, ann.id, &json!(bob.id), "three again")));
        eventually(|| texts(&core, &bob).len() == 4).await;
        assert_eq!(bots::turn_chain(&core, bob.id), 1);
    }
}
