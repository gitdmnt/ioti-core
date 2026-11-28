//! Gemini API (`google-generative-ai`) and Vertex AI Gemini (`google-vertex`). History conversion is
//! shared with the Cloud Code Assist adapter (`crate::gemini_cli::convert_messages`).

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, StreamError};
use crate::catalog::Compat;
use crate::thinking::{self, Plan, ThinkingMode};
use crate::{Context, Model, StopReason, StreamOptions};

pub(super) fn body(model: &Model, compat: &Compat, ctx: &Context, opts: &StreamOptions) -> Value {
    let shaped = Context {
        system: Vec::new(),
        messages: transform_messages(&ctx.messages, model, compat),
        tools: Vec::new(),
    };
    let mut body = Map::new();
    body.insert(
        "contents".into(),
        Value::Array(crate::gemini_cli::convert_messages(model, &shaped)),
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
            // (the layout `gemini_cli::convert_messages` replays).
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
