//! OpenAI Responses, Azure OpenAI Responses and the ChatGPT Codex backend. Always `store: false`:
//! reasoning is carried across turns as encrypted items.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, IMAGE_OMITTED, StreamError, accepts_images};
use crate::catalog::Compat;
use crate::thinking::Plan;
use crate::{Content, Context, Message, Model, StopReason, StreamOptions};

/// A Responses reasoning item stored verbatim (JSON) in a thinking block's signature.
fn reasoning_item(sig: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(sig).ok()?;
    (v.get("type")? == "reasoning").then_some(v)
}

pub(super) fn body(model: &Model, compat: &Compat, ctx: &Context, opts: &StreamOptions) -> Value {
    let codex = model.api == "openai-codex-responses";
    let images = accepts_images(model);
    let image = |mime_type: &str, data: &str| {
        if images {
            json!({"type": "input_image", "image_url": format!("data:{mime_type};base64,{data}"), "detail": "auto"})
        } else {
            json!({"type": "input_text", "text": IMAGE_OMITTED})
        }
    };
    let mut input: Vec<Value> = Vec::new();
    let history = transform_messages(&ctx.messages, model, compat);
    let mut i = 0;
    while i < history.len() {
        match &history[i] {
            Message::User { content, .. } => {
                let parts: Vec<Value> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(json!({"type": "input_text", "text": text})),
                        Content::Image { mime_type, data } => Some(image(mime_type, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    input.push(json!({"role": "user", "content": parts}));
                }
                i += 1;
            }
            Message::Assistant { content, .. } => {
                for c in content {
                    match c {
                        Content::Thinking {
                            signature: Some(sig),
                            ..
                        } => input.extend(reasoning_item(sig)),
                        Content::Text { text } if !text.is_empty() => input.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": text, "annotations": []}],
                        })),
                        Content::ToolCall {
                            id,
                            name,
                            arguments,
                        } => input.push(json!({
                            "type": "function_call",
                            "call_id": id,
                            "name": name,
                            "arguments": arguments.to_string(),
                        })),
                        _ => {}
                    }
                }
                i += 1;
            }
            Message::ToolResult { .. } => {
                let mut tool_images = Vec::new();
                while let Some(Message::ToolResult {
                    tool_call_id,
                    content,
                    ..
                }) = history.get(i)
                {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": tool_call_id,
                        "output": super::joined_text(content),
                    }));
                    tool_images.extend(content.iter().filter_map(|c| match c {
                        Content::Image { mime_type, data } => Some(image(mime_type, data)),
                        _ => None,
                    }));
                    i += 1;
                }
                if !tool_images.is_empty() {
                    let mut parts = vec![
                        json!({"type": "input_text", "text": "Images from the tool results above:"}),
                    ];
                    parts.extend(tool_images);
                    input.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }

    let plan = Plan::new(model, compat, opts);
    let mut body = Map::new();
    body.insert(
        "model".into(),
        json!(super::wire_model(model, compat, plan.as_ref())),
    );
    let instructions = ctx
        .system
        .iter()
        .map(|b| b.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !instructions.is_empty() {
        body.insert("instructions".into(), json!(instructions));
    }
    body.insert("input".into(), Value::Array(input));
    let tools: Vec<Value> = super::sorted_tools(ctx)
        .into_iter()
        .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": false}))
        .collect();
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
        body.insert("parallel_tool_calls".into(), json!(true));
    }
    body.insert("stream".into(), json!(true));
    body.insert("store".into(), json!(false));
    // The Codex backend refuses output caps and sampling parameters.
    if !compat.omit_max_tokens && !codex {
        let max = opts
            .max_tokens
            .map(u64::from)
            .unwrap_or_else(|| super::default_max_tokens(model));
        body.insert("max_output_tokens".into(), json!(max));
    }
    if let (Some(t), false) = (opts.temperature, compat.no_sampling || codex) {
        body.insert("temperature".into(), json!(t));
    }
    if model.reasoning {
        let reasoning = match &plan {
            // omp `applyResponsesCompatPolicy` with reasoning disabled: OpenRouter's switch, else the
            // lowest level or `none` without a summary (Codex keeps it), else no `reasoning` at all.
            Some(plan) if plan.is_off() => {
                match (
                    compat.reasoning_disable_mode.as_deref(),
                    plan.off_effort(compat),
                ) {
                    (Some("openrouter-enabled-false"), _) => Some(json!({"enabled": false})),
                    (_, Some(effort)) if codex => {
                        Some(json!({"effort": effort, "summary": "auto"}))
                    }
                    (_, Some(effort)) => Some(json!({"effort": effort})),
                    _ => None,
                }
            }
            // Hosts that reject the summary (xAI) get the effort alone (omp
            // `resolveReasoningSummaryOption`).
            Some(plan) if compat.no_reasoning_summary => Some(json!({"effort": plan.wire(compat)})),
            Some(plan) => Some(json!({"summary": "auto", "effort": plan.wire(compat)})),
            None if compat.no_reasoning_summary => None,
            // Models without an effort dial take no `effort`.
            None => Some(json!({"summary": "auto"})),
        };
        // GPT-5.6 Pro is the base model with `mode: pro`, at every level and with thinking off too.
        let reasoning = match (reasoning, &compat.reasoning_mode) {
            (Some(mut r), Some(mode)) => {
                r["mode"] = json!(mode);
                Some(r)
            }
            (None, Some(mode)) => Some(json!({"mode": mode})),
            (r, None) => r,
        };
        if let Some(reasoning) = reasoning {
            body.insert("reasoning".into(), reasoning);
        }
        if !compat.no_encrypted_reasoning {
            body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }
    }
    if let Some(session) = &opts.session_id {
        body.insert("prompt_cache_key".into(), json!(session));
    }
    Value::Object(body)
}

