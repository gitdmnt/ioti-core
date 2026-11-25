//! Anthropic Messages (direct, Claude OAuth, Vertex `:streamRawPredict`).

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, IMAGE_OMITTED, StreamError, accepts_images, default_max_tokens};
use crate::catalog::Compat;
use crate::{CacheTtl, Content, Context, Effort, Message, Model, StopReason, StreamOptions};

const VERTEX_ANTHROPIC_VERSION: &str = "vertex-2023-10-16";

fn cache_control(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::Short => json!({"type": "ephemeral"}),
        CacheTtl::Long => json!({"type": "ephemeral", "ttl": "1h"}),
    }
}

fn image(mime_type: &str, data: &str) -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": mime_type, "data": data}})
}

pub(super) fn body(
    model: &Model,
    compat: &Compat,
    ctx: &Context,
    opts: &StreamOptions,
    vertex: bool,
) -> Value {
    let images = accepts_images(model);
    let mut messages: Vec<Value> = Vec::new();
    let history = transform_messages(&ctx.messages, model, compat);
    let mut i = 0;
    while i < history.len() {
        match &history[i] {
            Message::User { content, .. } => {
                let blocks: Vec<Value> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } if !text.is_empty() => {
                            Some(json!({"type": "text", "text": text}))
                        }
                        Content::Image { mime_type, data } if images => {
                            Some(image(mime_type, data))
                        }
                        Content::Image { .. } => {
                            Some(json!({"type": "text", "text": IMAGE_OMITTED}))
                        }
                        _ => None,
                    })
                    .collect();
                if !blocks.is_empty() {
                    messages.push(json!({"role": "user", "content": blocks}));
                }
                i += 1;
            }
            Message::Assistant { content, .. } => {
                let blocks: Vec<Value> = content.iter().filter_map(assistant_block).collect();
                if !blocks.is_empty() {
                    messages.push(json!({"role": "assistant", "content": blocks}));
                }
                i += 1;
            }
            Message::ToolResult { .. } => {
                // Every result of a turn goes into one user message, right after the tool_use turn.
                let mut blocks = Vec::new();
                while let Some(Message::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                }) = history.get(i)
                {
                    let text = super::joined_text(content);
                    let mut inner = Vec::new();
                    if !text.is_empty() {
                        inner.push(json!({"type": "text", "text": text}));
                    }
                    for c in content {
                        if let Content::Image { mime_type, data } = c {
                            inner.push(if images {
                                image(mime_type, data)
                            } else {
                                json!({"type": "text", "text": IMAGE_OMITTED})
                            });
                        }
                    }
                    let mut block = json!({"type": "tool_result", "tool_use_id": tool_call_id, "content": inner});
                    if *is_error {
                        block["is_error"] = json!(true);
                    }
                    blocks.push(block);
                    i += 1;
                }
                messages.push(json!({"role": "user", "content": blocks}));
            }
        }
    }
    if let (Some(ttl), Some(last)) = (opts.message_cache, messages.last_mut())
        && let Some(block) = last["content"].as_array_mut().and_then(|b| b.last_mut())
    {
        block["cache_control"] = cache_control(ttl);
    }

    let mut body = Map::new();
    if !vertex {
        body.insert(
            "model".into(),
            json!(compat.request_model_id.as_deref().unwrap_or(&model.id)),
        );
    }
    let max_tokens = opts
        .max_tokens
        .map(u64::from)
        .unwrap_or_else(|| default_max_tokens(model));
    body.insert("max_tokens".into(), json!(max_tokens));
    let system: Vec<Value> = ctx
        .system
        .iter()
        .filter(|b| !b.text.is_empty())
        .map(|b| {
            let mut block = json!({"type": "text", "text": b.text});
            if let Some(ttl) = b.cache {
                block["cache_control"] = cache_control(ttl);
            }
            block
        })
        .collect();
    if !system.is_empty() {
        body.insert("system".into(), Value::Array(system));
    }
    body.insert("messages".into(), Value::Array(messages));
    let tools: Vec<Value> = super::sorted_tools(ctx)
        .into_iter()
        .map(
            |t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}),
        )
        .collect();
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    match (model.reasoning, opts.reasoning) {
        (true, Some(effort)) if compat.anthropic_thinking.as_deref() == Some("adaptive") => {
            body.insert("thinking".into(), json!({"type": "adaptive"}));
            body.insert(
                "output_config".into(),
                json!({"effort": effort_name(effort)}),
            );
        }
        (true, Some(effort)) => {
            // The thinking budget must stay below max_tokens.
            let wanted: u64 = match effort {
                Effort::Low => 4_096,
                Effort::Medium => 10_240,
                Effort::High => 24_576,
            };
            let budget = wanted.min(max_tokens.saturating_sub(1_024)).max(1_024);
            body.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": budget}),
            );
        }
        // Sampling parameters are rejected while thinking.
        _ => {
            if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
                body.insert("temperature".into(), json!(t));
            }
        }
    }
    if vertex {
        body.insert("anthropic_version".into(), json!(VERTEX_ANTHROPIC_VERSION));
    }
    body.insert("stream".into(), json!(true));
    Value::Object(body)
}

