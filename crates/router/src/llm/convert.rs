//! Our persisted types -> genai request: wire-API mapping, endpoint/auth, history transform, ChatRequest/ChatOptions.

use std::collections::{BTreeMap, HashMap, HashSet};

use genai::adapter::AdapterKind;
use genai::chat::{
    Binary, CacheControl, ChatMessage, ChatOptions, ChatRequest, ChatRole, ContentPart,
    MessageContent, ReasoningEffort, Tool, ToolCall, ToolResponse,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{Headers, ModelIden, ServiceTarget};
use serde_json::{Value, json};

use crate::auth::ResolvedAuth;
use crate::catalog::Compat;
use crate::{CacheTtl, Content, Context, Effort, Message, Model, StopReason, StreamOptions};

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// omp wire API -> genai adapter. `google-gemini-cli` is handled by `crate::gemini_cli`, not genai.
pub(crate) fn adapter_kind(api: &str) -> Option<AdapterKind> {
    Some(match api {
        "openai-completions" => AdapterKind::OpenAI,
        "openrouter" => AdapterKind::OpenRouter,
        "anthropic-messages" => AdapterKind::Anthropic,
        "openai-responses" | "azure-openai-responses" | "openai-codex-responses" => {
            AdapterKind::OpenAIResp
        }
        "bedrock-converse-stream" => AdapterKind::BedrockSigv4,
        "google-generative-ai" => AdapterKind::Gemini,
        "google-vertex" => AdapterKind::Vertex,
        "ollama-chat" => AdapterKind::OllamaCloud,
        _ => return None,
    })
}

/// Where and how one request is sent.
pub(crate) struct Target {
    pub service: ServiceTarget,
    /// Headers genai must add on top of its own (only for targets that keep genai's endpoint/auth, i.e. Bedrock).
    pub extra_headers: Option<Headers>,
}

/// Resolves endpoint and authentication. Every genai target except Bedrock (SigV4) uses
/// `AuthData::RequestOverride`, so the URL and the full header set are ours.
pub(crate) fn target(
    model: &Model,
    compat: &Compat,
    auth: &ResolvedAuth,
) -> Result<Target, String> {
    let base = auth
        .base_url
        .clone()
        .unwrap_or_else(|| model.base_url.clone());
    let base = substitute_google_placeholders(base.trim_end_matches('/'))?;
    let vertex_anthropic = model.api == "anthropic-messages"
        && (model.provider == "google-vertex"
            || base.contains(":streamRawPredict")
            || base.contains("aiplatform.googleapis.com"));
    let kind = match adapter_kind(&model.api) {
        // genai's Vertex adapter sends the Anthropic body without `model` and with `anthropic_version`.
        Some(AdapterKind::Anthropic) if vertex_anthropic => AdapterKind::Vertex,
        Some(kind) => kind,
        None => return Err(format!("unsupported wire api: {}", model.api)),
    };
    let wire_model = compat
        .request_model_id
        .clone()
        .unwrap_or_else(|| model.id.clone());
    let iden = ModelIden::new(kind, wire_model.clone());

    // Header names are case-insensitive; lowercase so credential headers replace model headers.
    let mut headers: BTreeMap<String, String> = model
        .headers
        .iter()
        .chain(&auth.headers)
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();

    if kind == AdapterKind::BedrockSigv4 {
        let endpoint = match env_first(&["AWS_REGION", "AWS_DEFAULT_REGION"]) {
            Some(region) => format!("https://bedrock-runtime.{region}.amazonaws.com/"),
            None => format!("{base}/"),
        };
        let extra =
            (!headers.is_empty()).then(|| Headers::from(headers.into_iter().collect::<Vec<_>>()));
        return Ok(Target {
            service: ServiceTarget {
                endpoint: Endpoint::from_owned(endpoint),
                auth: AuthData::None,
                model: iden,
            },
            extra_headers: extra,
        });
    }

    let bearer = auth.bearer.as_ref();
    let key = auth.api_key.as_ref();
    let set_bearer = |h: &mut BTreeMap<String, String>, token: &String| {
        h.insert("authorization".into(), format!("Bearer {token}"));
    };
    let url = match model.api.as_str() {
        "anthropic-messages" if vertex_anthropic => {
            // Vertex takes a Google OAuth token; the version travels in the body.
            if let Some(t) = bearer.or(key) {
                set_bearer(&mut headers, t);
            }
            if base.contains(":streamRawPredict") {
                base
            } else {
                format!(
                    "{}/publishers/anthropic/models/{wire_model}:streamRawPredict",
                    vertex_prefix(false)?
                )
            }
        }
        "anthropic-messages" => {
            headers
                .entry("anthropic-version".into())
                .or_insert_with(|| ANTHROPIC_VERSION.into());
            match (bearer, key) {
                (Some(t), _) => set_bearer(&mut headers, t),
                (None, Some(k)) => {
                    headers.insert("x-api-key".into(), k.clone());
                }
                _ => {}
            }
            if base.contains(":streamRawPredict") || base.ends_with("/messages") {
                base
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
        "google-generative-ai" | "google-vertex" => {
            match (bearer, key) {
                (Some(t), _) => set_bearer(&mut headers, t),
                (None, Some(k)) => {
                    headers.insert("x-goog-api-key".into(), k.clone());
                }
                _ => {}
            }
            let prefix = if model.api == "google-vertex" && auth.base_url.is_none() {
                vertex_prefix(bearer.is_none() && key.is_some())?
            } else {
                base
            };
            if model.api == "google-vertex" {
                format!(
                    "{prefix}/publishers/google/models/{wire_model}:streamGenerateContent?alt=sse"
                )
            } else {
                format!("{prefix}/models/{wire_model}:streamGenerateContent?alt=sse")
            }
        }
        "azure-openai-responses" => {
            match (bearer, key) {
                (Some(t), _) => set_bearer(&mut headers, t),
                (None, Some(k)) => {
                    headers.insert("api-key".into(), k.clone());
                }
                _ => {}
            }
            let base = if base.is_empty() {
                azure_base_from_env()?
            } else {
                base
            };
            let version = env_first(&["AZURE_OPENAI_API_VERSION"]).unwrap_or_else(|| "v1".into());
            format!("{base}/responses?api-version={version}")
        }
        api => {
            if let Some(t) = bearer.or(key) {
                set_bearer(&mut headers, t);
            }
            match api {
                "openai-responses" => format!("{base}/responses"),
                "openai-codex-responses" if base.ends_with("/codex/responses") => base,
                "openai-codex-responses" if base.ends_with("/codex") => format!("{base}/responses"),
                "openai-codex-responses" => format!("{base}/codex/responses"),
                "ollama-chat" => format!("{base}/api/chat"),
                _ => format!("{base}/chat/completions"),
            }
        }
    };
    headers
        .entry("content-type".into())
        .or_insert_with(|| "application/json".into());
    let override_headers = Headers::from(headers.into_iter().collect::<Vec<_>>());
    Ok(Target {
        service: ServiceTarget {
            // Unused by genai under RequestOverride, but must parse as a URL.
            endpoint: Endpoint::from_owned(url.clone()),
            auth: AuthData::RequestOverride {
                url,
                headers: override_headers,
            },
            model: iden,
        },
        extra_headers: None,
    })
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()))
}

fn vertex_location() -> String {
    env_first(&[
        "GOOGLE_VERTEX_LOCATION",
        "GOOGLE_CLOUD_LOCATION",
        "VERTEX_LOCATION",
    ])
    .unwrap_or_else(|| "global".into())
}

fn vertex_host(location: &str) -> String {
    if location == "global" {
        "aiplatform.googleapis.com".into()
    } else {
        format!("{location}-aiplatform.googleapis.com")
    }
}

fn vertex_project() -> Result<String, String> {
    env_first(&["GOOGLE_CLOUD_PROJECT", "GCP_PROJECT", "GCLOUD_PROJECT"])
        .ok_or_else(|| "Vertex AI requires a project: set GOOGLE_CLOUD_PROJECT".into())
}

/// Catalog Vertex URLs carry `{location}`/`{project}` placeholders.
fn substitute_google_placeholders(base: &str) -> Result<String, String> {
    if !base.contains('{') {
        return Ok(base.to_string());
    }
    let location = vertex_location();
    let mut out = base
        .replace(
            "{location}-aiplatform.googleapis.com",
            &vertex_host(&location),
        )
        .replace("{location}", &location);
    if out.contains("{project}") {
        out = out.replace("{project}", &vertex_project()?);
    }
    Ok(out)
}

/// Vertex URL prefix: API keys use the project-less express endpoint, OAuth tokens the project path.
fn vertex_prefix(api_key: bool) -> Result<String, String> {
    let location = vertex_location();
    let host = vertex_host(&location);
    if api_key {
        return Ok(format!("https://{host}/v1"));
    }
    Ok(format!(
        "https://{host}/v1/projects/{}/locations/{location}",
        vertex_project()?
    ))
}

fn azure_base_from_env() -> Result<String, String> {
    if let Some(base) = env_first(&["AZURE_OPENAI_BASE_URL"]) {
        return Ok(base.trim_end_matches('/').to_string());
    }
    env_first(&["AZURE_OPENAI_RESOURCE_NAME"])
        .map(|r| format!("https://{r}.openai.azure.com/openai/v1"))
        .ok_or_else(|| {
            "Azure OpenAI needs AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME".into()
        })
}

// region: history transform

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
/// - drops assistant messages left empty.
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
    out
}

