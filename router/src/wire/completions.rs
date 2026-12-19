//! OpenAI Chat Completions and compatible hosts, including OpenRouter.

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, IMAGE_OMITTED, StreamError, accepts_images};
use crate::catalog::Compat;
use crate::thinking::Plan;
use crate::{Content, Context, Message, Model, StopReason, StreamOptions};

/// Bridge inserted where a host forbids a user message right after tool results.
const TOOL_RESULT_BRIDGE: &str = "I have processed the tool results.";

fn reasoning_field<'a>(model: &Model, compat: &'a Compat) -> &'a str {
    match &compat.reasoning_field {
        Some(f) => f,
        None if model.api == "openrouter" => "reasoning",
        None => "reasoning_content",
    }
}

/// OpenRouter `reasoning_details` entries are stored verbatim (JSON) in a thinking block's signature.
fn reasoning_detail(sig: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(sig).ok()?;
    v.get("type")?
        .as_str()?
        .starts_with("reasoning.")
        .then_some(v)
}

/// Whether a JSON Schema satisfies strict mode: every object closed and fully required.
fn strict_compatible(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return true;
    };
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let required: Vec<&str> = obj
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if obj.get("additionalProperties") != Some(&Value::Bool(false))
            || props.keys().any(|k| !required.contains(&k.as_str()))
            || !props.values().all(strict_compatible)
        {
            return false;
        }
    }
    obj.get("items").is_none_or(strict_compatible)
}

