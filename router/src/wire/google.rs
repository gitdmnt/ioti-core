//! Gemini API (`google-generative-ai`) and Vertex AI Gemini (`google-vertex`).

#[cfg(test)]
#[path = "google_tests.rs"]
mod tests;

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, StreamError};
use crate::catalog::Compat;
use crate::thinking::{self, Plan, ThinkingMode};
use crate::{Content, Context, Message, Model, StopReason, StreamOptions};

const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

pub(super) fn body(model: &Model, compat: &Compat, ctx: &Context, opts: &StreamOptions) -> Value {
    let shaped = Context {
        system: Vec::new(),
        messages: transform_messages(&ctx.messages, model, compat),
        tools: Vec::new(),
    };
    let mut body = Map::new();
    body.insert(
        "contents".into(),
        Value::Array(convert_messages(model, &shaped)),
    );
    let system: Vec<Value> = ctx
        .system
        .iter()
        .filter(|b| !b.text.is_empty())
        .map(|b| json!({"text": b.text}))
        .collect();
    if !system.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system}));
    }
    let decls: Vec<Value> = super::sorted_tools(ctx)
        .into_iter()
        .map(|t| json!({"name": t.name, "description": t.description, "parametersJsonSchema": t.parameters}))
        .collect();
    if !decls.is_empty() {
        body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }

    let mut config = Map::new();
    let base_max = opts
        .max_tokens
        .map(u64::from)
        .unwrap_or_else(|| super::default_max_tokens(model));
    let (max, thinking) = match Plan::new(model, compat, opts) {
        Some(plan) if plan.is_off() => (base_max, thinking::google_off(&plan.thinking, true)),
        Some(plan) => thinking_config(model, &plan, base_max),
        None => (base_max, None),
    };
    if !compat.omit_max_tokens {
        config.insert("maxOutputTokens".into(), json!(max));
    }
    if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
        config.insert("temperature".into(), json!(t));
    }
    if let Some(thinking) = thinking {
        config.insert("thinkingConfig".into(), thinking);
    }
    if !config.is_empty() {
        body.insert("generationConfig".into(), Value::Object(config));
    }
    Value::Object(body)
}

/// omp `mapOptionsForApi` (google-generative-ai, google-vertex): `maxOutputTokens` (Gemini counts thinking
/// against it, so the thinking headroom goes on top) and `thinkingConfig`. Level models send
/// `thinkingLevel`; budget models the catalog's budget for the level, else -1 (dynamic).
fn thinking_config(model: &Model, plan: &Plan, base_max: u64) -> (u64, Option<Value>) {
    let headroom = |budget: Option<i64>| match budget {
        Some(b) if b > 0 => b as u64,
        _ => thinking::google_budget(plan.effort),
    };
    if plan.thinking.mode == ThinkingMode::GoogleLevel {
        let max = thinking::with_headroom(base_max, model, headroom(plan.catalog_budget()));
        let config = json!({"includeThoughts": true, "thinkingLevel": plan.google_level()});
        return (max, Some(config));
    }
    let requested = plan.catalog_budget().unwrap_or(-1);
    let max = thinking::with_headroom(base_max, model, headroom(Some(requested)));
    let mut budget = requested;
    // Not enough room for thinking and an answer: shrink the budget, or think not at all.
    if requested > 0 && max <= requested as u64 {
        budget = max as i64 - thinking::MIN_OUTPUT_TOKENS as i64;
        if budget <= 0 {
            return (base_max, thinking::google_off(&plan.thinking, true));
        }
    }
    let config = json!({"includeThoughts": true, "thinkingBudget": budget});
    (max, Some(config))
}

#[derive(Default)]
pub(super) struct Stream {
    finished: bool,
    generated_ids: u32,
}

impl Stream {
    fn part(&mut self, part: &Value, acc: &mut Acc) {
        let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
        let sig = part
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(fc) = part.get("functionCall") {
            let name = fc.get("name").and_then(Value::as_str).unwrap_or_default();
            let id = match fc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                Some(id) => id.to_string(),
                None => {
                    self.generated_ids += 1;
                    let base = if name.is_empty() { "tool" } else { name };
                    format!("{base}_{}_{}", super::now_ms(), self.generated_ids)
                }
            };
            // A signed call is stored with a signature-only thinking block right before it
            // (the layout `convert_messages` replays).
            if let Some(s) = sig {
                acc.opaque_thinking(s.to_string(), false);
            }
            let at = acc.tool_start(&id, name);
            let args = fc
                .get("args")
                .filter(|a| !a.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            acc.tool_args(at, args);
        } else if part.get("thought").and_then(Value::as_bool) == Some(true) {
            acc.thinking(text);
            if let Some(s) = sig {
                match acc.content.last() {
                    Some(crate::Content::Thinking {
                        signature: None, ..
                    }) if !text.is_empty() => {
                        let at = acc.content.len() - 1;
                        acc.signature_at(at, s);
                    }
                    _ => {
                        acc.opaque_thinking(s.to_string(), false);
                    }
                }
            }
        } else {
            acc.text(text);
        }
    }
}