#[derive(Default)]
pub(super) struct Stream {
    /// `output_index` -> content index
    items: HashMap<u64, usize>,
    finished: bool,
}

impl Stream {
    fn block(&mut self, acc: &mut Acc, output_index: u64, make: impl FnOnce() -> Content) -> usize {
        *self
            .items
            .entry(output_index)
            .or_insert_with(|| acc.begin(make()))
    }
}

fn thinking_block() -> Content {
    Content::Thinking {
        thinking: String::new(),
        signature: None,
        redacted: false,
    }
}

impl Decoder for Stream {
    fn frame(&mut self, frame: &Frame, acc: &mut Acc) -> Result<(), StreamError> {
        let Ok(ev) = serde_json::from_str::<Value>(&frame.data) else {
            return Ok(());
        };
        let out = ev.get("output_index").and_then(Value::as_u64).unwrap_or(0);
        let delta = ev.get("delta").and_then(Value::as_str).unwrap_or_default();
        match ev["type"].as_str().unwrap_or_default() {
            "response.output_item.added" => {
                let item = &ev["item"];
                if item["type"] == "function_call" {
                    let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or_default();
                    let at = acc.tool_start(s("call_id"), s("name"));
                    self.items.insert(out, at);
                    acc.tool_delta(at, s("arguments"));
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let at = self.block(acc, out, || Content::Text {
                    text: String::new(),
                });
                acc.text_at(at, delta);
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let at = self.block(acc, out, thinking_block);
                acc.thinking_at(at, delta);
            }
            "response.reasoning_summary_part.added" => {
                if ev.get("summary_index").and_then(Value::as_u64).unwrap_or(0) > 0
                    && let Some(&at) = self.items.get(&out)
                {
                    acc.thinking_at(at, "\n\n");
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(&at) = self.items.get(&out) {
                    acc.tool_delta(at, delta);
                }
            }
            "response.output_item.done" => {
                let item = &ev["item"];
                match item["type"].as_str() {
                    Some("function_call") => {
                        if let Some(&at) = self.items.get(&out)
                            && let Some(args) = item.get("arguments").and_then(Value::as_str)
                            && let Ok(v) = serde_json::from_str::<Value>(args)
                        {
                            // `done` carries the complete arguments even when deltas were truncated.
                            acc.tool_args(at, v);
                        }
                    }
                    Some("reasoning") => {
                        let at = self.block(acc, out, thinking_block);
                        acc.signature_at(at, &item.to_string());
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                self.finished = true;
                let resp = &ev["response"];
                if resp["status"] == "incomplete" {
                    acc.stop = Some(StopReason::Length);
                }
                let u = &resp["usage"];
                let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
                let cached = n("/input_tokens_details/cached_tokens");
                acc.tokens.input = n("/input_tokens").saturating_sub(cached);
                acc.tokens.cache_read = cached;
                acc.tokens.output = n("/output_tokens");
            }
            "response.failed" | "error" => {
                let err = ev
                    .pointer("/response/error")
                    .filter(|e| !e.is_null())
                    .unwrap_or(&ev);
                let code = err.get("code").and_then(Value::as_str).unwrap_or_default();
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("response failed");
                return Err(StreamError {
                    message: if code.is_empty() {
                        message.to_string()
                    } else {
                        format!("{code}: {message}")
                    },
                    retryable: matches!(
                        code,
                        "rate_limit_exceeded" | "server_error" | "server_is_overloaded"
                    ),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, _acc: &mut Acc) -> Result<(), StreamError> {
        if self.finished {
            return Ok(());
        }
        Err(StreamError {
            message: "Responses stream ended before response.completed".into(),
            retryable: true,
        })
    }
}