pub(crate) fn body(model: &Model, compat: &Compat, ctx: &Context, opts: &StreamOptions) -> Value {
    let images = accepts_images(model);
    let mut messages: Vec<Value> = Vec::new();

    let system: Vec<&str> = ctx
        .system
        .iter()
        .map(|b| b.text.as_str())
        .filter(|t| !t.is_empty())
        .collect();
    if compat.multi_system {
        messages.extend(
            system
                .iter()
                .map(|t| json!({"role": "system", "content": t})),
        );
    } else if !system.is_empty() {
        messages.push(json!({"role": "system", "content": system.join("\n\n")}));
    }

    let push_user = |messages: &mut Vec<Value>, content: Value| {
        if compat.assistant_after_tool_result
            && messages.last().is_some_and(|m| m["role"] == "tool")
        {
            messages.push(json!({"role": "assistant", "content": TOOL_RESULT_BRIDGE}));
        }
        messages.push(json!({"role": "user", "content": content}));
    };
    let image_part = |mime_type: &str, data: &str| {
        if images {
            json!({"type": "image_url", "image_url": {"url": format!("data:{mime_type};base64,{data}")}})
        } else {
            json!({"type": "text", "text": IMAGE_OMITTED})
        }
    };

    // `transform_messages` leaves only wav and mp3, the formats `input_audio` takes.
    let audio_part = |mime_type: &str, data: &str| {
        let format = if super::audio::canonical(mime_type) == "audio/mpeg" {
            "mp3"
        } else {
            "wav"
        };
        json!({"type": "input_audio", "input_audio": {"data": data, "format": format}})
    };

    let history = transform_messages(&ctx.messages, model, compat);
    let mut i = 0;
    while i < history.len() {
        match &history[i] {
            Message::User { content, .. } => {
                if content.iter().all(|c| matches!(c, Content::Text { .. })) {
                    let text = super::joined_text(content);
                    if !text.is_empty() {
                        push_user(&mut messages, json!(text));
                    }
                } else {
                    let parts: Vec<Value> = content
                        .iter()
                        .filter_map(|c| match c {
                            Content::Text { text } => Some(json!({"type": "text", "text": text})),
                            Content::Image { mime_type, data } => Some(image_part(mime_type, data)),
                            Content::Audio { mime_type, data } => Some(audio_part(mime_type, data)),
                            _ => None,
                        })
                        .collect();
                    push_user(&mut messages, Value::Array(parts));
                }
                i += 1;
            }
            Message::Assistant { content, .. } => {
                if let Some(m) = assistant(model, compat, content) {
                    messages.push(m);
                }
                i += 1;
            }
            Message::ToolResult { .. } => {
                let mut tool_images = Vec::new();
                let mut tool_audio = Vec::new();
                while let Some(Message::ToolResult {
                    tool_call_id,
                    tool_name,
                    content,
                    ..
                }) = history.get(i)
                {
                    let mut m = json!({"role": "tool", "tool_call_id": tool_call_id, "content": super::joined_text(content)});
                    if compat.tool_result_name {
                        m["name"] = json!(tool_name);
                    }
                    messages.push(m);
                    tool_images.extend(content.iter().filter_map(|c| match c {
                        Content::Image { mime_type, data } => Some(image_part(mime_type, data)),
                        _ => None,
                    }));
                    tool_audio.extend(content.iter().filter_map(|c| match c {
                        Content::Audio { mime_type, data } => Some(audio_part(mime_type, data)),
                        _ => None,
                    }));
                    i += 1;
                }
                // Tool messages only carry text; images and audio follow as a user message.
                let mut parts = Vec::new();
                if !tool_images.is_empty() {
                    parts.push(
                        json!({"type": "text", "text": "Images from the tool results above:"}),
                    );
                    parts.extend(tool_images);
                }
                if !tool_audio.is_empty() {
                    parts.push(
                        json!({"type": "text", "text": "Audio from the tool results above:"}),
                    );
                    parts.extend(tool_audio);
                }
                if !parts.is_empty() {
                    push_user(&mut messages, Value::Array(parts));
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
    body.insert("messages".into(), Value::Array(messages));
    let tools: Vec<Value> = super::sorted_tools(ctx)
        .into_iter()
        .map(|t| {
            let mut f =
                json!({"name": t.name, "description": t.description, "parameters": t.parameters});
            // Hosts without strict mode reject the field, so it is only sent where it holds.
            if compat.strict_tools && strict_compatible(&t.parameters) {
                f["strict"] = json!(true);
            }
            json!({"type": "function", "function": f})
        })
        .collect();
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    body.insert("stream".into(), json!(true));
    if !compat.no_stream_usage {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if !compat.omit_max_tokens {
        let max = opts
            .max_tokens
            .map(u64::from)
            .unwrap_or_else(|| super::default_max_tokens(model));
        let field = compat.max_tokens_field.as_deref().unwrap_or("max_tokens");
        body.insert(field.into(), json!(max));
    }
    if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
        body.insert("temperature".into(), json!(t));
    }
    // omp `applyChatCompletionsReasoningParams` for an enabled effort, per host dialect, under the
    // host's thinking-on overlay (`when_thinking`), whose extra fields go in last.
    // The Z.AI-style switch goes only where the host turns thinking off with it (omp switches on the
    // disable mode, so Moonshot's Kimi K2.7 Code takes `reasoning_effort` alone), and carries
    // `thinking.keep` where the catalog sets it (Moonshot Kimi K2.6).
    if let Some(plan) = plan.as_ref().filter(|p| p.is_off()) {
        off_fields(&mut body, compat, plan);
    } else if let Some(plan) = &plan {
        let effort = plan.wire(compat);
        let when = compat.when_thinking.as_ref();
        let format = when
            .and_then(|w| w.thinking_format.as_deref())
            .or(compat.thinking_format.as_deref());
        let zai_switch = when
            .and_then(|w| w.reasoning_disable_mode.as_deref())
            .or(compat.reasoning_disable_mode.as_deref())
            == Some("zai-thinking-disabled");
        match format {
            // omp `applyChatCompletionsCompatPolicy` returns before any reasoning field.
            _ if compat.no_reasoning_params => {}
            // Qwen 3.8+ templates steer the depth with `reasoning_effort`, read from the top level by newer
            // llama.cpp builds and from the template kwargs by older ones.
            Some("qwen") => {
                body.insert("enable_thinking".into(), json!(true));
                if compat.qwen_template_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                    body.insert(
                        "chat_template_kwargs".into(),
                        json!({"reasoning_effort": effort}),
                    );
                }
            }
            // NVIDIA NIM and vLLM read the switch from the chat template only (NIM rejects unknown fields).
            Some("qwen-chat-template") => {
                let mut kwargs = json!({"enable_thinking": true});
                if compat.qwen_template_effort {
                    kwargs["reasoning_effort"] = json!(effort);
                }
                body.insert("chat_template_kwargs".into(), kwargs);
            }
            Some("kimi") if zai_switch => {
                let mut thinking = json!({"type": "enabled", "effort": effort});
                if let Some(keep) = &compat.thinking_keep {
                    thinking["keep"] = json!(keep);
                }
                body.insert("thinking".into(), thinking);
            }
            Some("zai") if zai_switch => {
                let mut thinking = json!({"type": "enabled"});
                if let Some(keep) = &compat.thinking_keep {
                    thinking["keep"] = json!(keep);
                }
                body.insert("thinking".into(), thinking);
                if !compat.no_reasoning_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
            Some("openrouter") => {
                body.insert("reasoning".into(), json!({"effort": effort}));
            }
            _ if model.api == "openrouter" => {
                body.insert("reasoning".into(), json!({"effort": effort}));
            }
            _ if !compat.no_reasoning_effort => {
                body.insert("reasoning_effort".into(), json!(effort));
            }
            _ => {}
        }
        if let Some(extra) = when.and_then(|w| w.extra_body.as_ref()) {
            body.extend(extra.clone());
        }
    }
    if let (true, Some(session)) = (
        model.api == "openrouter" || model.provider == "openai",
        &opts.session_id,
    ) {
        body.insert("prompt_cache_key".into(), json!(session));
    }
    Value::Object(body)
}

/// omp `applyChatCompletionsCompatPolicy` with reasoning disabled by the caller: the host's off switch
/// (`compat.reasoning_disable_mode`), or the lowest level where the host has none. No mode: nothing.
fn off_fields(body: &mut Map<String, Value>, compat: &Compat, plan: &Plan) {
    if compat.no_reasoning_params {
        return;
    }
    let (key, value) = match compat.reasoning_disable_mode.as_deref() {
        Some("lowest-effort") if compat.no_reasoning_effort => return,
        Some("lowest-effort" | "none-effort") => match plan.off_effort(compat) {
            Some(effort) => ("reasoning_effort", json!(effort)),
            None => return,
        },
        Some("zai-thinking-disabled") => ("thinking", json!({"type": "disabled"})),
        Some("qwen-enable-thinking-false") => ("enable_thinking", json!(false)),
        Some("qwen-template-false") => ("chat_template_kwargs", json!({"enable_thinking": false})),
        Some("chat-template-thinking-false") => {
            ("chat_template_kwargs", json!({"thinking": false}))
        }
        Some("openrouter-enabled-false" | "cline-enabled-false") => {
            ("reasoning", json!({"enabled": false}))
        }
        Some("venice-disable-thinking") => ("venice_parameters", json!({"disable_thinking": true})),
        _ => return,
    };
    body.insert(key.into(), value);
}

fn assistant(model: &Model, compat: &Compat, content: &[Content]) -> Option<Value> {
    let mut text = Vec::new();
    let mut thinking = Vec::new();
    let mut details = Vec::new();
    let mut calls = Vec::new();
    for c in content {
        match c {
            Content::Text { text: t } => text.push(t.as_str()),
            Content::Thinking {
                signature: Some(sig),
                ..
            } if model.api == "openrouter" && reasoning_detail(sig).is_some() => {
                details.extend(reasoning_detail(sig));
            }
            Content::Thinking { thinking: t, .. } if !t.is_empty() => thinking.push(t.as_str()),
            Content::ToolCall {
                id,
                name,
                arguments,
            } => calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments.to_string()}})),
            _ => {}
        }
    }
    // Thinking-mode hosts validate that replayed turns carry the reasoning field.
    let needs_reasoning =
        compat.reasoning_all_turns || (compat.reasoning_for_tool_calls && !calls.is_empty());
    if text.is_empty() && calls.is_empty() && details.is_empty() && !needs_reasoning {
        return None;
    }
    let mut m = json!({"role": "assistant", "content": text.join("")});
    if needs_reasoning {
        let reasoning = match (thinking.is_empty(), compat.synthetic_reasoning) {
            (false, _) => thinking.join("\n"),
            (true, true) => ".".into(),
            (true, false) => String::new(),
        };
        m[reasoning_field(model, compat)] = json!(reasoning);
    }
    if !details.is_empty() {
        m["reasoning_details"] = Value::Array(details);
    }
    if !calls.is_empty() {
        m["tool_calls"] = Value::Array(calls);
    }
    Some(m)
}