impl Decoder for Stream {
    fn frame(&mut self, frame: &Frame, acc: &mut Acc) -> Result<(), StreamError> {
        let Ok(chunk) = serde_json::from_str::<Value>(&frame.data) else {
            return Ok(());
        };
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            let code = err.get("code").and_then(Value::as_u64).unwrap_or(0);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(StreamError {
                message: format!("Gemini stream error: {message}"),
                retryable: code == 429 || code >= 500,
            });
        }
        let candidate = chunk.pointer("/candidates/0");
        if candidate.is_none()
            && let Some(reason) = chunk
                .pointer("/promptFeedback/blockReason")
                .and_then(Value::as_str)
        {
            return Err(StreamError::fatal(format!(
                "Request blocked by Google ({reason})"
            )));
        }
        for part in candidate
            .and_then(|c| c.pointer("/content/parts"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.part(part, acc);
        }
        if let Some(reason) = candidate
            .and_then(|c| c.get("finishReason"))
            .and_then(Value::as_str)
        {
            self.finished = true;
            acc.stop = Some(match reason {
                "STOP" => StopReason::Stop,
                "MAX_TOKENS" => StopReason::Length,
                other => {
                    return Err(StreamError::fatal(format!(
                        "Generation failed with finish reason: {other}"
                    )));
                }
            });
        }
        if let Some(u) = chunk.get("usageMetadata") {
            acc.has_input_usage |= u.get("promptTokenCount").and_then(Value::as_u64).is_some();
            acc.has_output_usage |= u
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .is_some();
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            let prompt = n("promptTokenCount");
            let cached = n("cachedContentTokenCount").min(prompt);
            acc.tokens.input = prompt - cached;
            acc.tokens.cache_read = cached;
            acc.tokens.output = n("candidatesTokenCount") + n("thoughtsTokenCount");
        }
        Ok(())
    }

    fn end(&mut self, _acc: &mut Acc) -> Result<(), StreamError> {
        if self.finished {
            return Ok(());
        }
        Err(StreamError {
            message: "Gemini stream ended without a finish reason".into(),
            retryable: true,
        })
    }
}

fn is_claude(model: &Model) -> bool {
    model.id.contains("claude")
}

/// Gemini major version from ids like `gemini-3.1-pro-preview`.
fn gemini_major(model: &Model) -> Option<u32> {
    let rest = model.id.strip_prefix("gemini-")?;
    rest.split(['.', '-']).next()?.parse().ok()
}

fn valid_signature(sig: &str) -> bool {
    !sig.is_empty()
        && sig.len().is_multiple_of(4)
        && sig
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
}

fn image_part(mime_type: &str, data: &str) -> Value {
    json!({ "inlineData": { "mimeType": mime_type, "data": data } })
}

/// Gemini names M4A `audio/m4a` (https://ai.google.dev/gemini-api/docs/audio#supported-formats).
fn audio_part(mime_type: &str, data: &str) -> Value {
    let mime_type = match super::audio::canonical(mime_type) {
        "audio/mp4" => "audio/m4a",
        other => other,
    };
    image_part(mime_type, data)
}

