//! Anthropic Messages (direct, Claude OAuth, Vertex `:streamRawPredict`).

use serde_json::{Map, Value, json};

use super::transform::transform_messages;
use super::{Acc, Decoder, Frame, IMAGE_OMITTED, StreamError, accepts_images, default_max_tokens};
use crate::catalog::Compat;
use crate::thinking::{self, Plan, ThinkingMode, wire_model_id};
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
    // A tail reminder is the request's last message and changes nothing between requests, so the breakpoint
    // goes on the message before it.
    let reminder = usize::from(
        opts.tail_reminder
            .as_ref()
            .is_some_and(|t| !t.trim().is_empty()),
    );
    let anchor = messages.len().checked_sub(1 + reminder);
    if let (Some(ttl), Some(last)) = (opts.message_cache, anchor.and_then(|i| messages.get_mut(i)))
        && let Some(block) = last["content"].as_array_mut().and_then(|b| b.last_mut())
    {
        block["cache_control"] = cache_control(ttl);
    }

    let mut plan = Plan::new(model, compat, opts);
    let base_max = opts
        .max_tokens
        .map(u64::from)
        .unwrap_or_else(|| default_max_tokens(model));
    let mut thinking = plan
        .as_ref()
        .filter(|p| !p.is_off())
        .and_then(|p| thinking_fields(model, p, base_max));
    // Off, or a level with no room left for an answer, which omp sends as thinking-off too.
    if let (None, Some(p)) = (&thinking, &plan) {
        let off = p.off();
        thinking = Some(off_fields(compat, &off, base_max));
        plan = Some(off);
    }
    let mut body = Map::new();
    if !vertex {
        body.insert(
            "model".into(),
            json!(wire_model_id(model, compat, plan.as_ref())),
        );
    }
    let max_tokens = thinking.as_ref().map_or(base_max, |t| t.max_tokens);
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
    let (mut thinking, effort) = thinking.map_or((None, None), |t| (t.thinking, t.effort));
    if compat.prefix_binding {
        bind_thinking(&mut thinking, model, compat, plan.as_ref());
    }
    // Vertex rawPredict takes the effort beta only in the body, so omp drops `output_config.effort`
    // there at every level (omp #5614).
    let effort = effort.filter(|_| !vertex);
    // Sampling parameters are rejected while thinking (omp: only without `thinking` or with `disabled`).
    let sampling = thinking.as_ref().is_none_or(|t| t["type"] == "disabled");
    if let Some(t) = thinking {
        body.insert("thinking".into(), t);
    }
    if let Some(effort) = effort {
        body.insert("output_config".into(), json!({"effort": effort}));
    }
    if let (Some(t), false, true) = (opts.temperature, compat.no_sampling, sampling) {
        body.insert("temperature".into(), json!(t));
    }
    if vertex {
        body.insert("anthropic_version".into(), json!(VERTEX_ANTHROPIC_VERSION));
    }
    body.insert("stream".into(), json!(true));
    Value::Object(body)
}

