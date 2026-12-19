//! Cross-provider history transform (port of pi-ai `transform-messages.ts` essentials).

use std::collections::{HashMap, HashSet};

use crate::catalog::Compat;
use crate::{Content, Message, Model, StopReason};

fn uses_completions_ids(api: &str) -> bool {
    matches!(api, "openai-completions" | "openrouter" | "ollama-chat")
}

/// Tool-call ids every target accepts: `[A-Za-z0-9_-]`, 64 chars (40 for Chat Completions hosts).
fn max_tool_id_len(api: &str) -> usize {
    if uses_completions_ids(api) { 40 } else { 64 }
}

/// Original tool-call id -> id the target accepts; stable and collision-free across one history.
struct IdMap {
    max: usize,
    /// Mistral: exactly 9 alphanumeric characters.
    mistral: bool,
    map: HashMap<String, String>,
    used: HashSet<String>,
}

impl IdMap {
    fn valid(&self, id: &str) -> bool {
        if self.mistral {
            return id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric());
        }
        !id.is_empty()
            && id.len() <= self.max
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    fn sanitize(&self, id: &str) -> String {
        if self.mistral {
            let mut out: String = id
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(9)
                .collect();
            out.push_str(&"ABCDEFGHI"[out.len()..]);
            return out;
        }
        let mut out: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        out.truncate(self.max);
        if out.is_empty() { "call".into() } else { out }
    }

    fn map(&mut self, id: &str) -> String {
        if let Some(mapped) = self.map.get(id) {
            return mapped.clone();
        }
        let mut new = if self.valid(id) {
            id.to_string()
        } else {
            self.sanitize(id)
        };
        let mut n = 1;
        while self.used.contains(&new) {
            let suffix = if self.mistral {
                n.to_string()
            } else {
                format!("_{n}")
            };
            let mut base = self.sanitize(id);
            base.truncate(if self.mistral { 9 } else { self.max } - suffix.len());
            new = format!("{base}{suffix}");
            n += 1;
        }
        self.used.insert(new.clone());
        self.map.insert(id.to_string(), new.clone());
        new
    }
}

/// Makes a history replayable on `target` (port of pi-ai `transform-messages.ts` essentials):
/// - drops thinking produced by another provider/api (and the possibly half-signed last block of failed turns),
/// - rewrites tool-call ids the target rejects, consistently in calls and results,
/// - synthesizes an error result for every tool call left without one, drops results without a call,
/// - drops assistant messages left empty,
/// - replaces audio the target does not take with `AUDIO_OMITTED`.
pub(crate) fn transform_messages(
    messages: &[Message],
    target: &Model,
    compat: &Compat,
) -> Vec<Message> {
    let mut ids = IdMap {
        max: max_tool_id_len(&target.api),
        mistral: compat.mistral_tool_ids,
        map: HashMap::new(),
        used: HashSet::new(),
    };

    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    // Calls of the latest assistant message still waiting for a result: (id, name).
    let mut pending: Vec<(String, String)> = Vec::new();
    let flush = |pending: &mut Vec<(String, String)>, out: &mut Vec<Message>, timestamp: i64| {
        for (id, name) in pending.drain(..) {
            out.push(Message::ToolResult {
                tool_call_id: id,
                tool_name: name,
                content: vec![Content::Text {
                    text: "No result provided".into(),
                }],
                is_error: true,
                timestamp,
            });
        }
    };

    for msg in messages {
        match msg {
            Message::User { timestamp, .. } => {
                flush(&mut pending, &mut out, *timestamp);
                out.push(msg.clone());
            }
            Message::Assistant {
                content,
                provider,
                api,
                stop_reason,
                timestamp,
                ..
            } => {
                flush(&mut pending, &mut out, *timestamp);
                let same_origin = *provider == target.provider && *api == target.api;
                let failed = matches!(stop_reason, StopReason::Error | StopReason::Aborted);
                let last = content.len().saturating_sub(1);
                let mut kept = Vec::with_capacity(content.len());
                for (i, block) in content.iter().enumerate() {
                    match block {
                        Content::Thinking { .. } if !same_origin || (failed && i == last) => {}
                        Content::Text { text } if text.is_empty() => {}
                        Content::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let id = ids.map(id);
                            pending.push((id.clone(), name.clone()));
                            kept.push(Content::ToolCall {
                                id,
                                name: name.clone(),
                                arguments: arguments.clone(),
                            });
                        }
                        other => kept.push(other.clone()),
                    }
                }
                if kept.is_empty() {
                    continue;
                }
                let mut msg = msg.clone();
                if let Message::Assistant { content, .. } = &mut msg {
                    *content = kept;
                }
                out.push(msg);
            }
            Message::ToolResult { tool_call_id, .. } => {
                let Some(id) = ids.map.get(tool_call_id).cloned() else {
                    continue;
                };
                let Some(pos) = pending.iter().position(|(p, _)| *p == id) else {
                    continue;
                };
                pending.remove(pos);
                let mut msg = msg.clone();
                if let Message::ToolResult { tool_call_id, .. } = &mut msg {
                    *tool_call_id = id;
                }
                out.push(msg);
            }
        }
    }
    let timestamp = out.last().map(message_timestamp).unwrap_or_default();
    flush(&mut pending, &mut out, timestamp);
    for msg in &mut out {
        super::audio::omit_audio(msg, |mime| super::audio::accepts_audio(target, mime));
    }
    out
}

fn message_timestamp(m: &Message) -> i64 {
    match m {
        Message::User { timestamp, .. }
        | Message::Assistant { timestamp, .. }
        | Message::ToolResult { timestamp, .. } => *timestamp,
    }
}