/// Our messages -> Gemini `contents`.
fn convert_messages(model: &Model, ctx: &Context) -> Vec<Value> {
    let supports_images = model.input.iter().any(|i| i == "image");
    let claude = is_claude(model);
    let multimodal_responses = claude || gemini_major(model).is_some_and(|v| v >= 3);
    let skip_sig_first_call = gemini_major(model).is_some_and(|v| v >= 3);
    let mut contents: Vec<Value> = Vec::new();
    let mut call_names: Vec<(String, String)> = Vec::new();
    let mut pending_images: Vec<Value> = Vec::new();

    for msg in &ctx.messages {
        if !matches!(msg, Message::ToolResult { .. }) && !pending_images.is_empty() {
            contents.push(json!({ "role": "user", "parts": std::mem::take(&mut pending_images) }));
        }
        match msg {
            Message::User { content, .. } => {
                let mut parts = Vec::new();
                let mut omitted = false;
                for c in content {
                    match c {
                        Content::Text { text } if !text.trim().is_empty() => {
                            parts.push(json!({ "text": text }))
                        }
                        Content::Image { mime_type, data } if supports_images => {
                            parts.push(image_part(mime_type, data))
                        }
                        Content::Image { .. } => omitted = true,
                        // `transform_messages` left only audio the model takes.
                        Content::Audio { mime_type, data } => {
                            parts.push(audio_part(mime_type, data))
                        }
                        _ => {}
                    }
                }
                if omitted {
                    parts.push(json!({ "text": "(image omitted: model does not support images)" }));
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
            }
            Message::Assistant {
                content,
                provider,
                model: msg_model,
                ..
            } => {
                let same = *provider == model.provider && *msg_model == model.id;
                let mut parts = Vec::new();
                let mut first_call = true;
                let mut call_sig: Option<&str> = None;
                for (i, c) in content.iter().enumerate() {
                    match c {
                        Content::Text { text } if !text.trim().is_empty() => {
                            parts.push(json!({ "text": text }))
                        }
                        Content::Thinking {
                            thinking,
                            signature,
                            ..
                        } if same => {
                            let sig = signature.as_deref().filter(|s| valid_signature(s));
                            let next_is_call =
                                matches!(content.get(i + 1), Some(Content::ToolCall { .. }));
                            if thinking.is_empty() && next_is_call {
                                call_sig = sig;
                                continue;
                            }
                            if thinking.trim().is_empty() && sig.is_none() {
                                continue;
                            }
                            let mut part = json!({ "thought": true, "text": thinking });
                            if let Some(s) = sig {
                                part["thoughtSignature"] = json!(s);
                            }
                            parts.push(part);
                        }
                        Content::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            call_names.push((id.clone(), name.clone()));
                            let mut call = json!({ "name": name, "args": if arguments.is_null() { json!({}) } else { arguments.clone() } });
                            if claude {
                                call["id"] = json!(id);
                            }
                            let mut part = json!({ "functionCall": call });
                            let sig = call_sig.take().filter(|_| same);
                            match sig {
                                Some(s) => part["thoughtSignature"] = json!(s),
                                None if first_call && skip_sig_first_call => {
                                    part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE)
                                }
                                None => {}
                            }
                            first_call = false;
                            parts.push(part);
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
            Message::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                // Images and audio (Gemini 3 takes both in `functionResponse.parts`).
                let images: Vec<Value> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Image { mime_type, data } if supports_images => {
                            Some(image_part(mime_type, data))
                        }
                        Content::Audio { mime_type, data } => Some(audio_part(mime_type, data)),
                        _ => None,
                    })
                    .collect();
                let has_audio = content.iter().any(|c| matches!(c, Content::Audio { .. }));
                let has_omitted =
                    !supports_images && content.iter().any(|c| matches!(c, Content::Image { .. }));
                let mut value = text;
                if has_omitted {
                    value = [
                        value.as_str(),
                        "(image omitted: model does not support images)",
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                } else if value.is_empty() && !images.is_empty() {
                    value = if has_audio {
                        "(see attached media)"
                    } else {
                        "(see attached image)"
                    }
                    .into();
                }
                let name = call_names
                    .iter()
                    .find(|(id, _)| id == tool_call_id)
                    .map_or(tool_name.as_str(), |(_, n)| n);
                let mut fr = json!({
                    "name": name,
                    "response": if *is_error { json!({ "error": value }) } else { json!({ "output": value }) },
                });
                if claude {
                    fr["id"] = json!(tool_call_id);
                }
                if !images.is_empty() && multimodal_responses {
                    fr["parts"] = Value::Array(images.clone());
                }
                let part = json!({ "functionResponse": fr });
                // All function responses of a turn must share one user turn.
                let merged = contents.last_mut().is_some_and(|last| {
                    let is_responses = last["role"] == "user"
                        && last["parts"]
                            .as_array()
                            .is_some_and(|p| p.iter().any(|x| x.get("functionResponse").is_some()));
                    if is_responses && let Some(parts) = last["parts"].as_array_mut() {
                        parts.push(part.clone());
                    }
                    is_responses
                });
                if !merged {
                    contents.push(json!({ "role": "user", "parts": [part] }));
                }
                if !images.is_empty() && !multimodal_responses {
                    pending_images.push(json!({ "text": if has_audio { "Tool result media:" } else { "Tool result image:" } }));
                    pending_images.extend(images);
                }
            }
        }
    }
    if !pending_images.is_empty() {
        contents.push(json!({ "role": "user", "parts": pending_images }));
    }
    contents
}