/// Beta that `thinking.block_binding` needs (pi-ai `THINKING_BINDING_CONTROLS_BETA`).
pub(super) const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// omp `prefixMismatchBehavior` on prefix-bound Claude 5 lines (`compat.prefix_binding`): signed thinking
/// whose conversation prefix changed is dropped by the API (`drop_block`) instead of failing the request.
/// Those lines think adaptively without a `thinking` field, so a request without one (the adaptive-only
/// thinking-off, or no effort) sends the bare adaptive tag to carry the binding, unless thinking-off omits
/// the field on purpose (`disabled_thinking: omit`). `between_tools` and `disabled` take no binding.
/// ponytail: omp also retries a prefix-binding 400 without `drop_block` and with the bound thinking
/// stripped (`isThinkingPrefixBindingError`), and logs the `input_transformations` the API reports; the
/// router does neither, since `drop_block` is what keeps that 400 from happening.
fn bind_thinking(
    thinking: &mut Option<Value>,
    model: &Model,
    compat: &Compat,
    plan: Option<&Plan>,
) {
    // Without an effort the router sends no thinking settings of its own (omp sends its thinking-off
    // there); the bound tag is still added where that thinking-off is adaptive anyway, not where it is
    // `between_tools` or `disabled`.
    let off_disables = compat.between_tools
        || compat
            .disabled_thinking
            .as_deref()
            .is_some_and(|d| d != "adaptive" && d != "omit");
    if plan.is_none() && off_disables {
        return;
    }
    let off = plan.is_none_or(Plan::is_off);
    let adaptive = thinking::thinking(model, compat)
        .is_some_and(|t| t.mode == ThinkingMode::AnthropicAdaptive);
    if thinking.is_none()
        && adaptive
        && !(off && compat.disabled_thinking.as_deref() == Some("omit"))
    {
        *thinking = Some(json!({"type": "adaptive"}));
    }
    if let Some(t) = thinking
        .as_mut()
        .filter(|t| t["type"] == "adaptive" || t["type"] == "enabled")
    {
        t["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
    }
}

/// The binding-controls beta rides exactly with a body whose `thinking` carries `block_binding`: in the
/// `anthropic-beta` header, or in the body's `anthropic_beta` on Vertex rawPredict, which refuses the
/// header (omp `carriesThinkingBinding`).
pub(super) fn add_binding_beta(
    body: &mut Value,
    headers: &mut std::collections::BTreeMap<String, String>,
    vertex: bool,
) {
    if body["thinking"].get("block_binding").is_none() {
        return;
    }
    if vertex {
        let betas = body
            .as_object_mut()
            .expect("an Anthropic body is an object")
            .entry("anthropic_beta")
            .or_insert_with(|| json!([]));
        if let Some(list) = betas.as_array_mut()
            && !list.iter().any(|b| b == THINKING_BINDING_BETA)
        {
            list.push(json!(THINKING_BINDING_BETA));
        }
        return;
    }
    let header = headers.entry("anthropic-beta".into()).or_default();
    if !header.split(',').any(|b| b.trim() == THINKING_BINDING_BETA) {
        if !header.is_empty() {
            header.push(',');
        }
        header.push_str(THINKING_BINDING_BETA);
    }
}

/// The thinking part of a request: `thinking`, optional `output_config.effort`, and `max_tokens` with the
/// thinking headroom on top.
struct ThinkingFields {
    thinking: Option<Value>,
    effort: Option<String>,
    max_tokens: u64,
}

/// Thinking-off (omp anthropic-messages with `thinkingEnabled: false`): the host's `disabledThinking`
/// override, else `between_tools` where `disabled` is rejected (Sonnet 5.5), else, on adaptive-only Claude
/// (Opus 4.6+, Sonnet 4.6+), no `thinking` and the lowest effort, since adaptive thinking cannot be
/// switched off; everything else takes `disabled`.
fn off_fields(compat: &Compat, plan: &Plan, base_max: u64) -> ThinkingFields {
    let between = || {
        (
            Some(json!({"type": "between_tools"})),
            compat.between_tools_effort.clone(),
        )
    };
    let adaptive_only =
        plan.thinking.mode == ThinkingMode::AnthropicAdaptive && !plan.thinking.adaptive_tag_only();
    let (thinking, effort) = match compat.disabled_thinking.as_deref() {
        Some("between-tools") => between(),
        Some("omit") => (None, None),
        Some("adaptive") => {
            let mut t = json!({"type": "adaptive"});
            if plan.thinking.supports_display == Some(true) {
                t["display"] = json!("summarized");
            }
            (Some(t), None)
        }
        Some(_) => (Some(json!({"type": "disabled"})), None),
        None if compat.between_tools => between(),
        None if adaptive_only => (None, Some("low".to_string())),
        None => (Some(json!({"type": "disabled"})), None),
    };
    ThinkingFields {
        thinking,
        effort,
        max_tokens: base_max,
    }
}

/// omp `mapOptionsForApi` (anthropic-messages) plus `ensureMaxTokensForThinking`. Adaptive thinking sends
/// the level as `output_config.effort`; budget thinking sends `budget_tokens` (and the level too in
/// `anthropic-budget-effort` mode). None when the model's output cap leaves no room for a budget.
fn thinking_fields(model: &Model, plan: &Plan, base_max: u64) -> Option<ThinkingFields> {
    let mut budget = thinking::anthropic_budget(plan.effort);
    let max_tokens = thinking::with_headroom(base_max, model, budget);
    let display = plan.thinking.supports_display;
    if plan.thinking.mode == ThinkingMode::AnthropicAdaptive {
        let mut thinking = json!({"type": "adaptive"});
        // Opus 4.7+ omits adaptive thinking text unless asked; older adaptive models reject the field.
        if display == Some(true) {
            thinking["display"] = json!("summarized");
        }
        return Some(ThinkingFields {
            thinking: Some(thinking),
            effort: plan.anthropic_effort(),
            max_tokens,
        });
    }
    let cap = match model.max_tokens {
        0 => u64::MAX,
        n => n,
    };
    if cap < budget + thinking::ANTHROPIC_OUTPUT_BUFFER {
        budget = cap.saturating_sub(thinking::ANTHROPIC_OUTPUT_BUFFER);
    }
    // `max_tokens` rises to leave the output buffer after the budget, within the model cap.
    let max_tokens = max_tokens
        .max(budget + thinking::ANTHROPIC_OUTPUT_BUFFER)
        .min(cap);
    let budget = budget.min(max_tokens.saturating_sub(thinking::ANTHROPIC_OUTPUT_BUFFER));
    if budget < thinking::anthropic_budget(Effort::Minimal) {
        return None;
    }
    let mut thinking = json!({"type": "enabled", "budget_tokens": budget});
    if display != Some(false) {
        thinking["display"] = json!("summarized");
    }
    let effort = if plan.thinking.mode == ThinkingMode::AnthropicBudgetEffort {
        plan.anthropic_effort()
    } else {
        None
    };
    Some(ThinkingFields {
        thinking: Some(thinking),
        effort,
        max_tokens,
    })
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
        Content::Text { .. } | Content::Image { .. } | Content::Audio { .. } => return None,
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
    acc.has_input_usage |= u.get("input_tokens").and_then(Value::as_u64).is_some();
    acc.has_output_usage |= u.get("output_tokens").and_then(Value::as_u64).is_some();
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