#[derive(Default)]
pub(super) struct Stream {
    /// `tool_calls[].index` -> content index
    tools: std::collections::HashMap<u64, usize>,
    /// OpenRouter reasoning_details, merged back into whole blocks.
    details: Vec<Value>,
    finished: bool,
}

/// Folds a streamed reasoning_details fragment into the blocks gathered so far.
fn merge_detail(blocks: &mut Vec<Value>, detail: &Value) {
    if let Some(last) = blocks.last_mut()
        && last.get("type") == detail.get("type")
        && detail.get("index").is_some()
        && last.get("index") == detail.get("index")
        && let (Some(dst), Some(src)) = (last.as_object_mut(), detail.as_object())
    {
        for (k, v) in src {
            match (k.as_str(), dst.get_mut(k), v) {
                (
                    "text" | "summary" | "data" | "signature",
                    Some(Value::String(a)),
                    Value::String(b),
                ) => a.push_str(b),
                _ => {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
        return;
    }
    blocks.push(detail.clone());
}

impl Decoder for Stream {
    fn frame(&mut self, frame: &Frame, acc: &mut Acc) -> Result<(), StreamError> {
        if frame.data.trim() == "[DONE]" {
            self.finished = true;
            return Ok(());
        }
        let Ok(chunk) = serde_json::from_str::<Value>(&frame.data) else {
            return Ok(());
        };
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            let code = err.get("code").and_then(Value::as_u64).unwrap_or(0);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_string);
            return Err(StreamError {
                message,
                retryable: code == 429 || code >= 500,
            });
        }
        if let Some(choice) = chunk.pointer("/choices/0") {
            let delta = &choice["delta"];
            for field in ["reasoning_content", "reasoning", "reasoning_text"] {
                if let Some(t) = delta.get(field).and_then(Value::as_str) {
                    acc.thinking(t);
                    break;
                }
            }
            if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
                for d in details.iter().filter(|d| d.is_object()) {
                    merge_detail(&mut self.details, d);
                }
            }
            if let Some(t) = delta.get("content").and_then(Value::as_str) {
                acc.text(t);
            }
            for call in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let key = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                let at = match self.tools.get(&key) {
                    Some(&at) => at,
                    None => {
                        let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                        let name = call
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let at = acc.tool_start(id, name);
                        self.tools.insert(key, at);
                        at
                    }
                };
                if let Some(args) = call.pointer("/function/arguments") {
                    match args {
                        Value::String(s) => acc.tool_delta(at, s),
                        Value::Object(_) => acc.tool_args(at, args.clone()),
                        _ => {}
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finished = true;
                acc.stop = Some(match reason {
                    "length" => StopReason::Length,
                    "tool_calls" | "function_call" => StopReason::ToolUse,
                    _ => StopReason::Stop,
                });
            }
        }
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            acc.has_input_usage |= u.get("prompt_tokens").and_then(Value::as_u64).is_some();
            acc.has_output_usage |= u.get("completion_tokens").and_then(Value::as_u64).is_some();
            if let Some(cost) = u
                .get("cost")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                acc.reported_cost = Some(cost);
            }
            let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
            let prompt = n("/prompt_tokens");
            let read = n("/prompt_tokens_details/cached_tokens");
            let write = n("/prompt_tokens_details/cache_write_tokens");
            acc.tokens.input = prompt.saturating_sub(read + write);
            acc.tokens.output = n("/completion_tokens");
            acc.tokens.cache_read = read;
            acc.tokens.cache_write = write;
        }
        Ok(())
    }

    fn end(&mut self, acc: &mut Acc) -> Result<(), StreamError> {
        for d in std::mem::take(&mut self.details) {
            acc.opaque_thinking(d.to_string(), false);
        }
        if self.finished {
            return Ok(());
        }
        Err(StreamError {
            message: "Chat Completions stream ended without a finish reason".into(),
            retryable: true,
        })
    }
}
