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

/// Key the router adds to a stored reasoning item of a prefix-bound model (`compat.prefix_binding`,
/// GPT-6.2+): the hash of the request prefix the item was produced after. Never sent.
const PREFIX_KEY: &str = "x_router_prefix";

/// FNV-1a 64 over what precedes a response: top-level instructions, tools and the input items. Stored
/// in reasoning items, so it must stay stable across app versions (no `DefaultHasher`).
#[derive(Clone)]
struct PrefixHash(u64);

impl PrefixHash {
    fn new(instructions: &str, tools: &[Value]) -> Self {
        let mut h = Self(0xcbf2_9ce4_8422_2325);
        h.bytes(instructions.as_bytes());
        for t in tools {
            h.feed(t);
        }
        h.bytes(&[0x1d]);
        h
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn feed(&mut self, item: &Value) {
        self.bytes(item.to_string().as_bytes());
        self.bytes(&[0x1e]);
    }

    fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Prefix hash of a built request body: what its response's reasoning items are bound to.
pub(super) fn prefix_hash(body: &Value) -> String {
    let tools = body["tools"].as_array().map_or(&[][..], Vec::as_slice);
    let mut h = PrefixHash::new(body["instructions"].as_str().unwrap_or_default(), tools);
    for item in body["input"].as_array().into_iter().flatten() {
        h.feed(item);
    }
    h.hex()
}

/// RFC 4122 version 5 UUID (SHA-1, name-based), as Bun's `randomUUIDv5(name, namespace)`.
fn uuid_v5(namespace: &[u8; 16], name: &str) -> [u8; 16] {
    use sha1::Digest;
    let mut sha = sha1::Sha1::new();
    sha.update(namespace);
    sha.update(name.as_bytes());
    let digest = sha.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out[6] = (out[6] & 0x0f) | 0x50;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

fn uuid_string(u: &[u8; 16]) -> String {
    let hex: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// RFC 4122 OID namespace.
const OID_NAMESPACE: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x12, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];

/// The system prompt as a leading developer message instead of top-level `instructions`. Codex
/// (codex-rs 0.162+, omp `moveCodexInstructionsToInput`) tags it `model.base_instructions` with id
/// `msg_<uuidv5(uuidv5(OID, thread), text)>`, the thread being the prompt cache key.
fn developer_message(text: &str, codex_thread: Option<&str>) -> Value {
    let mut msg = Map::new();
    if let Some(thread) = codex_thread.filter(|t| !t.is_empty()) {
        let ns = uuid_v5(&OID_NAMESPACE, thread);
        msg.insert(
            "id".into(),
            json!(format!("msg_{}", uuid_string(&uuid_v5(&ns, text)))),
        );
    }
    msg.insert("type".into(), json!("message"));
    msg.insert("role".into(), json!("developer"));
    msg.insert(
        "content".into(),
        json!([{"type": "input_text", "text": text}]),
    );
    if codex_thread.is_some() {
        msg.insert(
            "internal_chat_message_metadata_passthrough".into(),
            json!({"content_item_kinds": ["model.base_instructions"]}),
        );
    }
    Value::Object(msg)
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
    // `transform_messages` leaves only audio the model takes.
    let audio = |mime_type: &str, data: &str| {
        let mime_type = super::audio::canonical(mime_type);
        json!({"type": "input_audio", "audio_url": format!("data:{mime_type};base64,{data}")})
    };
    let instructions = ctx
        .system
        .iter()
        .map(|b| b.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let tools: Vec<Value> = super::sorted_tools(ctx)
        .into_iter()
        .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": false}))
        .collect();
    // Codex moved the system prompt into the input (codex-rs 0.162); GPT-6.2 never caches
    // `instructions` on any host (omp `uncachedInstructions`).
    let developer = !instructions.is_empty() && (codex || compat.uncached_instructions);
    let mut input: Vec<Value> = Vec::new();
    if developer {
        let thread = codex.then(|| opts.session_id.as_deref().unwrap_or_default());
        input.push(developer_message(&instructions, thread));
    }
    // Prefix-bound models (GPT-6.2+) drop a reasoning item whose preceding content changed (a
    // consolidation re-rendered the system prompt, a history rewrite): omp replays such turns' visible
    // reasoning as text. The hash of the prefix each assistant turn followed tells them apart here.
    let mut prefix = compat
        .prefix_binding
        .then(|| PrefixHash::new(if developer { "" } else { &instructions }, &tools));
    let mut fed = 0;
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
                        Content::Audio { mime_type, data } => Some(audio(mime_type, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    input.push(json!({"role": "user", "content": parts}));
                }
                i += 1;
            }
            Message::Assistant { content, .. } => {
                let bound = prefix.as_mut().map(|h| {
                    for item in &input[fed..] {
                        h.feed(item);
                    }
                    fed = input.len();
                    h.hex()
                });
                for c in content {
                    match c {
                        Content::Thinking {
                            thinking,
                            signature: Some(sig),
                            ..
                        } => {
                            let Some(mut item) = reasoning_item(sig) else {
                                continue;
                            };
                            let at = item.as_object_mut().and_then(|o| o.remove(PREFIX_KEY));
                            // Untagged items (other models, older rows) replay as before.
                            let stale = matches!((&at, &bound), (Some(Value::String(at)), Some(now)) if at != now);
                            if !stale {
                                input.push(item);
                            } else if !thinking.trim().is_empty() {
                                // omp `renderDemotedThinking` for the OpenAI (harmony) dialect.
                                input.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "status": "completed",
                                    "content": [{"type": "output_text", "text": format!("<think>\n{}\n</think>", thinking.trim()), "annotations": []}],
                                }));
                            }
                        }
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
                    let text = super::joined_text(content);
                    // Tool output takes audio parts next to its text (`input_audio`).
                    let audio_parts: Vec<Value> = content
                        .iter()
                        .filter_map(|c| match c {
                            Content::Audio { mime_type, data } => Some(audio(mime_type, data)),
                            _ => None,
                        })
                        .collect();
                    let output = if audio_parts.is_empty() {
                        json!(text)
                    } else {
                        let mut parts = Vec::new();
                        if !text.is_empty() {
                            parts.push(json!({"type": "input_text", "text": text}));
                        }
                        parts.extend(audio_parts);
                        Value::Array(parts)
                    };
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": tool_call_id,
                        "output": output,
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
    // Routing fields lead, ahead of a possibly huge `input` (codex-rs 0.161, omp
    // `withCodexRoutingFieldsFirst`).
    body.insert("stream".into(), json!(true));
    if !instructions.is_empty() && !developer {
        body.insert("instructions".into(), json!(instructions));
    }
    body.insert("input".into(), Value::Array(input));
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
        body.insert("parallel_tool_calls".into(), json!(true));
    }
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
    /// Prefix hash of the request (`prefix_hash`), stored in reasoning items of prefix-bound models.
    prefix: Option<String>,
}

impl Stream {
    pub(super) fn new(prefix: Option<String>) -> Self {
        Self {
            prefix,
            ..Default::default()
        }
    }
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
                        let mut item = item.clone();
                        if let (Some(p), Some(o)) = (&self.prefix, item.as_object_mut()) {
                            o.insert(PREFIX_KEY.into(), json!(p));
                        }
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
                acc.has_input_usage |= u.get("input_tokens").and_then(Value::as_u64).is_some();
                acc.has_output_usage |= u.get("output_tokens").and_then(Value::as_u64).is_some();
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