pub(super) fn effort_name(e: Effort) -> &'static str {
    match e {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
    }
}

fn assistant_block(c: &Content) -> Option<Value> {
    Some(match c {
        Content::Thinking {
            signature: Some(sig),
            redacted: true,
            ..
        } => json!({"type": "redacted_thinking", "data": sig}),
        Content::Thinking {
            thinking,
            signature: Some(sig),
            ..
        } => json!({"type": "thinking", "thinking": thinking, "signature": sig}),
        // Unsigned thinking cannot be replayed.
        Content::Thinking { .. } => return None,
        Content::Text { text } if !text.is_empty() => json!({"type": "text", "text": text}),
        Content::Text { .. } | Content::Image { .. } => return None,
        Content::ToolCall {
            id,
            name,
            arguments,
        } => {
            let input = if arguments.is_object() {
                arguments.clone()
            } else {
                json!({})
            };
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
    })
}

/// Anthropic block index -> content index.
#[derive(Default)]
pub(super) struct Stream {
    blocks: std::collections::HashMap<u64, usize>,
    stopped: bool,
}

fn usage(acc: &mut Acc, u: &Value) {
    let n = |k: &str| u.get(k).and_then(Value::as_u64);
    let t = &mut acc.tokens;
    if let Some(v) = n("input_tokens") {
        t.input = v;
    }
    if let Some(v) = n("output_tokens") {
        t.output = v;
    }
    if let Some(v) = n("cache_read_input_tokens") {
        t.cache_read = v;
    }
    if let Some(v) = n("cache_creation_input_tokens") {
        t.cache_write = v;
    }
    if let Some(v) = u
        .pointer("/cache_creation/ephemeral_1h_input_tokens")
        .and_then(Value::as_u64)
    {
        t.cache_write_1h = v;
    }
}

impl Decoder for Stream {
    fn frame(&mut self, frame: &Frame, acc: &mut Acc) -> Result<(), StreamError> {
        let Ok(data) = serde_json::from_str::<Value>(&frame.data) else {
            return Ok(());
        };
        let index = data.get("index").and_then(Value::as_u64);
        match data["type"].as_str().unwrap_or_default() {
            "message_start" => usage(acc, &data["message"]["usage"]),
            "content_block_start" => {
                let block = &data["content_block"];
                let str_of = |k: &str| block.get(k).and_then(Value::as_str).unwrap_or_default();
                let at = match str_of("type") {
                    "text" => {
                        let at = acc.begin(Content::Text {
                            text: String::new(),
                        });
                        acc.text_at(at, str_of("text"));
                        at
                    }
                    "thinking" => {
                        let at = acc.begin(Content::Thinking {
                            thinking: String::new(),
                            signature: None,
                            redacted: false,
                        });
                        acc.thinking_at(at, str_of("thinking"));
                        acc.signature_at(at, str_of("signature"));
                        at
                    }
                    "redacted_thinking" => acc.opaque_thinking(str_of("data").to_string(), true),
                    "tool_use" => {
                        let at = acc.tool_start(str_of("id"), str_of("name"));
                        if let Some(input) = block
                            .get("input")
                            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
                        {
                            acc.tool_args(at, input.clone());
                        }
                        at
                    }
                    // Server tools and unknown blocks are not part of our content.
                    _ => return Ok(()),
                };
                if let Some(i) = index {
                    self.blocks.insert(i, at);
                }
            }
            "content_block_delta" => {
                let Some(&at) = index.and_then(|i| self.blocks.get(&i)) else {
                    return Ok(());
                };
                let delta = &data["delta"];
                let s = |k: &str| delta.get(k).and_then(Value::as_str).unwrap_or_default();
                match s("type") {
                    "text_delta" => acc.text_at(at, s("text")),
                    "thinking_delta" => acc.thinking_at(at, s("thinking")),
                    "signature_delta" => acc.signature_at(at, s("signature")),
                    "input_json_delta" => acc.tool_delta(at, s("partial_json")),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = data.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    acc.stop = Some(match reason {
                        "max_tokens" | "model_context_window_exceeded" => StopReason::Length,
                        "tool_use" => StopReason::ToolUse,
                        _ => StopReason::Stop,
                    });
                }
                usage(acc, &data["usage"]);
            }
            "message_stop" => self.stopped = true,
            "error" => {
                let kind = data
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let message = data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return Err(StreamError {
                    message: format!("{kind}: {message}"),
                    retryable: matches!(
                        kind,
                        "overloaded_error" | "rate_limit_error" | "api_error"
                    ),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, _acc: &mut Acc) -> Result<(), StreamError> {
        if self.stopped {
            return Ok(());
        }
        Err(StreamError {
            message: "Anthropic stream ended before message_stop".into(),
            retryable: true,
        })
    }
}
