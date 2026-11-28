//! Amazon Bedrock Converse through genai (SigV4 request signing with AWS environment credentials).
//! The only protocol not hand-written; Bedrock sends no rate-limit headers.

use std::collections::HashMap;

use futures::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{
    Binary, ChatMessage, ChatOptions, ChatRequest, ChatRole, ChatStreamEvent, ContentPart,
    MessageContent, ReasoningEffort, StopReason as GenaiStop, Tool, ToolCall, ToolResponse,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, Headers, ModelIden, ServiceTarget};
use serde_json::Value;

use super::transform::transform_messages;
use super::{Acc, Attempt, Run, StreamError, accepts_images, with_cancel};
use crate::auth::ResolvedAuth;
use crate::catalog::Compat;
use crate::thinking::{self, Plan, ThinkingMode};
use crate::{Content, Context, Message, Model, StopReason, StreamOptions};

fn request(run: &Run, compat: &Compat, ctx: &Context) -> ChatRequest {
    let model = &run.model;
    let images = accepts_images(model);
    let mut messages: Vec<ChatMessage> = ctx
        .system
        .iter()
        .filter(|b| !b.text.is_empty())
        .map(|b| ChatMessage::system(b.text.clone()))
        .collect();
    let image = |mime_type: &str, data: &str| {
        if images {
            ContentPart::Binary(Binary::from_base64(
                mime_type.to_string(),
                data.to_string(),
                None,
            ))
        } else {
            ContentPart::Text(super::IMAGE_OMITTED.into())
        }
    };
    for msg in transform_messages(&ctx.messages, model, compat) {
        match &msg {
            Message::User { content, .. } => {
                let parts: Vec<ContentPart> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(ContentPart::Text(text.clone())),
                        Content::Image { mime_type, data } => Some(image(mime_type, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    messages.push(ChatMessage::user(MessageContent::from_iter(parts)));
                }
            }
            Message::Assistant { content, .. } => {
                let mut parts = Vec::new();
                for c in content {
                    match c {
                        // genai replays a signature followed by text as signed reasoning, a lone one as redacted.
                        Content::Thinking {
                            thinking,
                            signature: Some(sig),
                            redacted,
                        } => {
                            parts.push(ContentPart::ThoughtSignature(sig.clone()));
                            if !redacted {
                                parts.push(ContentPart::ReasoningContent(thinking.clone()));
                            }
                        }
                        Content::Text { text } if !text.is_empty() => {
                            parts.push(ContentPart::Text(text.clone()))
                        }
                        Content::ToolCall {
                            id,
                            name,
                            arguments,
                        } => parts.push(ContentPart::ToolCall(ToolCall {
                            call_id: id.clone(),
                            fn_name: name.clone(),
                            fn_arguments: arguments.clone(),
                            thought_signatures: None,
                        })),
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    messages.push(ChatMessage::assistant(MessageContent::from_iter(parts)));
                }
            }
            Message::ToolResult {
                tool_call_id,
                tool_name,
                content,
                ..
            } => {
                let part = ContentPart::ToolResponse(ToolResponse {
                    call_id: tool_call_id.clone(),
                    fn_name: Some(tool_name.clone()),
                    content: super::joined_text(content),
                });
                // Consecutive results share one tool message.
                match messages.last_mut() {
                    Some(last) if last.role == ChatRole::Tool => last.content.push(part),
                    _ => {
                        messages.push(ChatMessage::new(ChatRole::Tool, MessageContent::from(part)))
                    }
                }
            }
        }
    }
    let mut req = ChatRequest::new(messages);
    let tools: Vec<Tool> = super::sorted_tools(ctx)
        .into_iter()
        .map(|t| {
            Tool::new(t.name.clone())
                .with_description(t.description.clone())
                .with_schema(t.parameters.clone())
        })
        .collect();
    if !tools.is_empty() {
        req.tools = Some(tools);
    }
    req
}

fn options(run: &Run, compat: &Compat, opts: &StreamOptions, auth: &ResolvedAuth) -> ChatOptions {
    let model = &run.model;
    let mut o = ChatOptions::default()
        .with_capture_usage(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(model.reasoning);
    let base_max = opts
        .max_tokens
        .map(u64::from)
        .unwrap_or_else(|| super::default_max_tokens(model));
    let (max, effort) = match Plan::new(model, compat, opts) {
        Some(plan) if !plan.is_off() => reasoning(model, compat, &plan, base_max),
        // ponytail: thinking-off sends no reasoning field, as omp does for every Bedrock row except
        // Claude Haiku 5.5 (`disabled_thinking`), where omp sends `thinking: disabled` through
        // additionalModelRequestFields, which genai cannot write.
        _ => (base_max, None),
    };
    if !compat.omit_max_tokens {
        o = o.with_max_tokens(max as u32);
    }
    if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
        o = o.with_temperature(t as f64);
    }
    if let Some(effort) = effort {
        o = o.with_reasoning_effort(effort);
    }
    let headers: Vec<(String, String)> = model
        .headers
        .iter()
        .chain(&auth.headers)
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    if !headers.is_empty() {
        o = o.with_extra_headers(Headers::from(headers));
    }
    o
}

/// omp `mapOptionsForApi` (bedrock-converse-stream), expressed through genai, which writes the Converse
/// fields itself. Budget models get the Bedrock budget for the level (`max_tokens` raised to leave an
/// answer); adaptive and effort models get the named level, adaptive ones with the budget as headroom.
/// ponytail: genai cannot send a budget and an effort together, so `anthropic-budget-effort` models
/// (Opus 4.5) get the named level only, and a level genai has no variant for is dropped.
/// ponytail: on prefix-bound Claude 5 lines (`compat.prefix_binding`: Opus, Sonnet and Haiku 5.5, Fable
/// 5.1 and 5.2) omp adds `thinking.block_binding` (drop_block), the `thinking-binding-controls` beta in
/// `additionalModelRequestFields.anthropic_beta`, and `additionalModelResponseFieldPaths`; genai writes
/// `additionalModelRequestFields` itself and takes no extra fields there, so none of it is sent and a
/// changed thinking prefix still fails the request as before.
pub(super) fn reasoning(
    model: &Model,
    compat: &Compat,
    plan: &Plan,
    base_max: u64,
) -> (u64, Option<ReasoningEffort>) {
    let budget = thinking::bedrock_budget(plan.effort);
    match plan.thinking.mode {
        ThinkingMode::Budget => {
            let cap = match model.max_tokens {
                0 => u64::MAX,
                n => n,
            };
            let mut max = base_max;
            let mut budget = budget;
            if max <= budget {
                max = max.max(cap.min(budget + thinking::MIN_OUTPUT_TOKENS));
            }
            if max <= budget {
                budget = max.saturating_sub(thinking::MIN_OUTPUT_TOKENS);
            }
            (max, Some(ReasoningEffort::Budget(budget as u32)))
        }
        ThinkingMode::AnthropicAdaptive => (
            thinking::with_headroom(base_max, model, budget),
            plan.anthropic_effort().as_deref().and_then(named),
        ),
        ThinkingMode::AnthropicBudgetEffort => {
            (base_max, plan.anthropic_effort().as_deref().and_then(named))
        }
        ThinkingMode::Effort | ThinkingMode::GoogleLevel => (base_max, named(&plan.wire(compat))),
    }
}

fn named(level: &str) -> Option<ReasoningEffort> {
    Some(match level {
        "none" => ReasoningEffort::Zero,
        "minimal" => ReasoningEffort::Minimal,
        "low" => ReasoningEffort::Low,
        "medium" => ReasoningEffort::Medium,
        "high" => ReasoningEffort::High,
        "xhigh" => ReasoningEffort::XHigh,
        "max" => ReasoningEffort::Max,
        _ => return None,
    })
}

fn target(run: &Run, compat: &Compat, auth: &ResolvedAuth) -> ServiceTarget {
    let base = auth
        .base_url
        .clone()
        .unwrap_or_else(|| run.model.base_url.clone());
    let endpoint = match super::endpoint::env_first(&["AWS_REGION", "AWS_DEFAULT_REGION"]) {
        Some(region) => format!("https://bedrock-runtime.{region}.amazonaws.com/"),
        None => format!("{}/", base.trim_end_matches('/')),
    };
    let wire = compat
        .request_model_id
        .clone()
        .unwrap_or_else(|| run.model.id.clone());
    ServiceTarget {
        endpoint: Endpoint::from_owned(endpoint),
        auth: AuthData::None,
        model: ModelIden::new(AdapterKind::BedrockSigv4, wire),
    }
}

fn failure(e: &genai::Error) -> StreamError {
    let inner = match e {
        genai::Error::WebStream { error, .. } => error.downcast_ref::<genai::Error>(),
        _ => None,
    };
    let status = inner.unwrap_or(e).status().map(|s| s.as_u16());
    StreamError {
        message: e.to_string(),
        retryable: match status {
            Some(s) => super::is_transient(s),
            None => matches!(
                e,
                genai::Error::WebStream { .. } | genai::Error::WebModelCall { .. }
            ),
        },
    }
}

pub(super) async fn attempt(
    run: &mut Run,
    compat: &Compat,
    ctx: &Context,
    opts: &StreamOptions,
    auth: &ResolvedAuth,
    mut acc: Acc,
) -> Attempt {
    let client = match Client::builder().build() {
        Ok(c) => c,
        Err(e) => return run.attempt_failed(acc, StreamError::fatal(e.to_string()), None),
    };
    let options = options(run, compat, opts, auth);
    let call = client.exec_chat_stream(
        target(run, compat, auth),
        request(run, compat, ctx),
        Some(&options),
    );
    let response = match with_cancel(&opts.cancel, call).await {
        None => {
            run.abort(Vec::new());
            return Attempt::Done;
        }
        Some(Err(e)) => return run.attempt_failed(acc, failure(&e), None),
        Some(Ok(r)) => r,
    };
    let mut events = response.stream;
    // Tool-call chunks carry the accumulated argument text, keyed by call id.
    let mut tools: HashMap<String, (usize, usize)> = HashMap::new();
    loop {
        let Some(next) = with_cancel(&opts.cancel, events.next()).await else {
            run.abort(acc.content);
            return Attempt::Done;
        };
        match next {
            None => {
                return run.attempt_failed(
                    acc,
                    StreamError::fatal("Bedrock stream ended without a final event"),
                    None,
                );
            }
            Some(Err(e)) => return run.attempt_failed(acc, failure(&e), None),
            Some(Ok(ChatStreamEvent::Chunk(c))) => acc.text(&c.content),
            Some(Ok(ChatStreamEvent::ReasoningChunk(c))) => acc.thinking(&c.content),
            Some(Ok(ChatStreamEvent::ThoughtSignatureChunk(c))) => match acc.content.last() {
                Some(Content::Thinking {
                    redacted: false, ..
                }) => {
                    let at = acc.content.len() - 1;
                    acc.signature_at(at, &c.content);
                }
                _ => {
                    acc.opaque_thinking(c.content, true);
                }
            },
            Some(Ok(ChatStreamEvent::ToolCallChunk(c))) => {
                let call = c.tool_call;
                let (at, seen) = *tools
                    .entry(call.call_id.clone())
                    .or_insert_with(|| (acc.tool_start(&call.call_id, &call.fn_name), 0));
                if let Value::String(full) = &call.fn_arguments
                    && full.len() > seen
                {
                    acc.tool_delta(at, &full[seen..]);
                    tools.insert(call.call_id.clone(), (at, full.len()));
                }
            }
            Some(Ok(ChatStreamEvent::End(end))) => {
                if let Some(u) = &end.captured_usage {
                    acc.has_input_usage |= u.prompt_tokens.is_some();
                    acc.has_output_usage |= u.completion_tokens.is_some();
                    let d = u.prompt_tokens_details.as_ref();
                    let read = d.and_then(|d| d.cached_tokens).unwrap_or(0).max(0) as u64;
                    let write = d.and_then(|d| d.cache_creation_tokens).unwrap_or(0).max(0) as u64;
                    let prompt = u.prompt_tokens.unwrap_or(0).max(0) as u64;
                    acc.tokens.input = prompt.saturating_sub(read + write);
                    acc.tokens.output = u.completion_tokens.unwrap_or(0).max(0) as u64;
                    acc.tokens.cache_read = read;
                    acc.tokens.cache_write = write;
                }
                if let Some(GenaiStop::MaxTokens(_)) = end.captured_stop_reason {
                    acc.stop = Some(StopReason::Length);
                }
                run.done(acc);
                return Attempt::Done;
            }
            Some(Ok(_)) => {}
        }
    }
}
