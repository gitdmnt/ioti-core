use std::sync::Arc;

use ioti_core::i18n::{self, Lang};
use ioti_core::{Core, CoreEvent, platform, thread};
use ioti_router::{Content, Event, Message, StopReason};

use crate::{NAME, live, send_text, split};

pub(super) fn start(core: &Arc<Core>) {
    let mut events = core.events.subscribe();
    let weak = Arc::downgrade(core);
    core.spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(ioti_core::events::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            };
            let CoreEvent::Stream {
                thread_id,
                event:
                    Event::Done {
                        message:
                            Message::Assistant {
                                content,
                                stop_reason,
                                ..
                            },
                        ..
                    },
            } = event
            else {
                continue;
            };
            if matches!(stop_reason, StopReason::Error | StopReason::Aborted) {
                continue;
            }
            let Some(core) = weak.upgrade() else { break };
            let Some(bot_id) = core.connection_of(thread_id) else {
                continue;
            };
            let address = match thread::channel(&core, thread_id) {
                Ok(Some(channel)) if channel.platform == NAME => Some(platform::Address {
                    channel: channel.address,
                    reply_to: None,
                }),
                Ok(None) if core.main_thread(bot_id).ok() == Some(thread_id) => {
                    platform::main_address(&core, bot_id)
                        .and_then(|(name, address)| (name == NAME).then_some(address))
                }
                _ => None,
            };
            let (Some(address), Some(live)) = (address, live(&core, bot_id)) else {
                continue;
            };
            let Ok(channel) = crate::channel_of(&address) else {
                continue;
            };
            let lang = i18n::lang(&core);
            for text in calls(lang, content) {
                if let Err(e) = send_text(&live, channel, &text, lang).await {
                    tracing::warn!("discord tool history: {e:#}");
                }
            }
        }
    });
}

fn calls(lang: Lang, content: Vec<Content>) -> Vec<String> {
    content
        .into_iter()
        .filter_map(|item| match item {
            Content::ToolCall {
                name, arguments, ..
            } => Some(format_call(lang, &name, &arguments.to_string())),
            _ => None,
        })
        .collect()
}

fn format_call(lang: Lang, name: &str, args: &str) -> String {
    let (head, tail) = match lang {
        Lang::Ja => (format!("> -# ツール {name} を使ったよ (引数: "), ")"),
        Lang::En => (format!("> -# Used tool {name} (arguments: "), ")"),
    };
    // Keep even an unusually long tool name within Discord's limit.
    let head: String = head.chars().take(split::LIMIT - 2).collect();
    let room = split::LIMIT - head.chars().count() - tail.len();
    let truncated = args.chars().count() > room;
    let args: String = args
        .chars()
        .take(room.saturating_sub(usize::from(truncated)))
        .collect();
    format!("{head}{args}{}{tail}", if truncated { "…" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_compact_arguments_in_both_languages() {
        let args = serde_json::json!({"query": "猫"}).to_string();
        assert_eq!(
            format_call(Lang::Ja, "search", &args),
            "> -# ツール search を使ったよ (引数: {\"query\":\"猫\"})"
        );
        assert_eq!(
            format_call(Lang::En, "search", &args),
            "> -# Used tool search (arguments: {\"query\":\"猫\"})"
        );
    }

    #[test]
    fn truncates_unicode_to_discord_limit() {
        let text = format_call(Lang::Ja, "search", &"猫".repeat(4000));
        assert_eq!(text.chars().count(), split::LIMIT);
        assert!(text.ends_with("…)"));
    }

    #[test]
    fn preserves_tool_order() {
        let content = vec![
            Content::ToolCall {
                id: "1".into(),
                name: "first".into(),
                arguments: serde_json::json!({"n": 1}),
            },
            Content::Text {
                text: "ignored".into(),
            },
            Content::ToolCall {
                id: "2".into(),
                name: "second".into(),
                arguments: serde_json::json!({"n": 2}),
            },
        ];
        let lines = calls(Lang::Ja, content);
        assert_eq!(
            lines,
            [
                "> -# ツール first を使ったよ (引数: {\"n\":1})",
                "> -# ツール second を使ったよ (引数: {\"n\":2})"
            ]
        );
    }
}