fn message_timestamp(m: &Message) -> i64 {
    match m {
        Message::User { timestamp, .. }
        | Message::Assistant { timestamp, .. }
        | Message::ToolResult { timestamp, .. } => *timestamp,
    }
}

// endregion

// region: ChatRequest / ChatOptions

fn cache_control(ttl: CacheTtl) -> CacheControl {
    match ttl {
        CacheTtl::Short => CacheControl::Ephemeral5m,
        CacheTtl::Long => CacheControl::Ephemeral1h,
    }
}

fn image(mime_type: &str, data: &str) -> ContentPart {
    ContentPart::Binary(Binary::from_base64(
        mime_type.to_string(),
        data.to_string(),
        None,
    ))
}

/// Bridge inserted where a host forbids a user message right after tool results.
const TOOL_RESULT_BRIDGE: &str = "I have processed the tool results.";

pub(crate) fn chat_request(
    model: &Model,
    compat: &Compat,
    kind: AdapterKind,
    ctx: &Context,
    opts: &StreamOptions,
) -> ChatRequest {
    let anthropic = model.api == "anthropic-messages";
    let completions = matches!(kind, AdapterKind::OpenAI | AdapterKind::OpenRouter);
    let accepts_images = model.input.iter().any(|i| i == "image");
    let mut req = ChatRequest::default();
    let mut messages: Vec<ChatMessage> = Vec::new();

    // Responses carries the system prompt as top-level `instructions` (required by Codex);
    // most Chat Completions hosts accept a single system message only.
    if kind == AdapterKind::OpenAIResp
        || (completions && !compat.multi_system && ctx.system.len() > 1)
    {
        let system = ctx
            .system
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        if kind == AdapterKind::OpenAIResp {
            req.system = (!system.is_empty()).then_some(system);
        } else {
            messages.push(ChatMessage::system(system));
        }
    } else {
        for block in &ctx.system {
            let mut m = ChatMessage::system(block.text.clone());
            if let Some(ttl) = block.cache {
                m = m.with_options(cache_control(ttl));
            }
            messages.push(m);
        }
    }

    let image_part = |mime_type: &str, data: &str| {
        if accepts_images {
            image(mime_type, data)
        } else {
            ContentPart::Text("[image omitted: this model does not accept images]".into())
        }
    };
    let push_user = |messages: &mut Vec<ChatMessage>, parts: Vec<ContentPart>| {
        if compat.assistant_after_tool_result
            && messages.last().is_some_and(|m| m.role == ChatRole::Tool)
        {
            messages.push(ChatMessage::assistant(TOOL_RESULT_BRIDGE));
        }
        messages.push(ChatMessage::user(MessageContent::from_iter(parts)));
    };

    let history = transform_messages(&ctx.messages, model, compat);
    let mut i = 0;
    while i < history.len() {
        match &history[i] {
            Message::User { content, .. } => {
                let parts: Vec<ContentPart> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(ContentPart::Text(text.clone())),
                        Content::Image { mime_type, data } => Some(image_part(mime_type, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    push_user(&mut messages, parts);
                }
                i += 1;
            }
            Message::Assistant { content, .. } => {
                messages.push(ChatMessage::assistant(assistant_parts(
                    content, model, compat, kind,
                )));
                i += 1;
            }
            Message::ToolResult { .. } => {
                // Consecutive results form one tool turn (Anthropic needs them in a single user message).
                let mut parts = Vec::new();
                let mut images = Vec::new();
                while let Some(Message::ToolResult {
                    tool_call_id,
                    tool_name,
                    content,
                    is_error,
                    ..
                }) = history.get(i)
                {
                    let text = content
                        .iter()
                        .filter_map(|c| match c {
                            Content::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if anthropic {
                        let mut blocks = vec![json!({"type": "text", "text": text})];
                        for c in content {
                            if let Content::Image { mime_type, data } = c {
                                blocks.push(json!({"type": "image", "source": {"type": "base64", "media_type": mime_type, "data": data}}));
                            }
                        }
                        let mut block = json!({"type": "tool_result", "tool_use_id": tool_call_id, "content": blocks});
                        if *is_error {
                            block["is_error"] = json!(true);
                        }
                        parts.push(ContentPart::from_custom(block, None));
                    } else {
                        parts.push(ContentPart::ToolResponse(ToolResponse {
                            call_id: tool_call_id.clone(),
                            fn_name: Some(tool_name.clone()),
                            content: text,
                        }));
                        images.extend(content.iter().filter_map(|c| match c {
                            Content::Image { mime_type, data } => Some(image_part(mime_type, data)),
                            _ => None,
                        }));
                    }
                    i += 1;
                }
                messages.push(ChatMessage::new(
                    ChatRole::Tool,
                    MessageContent::from_iter(parts),
                ));
                // Most wires only take text tool output; images follow as a user message.
                if !images.is_empty() {
                    let mut user = vec![ContentPart::Text(
                        "Images from the tool results above:".into(),
                    )];
                    user.extend(images);
                    push_user(&mut messages, user);
                }
            }
        }
    }

    if let (Some(ttl), Some(last)) = (opts.message_cache, messages.last_mut()) {
        last.options = Some(cache_control(ttl).into());
    }
    req.messages = messages;

    if !ctx.tools.is_empty() {
        let mut tools = ctx.tools.clone();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        req.tools = Some(
            tools
                .into_iter()
                .map(|t| {
                    Tool::new(t.name)
                        .with_description(t.description)
                        .with_schema(t.parameters)
                })
                .collect(),
        );
    }
    req
}

/// OpenRouter `reasoning_details` entries are stored verbatim (JSON) in a thinking block's signature.
fn reasoning_detail(sig: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(sig).ok()?;
    v.get("type")?
        .as_str()?
        .starts_with("reasoning.")
        .then_some(v)
}

fn assistant_parts(
    content: &[Content],
    model: &Model,
    compat: &Compat,
    kind: AdapterKind,
) -> MessageContent {
    let anthropic = model.api == "anthropic-messages";
    let mut parts = Vec::new();
    for c in content {
        match c {
            Content::Thinking {
                signature: Some(sig),
                redacted: true,
                ..
            } => {
                if anthropic {
                    parts.push(ContentPart::from_custom(
                        json!({"type": "redacted_thinking", "data": sig}),
                        None,
                    ));
                }
            }
            Content::Thinking {
                signature: Some(sig),
                ..
            } if kind == AdapterKind::OpenRouter && reasoning_detail(sig).is_some() => {
                parts.push(ContentPart::from_custom(
                    reasoning_detail(sig).unwrap_or_default(),
                    None,
                ));
            }
            Content::Thinking {
                thinking,
                signature,
                ..
            } => match (signature, anthropic) {
                // Anthropic pairs each signature with its text, even when the text is empty.
                (Some(sig), true) => {
                    parts.push(ContentPart::ThoughtSignature(sig.clone()));
                    parts.push(ContentPart::ReasoningContent(thinking.clone()));
                }
                // Unsigned thinking cannot be replayed to Anthropic.
                (None, true) => {}
                (sig, false) => {
                    if let Some(sig) = sig {
                        parts.push(ContentPart::ThoughtSignature(sig.clone()));
                    }
                    if !thinking.is_empty() {
                        parts.push(ContentPart::ReasoningContent(thinking.clone()));
                    }
                }
            },
            Content::Text { text } => parts.push(ContentPart::Text(text.clone())),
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
            Content::Image { .. } => {}
        }
    }
    // Thinking-mode hosts validate that replayed turns carry `reasoning_content`.
    let has_calls = content
        .iter()
        .any(|c| matches!(c, Content::ToolCall { .. }));
    let needs_reasoning =
        compat.reasoning_all_turns || (compat.reasoning_for_tool_calls && has_calls);
    if needs_reasoning
        && !parts
            .iter()
            .any(|p| matches!(p, ContentPart::ReasoningContent(_)))
    {
        let placeholder = if compat.synthetic_reasoning { "." } else { "" };
        parts.push(ContentPart::ReasoningContent(placeholder.into()));
    }
    MessageContent::from_iter(parts)
}

/// Chat Completions `messages` for hosts that need the tool `name` on tool results (Mistral family).
/// genai's OpenAI serializer never writes that field, so these requests replace genai's `messages`
/// through `extra_body`. Reasoning is not replayed: these hosts reject `reasoning_content`.
fn completions_messages_with_tool_names(req: &ChatRequest) -> Value {
    let mut out = Vec::new();
    for m in &req.messages {
        let texts = || {
            m.content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        match m.role {
            ChatRole::System => out.push(json!({"role": "system", "content": texts()})),
            ChatRole::User => {
                if m.content.iter().all(|p| matches!(p, ContentPart::Text(_))) {
                    out.push(json!({"role": "user", "content": texts()}));
                } else {
                    let parts: Vec<Value> = m
                        .content
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::Text(t) => Some(json!({"type": "text", "text": t})),
                            ContentPart::Binary(b) => Some(json!({"type": "image_url", "image_url": {"url": b.clone().into_url()}})),
                            _ => None,
                        })
                        .collect();
                    out.push(json!({"role": "user", "content": parts}));
                }
            }
            ChatRole::Assistant => {
                let mut msg = json!({"role": "assistant", "content": texts()});
                let calls: Vec<Value> = m
                    .content
                    .tool_calls()
                    .into_iter()
                    .map(|c| json!({"id": c.call_id, "type": "function", "function": {"name": c.fn_name, "arguments": c.fn_arguments.to_string()}}))
                    .collect();
                if !calls.is_empty() {
                    msg["tool_calls"] = json!(calls);
                }
                out.push(msg);
            }
            ChatRole::Tool => {
                for p in m.content.iter() {
                    if let ContentPart::ToolResponse(r) = p {
                        out.push(json!({"role": "tool", "tool_call_id": r.call_id, "name": r.fn_name, "content": r.content}));
                    }
                }
            }
        }
    }
    Value::Array(out)
}

/// Output cap when the caller sets none: the model's own limit, capped so one turn cannot run away.
pub(crate) fn default_max_tokens(model: &Model) -> u32 {
    match model.max_tokens {
        0 => 8_192,
        n => n.min(32_000) as u32,
    }
}

pub(crate) fn chat_options(
    model: &Model,
    compat: &Compat,
    kind: AdapterKind,
    req: &ChatRequest,
    opts: &StreamOptions,
    extra_headers: Option<Headers>,
) -> ChatOptions {
    let mut o = ChatOptions::default()
        .with_capture_usage(!compat.no_stream_usage)
        .with_capture_content(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(model.reasoning);
    let mut extra = serde_json::Map::new();
    let completions = matches!(kind, AdapterKind::OpenAI | AdapterKind::OpenRouter);

    // Anthropic rejects requests without max_tokens, so it ignores `omit_max_tokens`.
    if !compat.omit_max_tokens || model.api == "anthropic-messages" {
        let max = opts.max_tokens.unwrap_or_else(|| default_max_tokens(model));
        match &compat.max_tokens_field {
            Some(field) if completions => {
                extra.insert(field.clone(), json!(max));
            }
            _ => o = o.with_max_tokens(max),
        }
    }
    if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
        o = o.with_temperature(t as f64);
    }
    if compat.tool_result_name && completions {
        extra.insert("messages".into(), completions_messages_with_tool_names(req));
    }
    if let (true, Some(effort)) = (model.reasoning, opts.reasoning) {
        match compat.thinking_format.as_deref() {
            Some("qwen") | Some("qwen-chat-template") => {
                extra.insert("enable_thinking".into(), json!(true));
            }
            Some("zai") | Some("kimi") => {
                extra.insert("thinking".into(), json!({"type": "enabled"}));
            }
            _ => {
                o = o.with_reasoning_effort(match effort {
                    Effort::Low => ReasoningEffort::Low,
                    Effort::Medium => ReasoningEffort::Medium,
                    Effort::High => ReasoningEffort::High,
                })
            }
        }
    }
    let cache_key_ok = kind == AdapterKind::OpenAIResp
        || kind == AdapterKind::OpenRouter
        || (kind == AdapterKind::OpenAI && model.provider == "openai");
    if let (true, Some(session)) = (cache_key_ok, &opts.session_id) {
        o = o.with_prompt_cache_key(session.clone());
    }
    if !extra.is_empty() {
        o = o.with_extra_body(Value::Object(extra));
    }
    if let Some(h) = extra_headers {
        o = o.with_extra_headers(h);
    }
    o
}

// endregion
