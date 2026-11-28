//! Ollama native chat API (`/api/chat`, newline-delimited JSON), as served by ollama.com.

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, IMAGE_OMITTED, StreamError, accepts_images};
use crate::catalog::Compat;
use crate::thinking::{Plan, wire_model_id};
use crate::{Content, Context, Message, Model, StopReason, StreamOptions};

pub(super) fn body(model: &Model, compat: &Compat, ctx: &Context, opts: &StreamOptions) -> Value {
    let images_ok = accepts_images(model);
    let mut messages: Vec<Value> = ctx
        .system
        .iter()
        .filter(|b| !b.text.is_empty())
        .map(|b| json!({"role": "system", "content": b.text}))
        .collect();
    // Text plus base64 images, or a placeholder when the model takes no images.
    let user = |role: &str, content: &[Content]| {
        let mut text = super::joined_text(content);
        let images: Vec<&str> = content
            .iter()
            .filter_map(|c| match c {
                Content::Image { data, .. } => Some(data.as_str()),
                _ => None,
            })
            .collect();
        if !images.is_empty() && !images_ok {
            text = format!("{text}\n{IMAGE_OMITTED}");
        }
        let mut m = json!({"role": role, "content": text});
        if !images.is_empty() && images_ok {
            m["images"] = json!(images);
        }
        m
    };
    for msg in transform_messages(&ctx.messages, model, compat) {
        match &msg {
            Message::User { content, .. } => messages.push(user("user", content)),
            Message::Assistant { content, .. } => {
                let mut thinking = String::new();
                let mut calls = Vec::new();
                for c in content {
                    match c {
                        Content::Thinking { thinking: t, .. } => thinking.push_str(t),
                        Content::ToolCall {
                            name, arguments, ..
                        } => {
                            calls.push(json!({"function": {"name": name, "arguments": arguments}}))
                        }
                        _ => {}
                    }
                }
                let mut m = json!({"role": "assistant", "content": super::joined_text(content)});
                if !thinking.is_empty() {
                    m["thinking"] = json!(thinking);
                }
                if !calls.is_empty() {
                    m["tool_calls"] = Value::Array(calls);
                }
                messages.push(m);
            }
            Message::ToolResult {
                tool_name, content, ..
            } => {
                let mut m = user("tool", content);
                m["tool_name"] = json!(tool_name);
                messages.push(m);
            }
        }
    }

    let plan = Plan::new(model, compat, opts);
    let mut body = Map::new();
    body.insert(
        "model".into(),
        json!(wire_model_id(model, compat, plan.as_ref())),
    );
    body.insert("messages".into(), Value::Array(messages));
    let tools: Vec<Value> = super::sorted_tools(ctx)
        .into_iter()
        .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}))
        .collect();
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    body.insert("stream".into(), json!(true));
    if model.reasoning {
        let think = match &plan {
            Some(plan) if plan.is_off() => json!(false),
            Some(plan) => think_level(model, plan),
            // No effort: thinking off. An effort on a model without a dial: just on.
            None => json!(opts.reasoning.is_some()),
        };
        body.insert("think".into(), think);
    }
    let mut options = Map::new();
    if !compat.omit_max_tokens
        && let Some(max) = opts.max_tokens
    {
        options.insert("num_predict".into(), json!(max));
    }
    if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
        options.insert("temperature".into(), json!(t));
    }
    if !options.is_empty() {
        body.insert("options".into(), Value::Object(options));
    }
    Value::Object(body)
}

#[derive(Default)]
pub(super) struct Stream {
    done: bool,
    generated_ids: u32,
}

impl Decoder for Stream {
    fn frame(&mut self, frame: &Frame, acc: &mut Acc) -> Result<(), StreamError> {
        let Ok(line) = serde_json::from_str::<Value>(&frame.data) else {
            return Ok(());
        };
        if let Some(err) = line.get("error").and_then(Value::as_str) {
            return Err(StreamError::fatal(format!("Ollama error: {err}")));
        }
        let msg = &line["message"];
        let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or_default();
        acc.thinking(s("thinking"));
        acc.text(s("content"));
        for call in msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = match call.get("id").and_then(Value::as_str) {
                Some(id) if !id.is_empty() => id.to_string(),
                _ => {
                    self.generated_ids += 1;
                    format!("call_{}_{}", super::now_ms(), self.generated_ids)
                }
            };
            let at = acc.tool_start(&id, name);
            let args = call
                .pointer("/function/arguments")
                .filter(|a| !a.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            acc.tool_args(at, args);
        }
        if line.get("done").and_then(Value::as_bool) == Some(true) {
            self.done = true;
            if line.get("done_reason").and_then(Value::as_str) == Some("length") {
                acc.stop = Some(StopReason::Length);
            }
            acc.has_input_usage |= line
                .get("prompt_eval_count")
                .and_then(Value::as_u64)
                .is_some();
            acc.has_output_usage |= line.get("eval_count").and_then(Value::as_u64).is_some();
            let n = |k: &str| line.get(k).and_then(Value::as_u64).unwrap_or(0);
            let cached = n("prompt_eval_cached_count").min(n("prompt_eval_count"));
            acc.tokens.input = n("prompt_eval_count") - cached;
            acc.tokens.cache_read = cached;
            acc.tokens.output = n("eval_count");
        }
        Ok(())
    }

    fn end(&mut self, _acc: &mut Acc) -> Result<(), StreamError> {
        if self.done {
            return Ok(());
        }
        Err(StreamError {
            message: "Ollama stream ended before done".into(),
            retryable: true,
        })
    }
}

/// omp `mapReasoning` (ollama.ts): Ollama's `think` takes low, medium, high or max. Ollama Cloud rows
/// map the level through the catalog first.
fn think_level(model: &Model, plan: &Plan) -> Value {
    let mapped = match model.provider.as_str() {
        "ollama-cloud" => plan
            .thinking
            .effort_map
            .get(&plan.effort)
            .map_or(plan.effort.as_str(), String::as_str),
        _ => plan.effort.as_str(),
    };
    match mapped {
        "minimal" | "low" => json!("low"),
        "medium" => json!("medium"),
        "high" | "xhigh" => json!("high"),
        "max" => json!("max"),
        _ => json!(true),
    }
}
