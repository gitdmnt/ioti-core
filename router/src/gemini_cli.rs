//! OWNER: RouterAuth. cloudcode-pa adapter for `api == "google-gemini-cli"` (Antigravity, configured models;
//! omp keeps the API id after dropping the Gemini CLI provider in 19.1.0); genai cannot send it.
//! Ported from omp `providers/google-gemini-cli.ts` and the needed parts of `google-shared.ts`.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use futures::{Future, StreamExt, stream};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use crate::auth::ResolvedAuth;
use crate::auth::oauth::{now_ms, truncate, uuid_v4};
use crate::catalog::Compat;
use crate::thinking::{self, Plan, ThinkingMode};
use crate::{
    Content, Context, Cost, Event, EventStream, Message, Model, RequestMetrics, StopReason,
    StreamOptions, Usage,
};

const DEFAULT_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
const ANTIGRAVITY_DAILY: &str = "https://daily-cloudcode-pa.googleapis.com";
const ANTIGRAVITY_SANDBOX: &str = "https://daily-cloudcode-pa.sandbox.googleapis.com";
const MAX_RETRIES: u32 = 3;
const BASE_DELAY: Duration = Duration::from_secs(1);
/// Longest provider-requested wait honored before failing.
const RETRY_BUDGET: Duration = Duration::from_secs(300);
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
const CLAUDE_MAX_OUTPUT: u64 = 64_000;

/// JSON Schema keywords Cloud Code Assist's legacy `parameters` field rejects.
const UNSUPPORTED_SCHEMA_KEYS: &[&str] = &[
    "$schema",
    "$id",
    "$anchor",
    "$ref",
    "$defs",
    "$dynamicRef",
    "$dynamicAnchor",
    "$comment",
    "definitions",
    "examples",
    "prefixItems",
    "unevaluatedProperties",
    "unevaluatedItems",
    "patternProperties",
    "additionalProperties",
    "propertyNames",
    "minItems",
    "maxItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "additionalItems",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "pattern",
    "format",
    "contentEncoding",
    "contentMediaType",
    "contentSchema",
    "dependencies",
    "dependentSchemas",
    "dependentRequired",
    "x-mcp-header",
    "deprecated",
    "readOnly",
    "writeOnly",
    "nullable",
    "not",
];

pub fn stream(
    model: &Model,
    compat: &Compat,
    ctx: &Context,
    opts: &StreamOptions,
    auth: ResolvedAuth,
) -> EventStream {
    let req = Request::new(model, compat, ctx, opts, auth);
    let (tx, mut rx) = unbounded_channel();
    let mut fut = Some(Box::pin(req.run(tx)));
    // Polled inline with the returned stream, so no runtime is needed at call time.
    Box::pin(stream::poll_fn(move |cx| {
        if let Some(f) = fut.as_mut()
            && f.as_mut().poll(cx).is_ready()
        {
            fut = None;
        }
        rx.poll_recv(cx)
    }))
}

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
});

fn is_antigravity(model: &Model) -> bool {
    model.provider == "google-antigravity"
}

fn is_claude(model: &Model) -> bool {
    model.id.contains("claude")
}

/// Gemini major version from ids like `gemini-3.1-pro-preview`.
fn gemini_major(model: &Model) -> Option<u32> {
    let rest = model.id.strip_prefix("gemini-")?;
    rest.split(['.', '-']).next()?.parse().ok()
}

struct Request {
    model: Model,
    body: String,
    headers: Vec<(String, String)>,
    endpoints: Vec<String>,
    cancel: Option<CancellationToken>,
    auth_error: Option<String>,
}

impl Request {
    fn new(
        model: &Model,
        compat: &Compat,
        ctx: &Context,
        opts: &StreamOptions,
        auth: ResolvedAuth,
    ) -> Self {
        let antigravity = is_antigravity(model);
        let mut headers = Vec::new();
        let mut auth_error = None;
        match &auth.bearer {
            Some(token) => headers.push(("Authorization".to_string(), format!("Bearer {token}"))),
            None => {
                auth_error = Some(format!(
                    "{} requires an OAuth login; log in in Settings",
                    model.provider
                ));
            }
        }
        let project = auth.project_id.clone().unwrap_or_default();
        if project.is_empty() && auth_error.is_none() {
            auth_error = Some(format!(
                "{} credentials have no Cloud Code Assist project; log in again",
                model.provider
            ));
        }
        headers.push(("Content-Type".into(), "application/json".into()));
        if !antigravity {
            headers.push(("Accept".into(), "text/event-stream".into()));
        }
        if is_claude(model) && model.reasoning && !model.id.contains("-5") {
            headers.push((
                "anthropic-beta".into(),
                "interleaved-thinking-2025-05-14".into(),
            ));
        }
        headers.extend(auth.headers);
        let base = auth
            .base_url
            .clone()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| model.base_url.clone());
        let base = base.trim_end_matches('/').to_string();
        let endpoints = if antigravity
            && (base.is_empty() || base == ANTIGRAVITY_DAILY || base == ANTIGRAVITY_SANDBOX)
        {
            vec![
                ANTIGRAVITY_DAILY.to_string(),
                ANTIGRAVITY_SANDBOX.to_string(),
            ]
        } else if base.is_empty() {
            vec![DEFAULT_ENDPOINT.to_string()]
        } else {
            vec![base]
        };
        Self {
            model: model.clone(),
            body: build_request(model, compat, ctx, opts, &project).to_string(),
            headers,
            endpoints,
            cancel: opts.cancel.clone(),
            auth_error,
        }
    }

    async fn run(self, tx: UnboundedSender<Event>) {
        let started = Instant::now();
        let mut acc = Acc::new(tx);
        acc.send(Event::Start);
        let result = match self.auth_error.clone() {
            Some(e) => Err(Failure::Error(e)),
            None => match &self.cancel {
                Some(token) => tokio::select! {
                    biased;
                    _ = token.cancelled() => Err(Failure::Aborted),
                    r = self.attempt(&mut acc) => r,
                },
                None => self.attempt(&mut acc).await,
            },
        };
        acc.metrics.duration_ms = started.elapsed().as_millis() as u64;
        acc.metrics.ttft_ms = acc
            .first_token
            .map(|t| t.duration_since(started).as_millis() as u64);
        let result = result.and_then(|()| acc.check_complete());
        acc.usage.cost = cost(&self.model, &acc.usage);
        let (stop, error) = match result {
            Ok(()) => (acc.stop, None),
            Err(Failure::Aborted) => (StopReason::Aborted, Some("aborted".to_string())),
            Err(Failure::Error(e)) => (StopReason::Error, Some(e)),
        };
        let message = Message::Assistant {
            content: std::mem::take(&mut acc.content),
            provider: self.model.provider.clone(),
            model: self.model.id.clone(),
            api: self.model.api.clone(),
            usage: acc.usage,
            stop_reason: stop,
            error: error.clone(),
            timestamp: now_ms(),
        };
        let metrics = std::mem::take(&mut acc.metrics);
        acc.send(if error.is_some() {
            Event::Error { message, metrics }
        } else {
            Event::Done { message, metrics }
        });
    }

    async fn attempt(&self, acc: &mut Acc) -> Result<(), Failure> {
        for (i, endpoint) in self.endpoints.iter().enumerate() {
            let last = i + 1 == self.endpoints.len();
            let url = format!("{endpoint}/v1internal:streamGenerateContent?alt=sse");
            let resp = match self
                .post(&url, if last { MAX_RETRIES } else { 0 }, &mut acc.metrics)
                .await
            {
                Ok(r) => r,
                Err(_) if !last => continue,
                Err(e) => return Err(e),
            };
            let status = resp.status().as_u16();
            acc.metrics.http_status = Some(status);
            if !resp.status().is_success() {
                if !last && is_transient(status) {
                    continue;
                }
                let text = resp.text().await.unwrap_or_default();
                return Err(Failure::Error(format!(
                    "Cloud Code Assist API error ({status}): {}",
                    truncate(&error_message(&text), 2000)
                )));
            }
            return acc.read_sse(resp).await;
        }
        Err(Failure::Error("no Cloud Code Assist endpoint".into()))
    }

    /// POST with retries on transient statuses and network errors, honoring retry-after.
    async fn post(
        &self,
        url: &str,
        retries: u32,
        metrics: &mut RequestMetrics,
    ) -> Result<reqwest::Response, Failure> {
        let mut attempt = 0;
        loop {
            let mut req = HTTP.post(url).body(self.body.clone());
            for (k, v) in &self.headers {
                req = req.header(k, v);
            }
            let backoff = BASE_DELAY * 2u32.pow(attempt);
            let delay = match req.send().await {
                Ok(resp) if is_transient(resp.status().as_u16()) && attempt < retries => {
                    let header_delay = retry_after_header(resp.headers());
                    let text = resp.text().await.unwrap_or_default();
                    header_delay
                        .or_else(|| retry_delay_from_body(&text))
                        .unwrap_or(backoff)
                }
                Ok(resp) => return Ok(resp),
                Err(_) if attempt < retries => backoff,
                Err(e) => {
                    return Err(Failure::Error(format!(
                        "Cloud Code Assist request failed: {e}"
                    )));
                }
            };
            if delay > RETRY_BUDGET {
                return Err(Failure::Error(format!(
                    "Cloud Code Assist rate limit: retry in {}s exceeds the retry budget",
                    delay.as_secs()
                )));
            }
            tokio::time::sleep(delay).await;
            attempt += 1;
            metrics.retries += 1;
        }
    }
}

enum Failure {
    Error(String),
    Aborted,
}

fn is_transient(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = headers.get("retry-after")?.to_str().ok()?;
    v.trim()
        .parse::<f64>()
        .ok()
        .filter(|s| *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// Google `RetryInfo.retryDelay` ("34s", "0.5s") or "Please retry in 12.3s" / "…in 500ms".
fn retry_delay_from_body(text: &str) -> Option<Duration> {
    let v: Value = serde_json::from_str(text).ok()?;
    let details = v.pointer("/error/details").and_then(Value::as_array);
    if let Some(d) = details
        .into_iter()
        .flatten()
        .find_map(|d| d.get("retryDelay")?.as_str())
    {
        return parse_duration(d);
    }
    let msg = v.pointer("/error/message")?.as_str()?;
    let idx = msg.find("retry in ")?;
    parse_duration(
        msg[idx + 9..]
            .split_whitespace()
            .next()?
            .trim_end_matches(['.', ',']),
    )
}

fn parse_duration(s: &str) -> Option<Duration> {
    if let Some(ms) = s.strip_suffix("ms") {
        return ms
            .parse::<f64>()
            .ok()
            .map(|m| Duration::from_secs_f64(m / 1000.0));
    }
    s.strip_suffix('s')?
        .parse::<f64>()
        .ok()
        .filter(|v| *v >= 0.0)
        .map(Duration::from_secs_f64)
}

fn error_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.pointer("/error/message")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| text.to_string())
}

fn cost(model: &Model, u: &Usage) -> Cost {
    let c = &model.cost;
    let input = u.input as f64 * c.input / 1e6;
    let output = u.output as f64 * c.output / 1e6;
    let cache_read = u.cache_read as f64 * c.cache_read / 1e6;
    let cache_write = u.cache_write as f64 * c.cache_write / 1e6;
    Cost {
        input,
        output,
        cache_read,
        cache_write,
        total: input + output + cache_read + cache_write,
    }
}

#[derive(PartialEq)]
enum Open {
    None,
    Text,
    Thinking,
}

/// Accumulates the assistant message while emitting events.
struct Acc {
    tx: UnboundedSender<Event>,
    content: Vec<Content>,
    open: Open,
    usage: Usage,
    stop: StopReason,
    saw_finish: bool,
    finish_error: Option<String>,
    first_token: Option<Instant>,
    metrics: RequestMetrics,
    generated_ids: u32,
}

impl Acc {
    fn new(tx: UnboundedSender<Event>) -> Self {
        Self {
            tx,
            content: Vec::new(),
            open: Open::None,
            usage: Usage::default(),
            stop: StopReason::Stop,
            saw_finish: false,
            finish_error: None,
            first_token: None,
            metrics: RequestMetrics::default(),
            generated_ids: 0,
        }
    }

    fn send(&self, ev: Event) {
        let _ = self.tx.send(ev);
    }

    async fn read_sse(&mut self, resp: reqwest::Response) -> Result<(), Failure> {
        let mut body = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut data = String::new();
        loop {
            let chunk = body.next().await;
            let eof = chunk.is_none();
            match chunk {
                Some(Ok(bytes)) => buf.extend_from_slice(&bytes),
                Some(Err(e)) => {
                    return Err(Failure::Error(format!(
                        "Cloud Code Assist stream failed: {e}"
                    )));
                }
                None => buf.push(b'\n'),
            }
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\n', '\r']);
                if let Some(rest) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
                } else if line.is_empty() && !data.is_empty() {
                    self.on_data(&std::mem::take(&mut data))?;
                }
            }
            if eof {
                if !data.is_empty() {
                    self.on_data(&std::mem::take(&mut data))?;
                }
                return Ok(());
            }
        }
    }

    fn on_data(&mut self, data: &str) -> Result<(), Failure> {
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        self.on_chunk(&chunk)
    }

    fn on_chunk(&mut self, chunk: &Value) -> Result<(), Failure> {
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let status = err
                .get("status")
                .and_then(Value::as_str)
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            return Err(Failure::Error(format!(
                "Cloud Code Assist stream error: {msg}{status}"
            )));
        }
        let Some(resp) = chunk.get("response") else {
            return Ok(());
        };
        let candidate = resp.pointer("/candidates/0");
        if candidate.is_none()
            && let Some(reason) = resp
                .pointer("/promptFeedback/blockReason")
                .and_then(Value::as_str)
        {
            let detail = resp
                .pointer("/promptFeedback/blockReasonMessage")
                .and_then(Value::as_str);
            return Err(Failure::Error(format!(
                "Request blocked by Google ({reason}){}",
                detail.map(|d| format!(": {d}")).unwrap_or_default()
            )));
        }
        if let Some(parts) = candidate
            .and_then(|c| c.pointer("/content/parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                self.on_part(part);
            }
        }
        if let Some(reason) = candidate
            .and_then(|c| c.get("finishReason"))
            .and_then(Value::as_str)
        {
            self.saw_finish = true;
            let mapped = match reason {
                "STOP" => StopReason::Stop,
                "MAX_TOKENS" | "CONTINUATION" => StopReason::Length,
                _ => StopReason::Error,
            };
            let has_call = self
                .content
                .iter()
                .any(|c| matches!(c, Content::ToolCall { .. }));
            if mapped != StopReason::Error && has_call {
                self.stop = StopReason::ToolUse;
            } else {
                self.stop = mapped;
                if mapped == StopReason::Error {
                    self.finish_error =
                        Some(format!("Generation failed with finish reason: {reason}"));
                }
            }
        }
        if let Some(u) = resp.get("usageMetadata") {
            self.usage = map_usage(u);
        }
        Ok(())
    }

    fn on_part(&mut self, part: &Value) {
        let text = part.get("text").and_then(Value::as_str).unwrap_or("");
        let sig = part
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(fc) = part.get("functionCall") {
            self.on_call(fc, sig);
        } else if part.get("thought").and_then(Value::as_bool) == Some(true) {
            if !text.is_empty() || sig.is_some() {
                self.thinking(text, sig);
            }
        } else if !text.is_empty() {
            self.text(text);
        }
    }

    fn mark_token(&mut self) {
        self.first_token.get_or_insert_with(Instant::now);
    }

    fn text(&mut self, delta: &str) {
        self.mark_token();
        if self.open != Open::Text {
            self.content.push(Content::Text {
                text: String::new(),
            });
            self.open = Open::Text;
        }
        let index = self.content.len() - 1;
        if let Some(Content::Text { text }) = self.content.last_mut() {
            text.push_str(delta);
        }
        self.send(Event::TextDelta {
            index,
            delta: delta.to_string(),
        });
    }

    fn thinking(&mut self, delta: &str, sig: Option<&str>) {
        self.mark_token();
        if self.open != Open::Thinking {
            self.content.push(Content::Thinking {
                thinking: String::new(),
                signature: None,
                redacted: false,
            });
            self.open = Open::Thinking;
        }
        let index = self.content.len() - 1;
        if let Some(Content::Thinking {
            thinking,
            signature,
            ..
        }) = self.content.last_mut()
        {
            thinking.push_str(delta);
            if let Some(s) = sig {
                *signature = Some(s.to_string());
            }
        }
        if !delta.is_empty() {
            self.send(Event::ThinkingDelta {
                index,
                delta: delta.to_string(),
            });
        }
    }

    fn on_call(&mut self, fc: &Value, sig: Option<&str>) {
        self.mark_token();
        self.open = Open::None;
        let name = fc
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let arguments = fc
            .get("args")
            .cloned()
            .filter(|a| !a.is_null())
            .unwrap_or_else(|| json!({}));
        let provided = fc.get("id").and_then(Value::as_str).filter(|id| {
            !id.is_empty()
                && !self
                    .content
                    .iter()
                    .any(|c| matches!(c, Content::ToolCall { id: other, .. } if other == id))
        });
        let id = match provided {
            Some(id) => id.to_string(),
            None => {
                self.generated_ids += 1;
                format!(
                    "{}_{}_{}",
                    if name.is_empty() { "tool" } else { &name },
                    now_ms(),
                    self.generated_ids
                )
            }
        };
        // A signed call is stored with a signature-only thinking block right before it (see `convert_messages`).
        if let Some(s) = sig {
            self.content.push(Content::Thinking {
                thinking: String::new(),
                signature: Some(s.to_string()),
                redacted: false,
            });
        }
        self.content.push(Content::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        });
        let index = self.content.len() - 1;
        self.send(Event::ToolCallStart {
            index,
            id: id.clone(),
            name: name.clone(),
        });
        self.send(Event::ToolCallDelta {
            index,
            delta: arguments.to_string(),
        });
        self.send(Event::ToolCallEnd {
            index,
            id,
            name,
            arguments,
        });
    }

    fn check_complete(&self) -> Result<(), Failure> {
        if let Some(e) = &self.finish_error {
            return Err(Failure::Error(e.clone()));
        }
        let meaningful = self.content.iter().any(|c| match c {
            Content::Text { text } => !text.trim().is_empty(),
            Content::ToolCall { .. } | Content::Image { .. } => true,
            Content::Thinking { .. } => false,
        });
        if !meaningful && self.stop == StopReason::Stop {
            let thought_only = self
                .content
                .iter()
                .any(|c| matches!(c, Content::Thinking { .. }));
            return Err(Failure::Error(if thought_only {
                "Cloud Code Assist returned a thought-only response without final output".into()
            } else {
                "Cloud Code Assist returned an empty response".into()
            }));
        }
        if !self.saw_finish {
            return Err(Failure::Error(
                "Cloud Code Assist stream ended without a finish reason (connection dropped or response truncated)".into(),
            ));
        }
        Ok(())
    }
}

/// `input + cache_read` = prompt tokens; thoughts count as output.
fn map_usage(m: &Value) -> Usage {
    let n = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0);
    let candidates = n("candidatesTokenCount");
    let thoughts = n("thoughtsTokenCount");
    let total = n("totalTokenCount");
    let prompt = match n("promptTokenCount") {
        0 => total.saturating_sub(candidates + thoughts),
        p => p,
    };
    let cache_read = n("cachedContentTokenCount").min(prompt);
    Usage {
        input: prompt - cache_read,
        output: candidates + thoughts,
        cache_read,
        cache_write: 0,
        cost: Cost::default(),
    }
}

/// Builds the `{project, model, request}` envelope.
pub(crate) fn build_request(
    model: &Model,
    compat: &Compat,
    ctx: &Context,
    opts: &StreamOptions,
    project: &str,
) -> Value {
    let antigravity = is_antigravity(model);
    let claude = is_claude(model);
    let mut request = Map::new();
    let mut contents = convert_messages(model, ctx);

    let mut gen_config = Map::new();
    if let (Some(t), false) = (opts.temperature, compat.no_sampling) {
        gen_config.insert("temperature".into(), json!(t));
    }
    let mut max_tokens = opts.max_tokens.map(u64::from);
    if antigravity && claude {
        max_tokens = Some(
            max_tokens
                .unwrap_or(model.max_tokens)
                .min(CLAUDE_MAX_OUTPUT),
        );
    }
    let mut plan = Plan::new(model, compat, opts);
    let mut thinking = plan.as_ref().filter(|p| !p.is_off()).and_then(|plan| {
        let (max, thinking) = thinking_config(model, plan, max_tokens)?;
        max_tokens = Some(match (antigravity && claude, max) {
            (true, m) => m.min(CLAUDE_MAX_OUTPUT),
            (false, m) => m,
        });
        Some(thinking)
    });
    // Off, or a budget that leaves no answer: omp's thinking-off path, routed to the `off` id.
    if let (None, Some(p)) = (&thinking, &plan) {
        let off = p.off();
        thinking = thinking::google_off(&off.thinking, false);
        plan = Some(off);
    }
    if let Some(m) = max_tokens {
        gen_config.insert("maxOutputTokens".into(), json!(m));
    }
    if let Some(mut thinking) = thinking {
        // Claude requires max output above the thinking budget.
        if let (Some(m), true, Some(budget)) = (
            max_tokens,
            claude,
            thinking.get("thinkingBudget").and_then(Value::as_u64),
        ) {
            thinking["thinkingBudget"] = json!(budget.min(m.saturating_sub(1024).max(1024)));
        }
        gen_config.insert("thinkingConfig".into(), thinking);
    }
    // Levels routed to their own upstream id (`gemini-3-pro-high`, `claude-sonnet-4-5-thinking`, ...).
    let wire_model = match &plan {
        Some(p) if p.is_off() || gen_config.contains_key("thinkingConfig") => {
            p.routed_model().unwrap_or(&model.id)
        }
        _ => &model.id,
    };

    let system: Vec<Value> = ctx
        .system
        .iter()
        .filter(|b| !b.text.is_empty())
        .map(|b| json!({ "text": b.text }))
        .collect();
    if !system.is_empty() {
        let mut si = Map::new();
        if antigravity {
            si.insert("role".into(), json!("user"));
        }
        si.insert("parts".into(), Value::Array(system));
        request.insert("systemInstruction".into(), Value::Object(si));
    }

    if !ctx.tools.is_empty() {
        let legacy = antigravity || claude;
        let decls: Vec<Value> = ctx
            .tools
            .iter()
            .map(|t| {
                if legacy {
                    json!({ "name": t.name, "description": t.description, "parameters": sanitize_schema(&t.parameters) })
                } else {
                    json!({ "name": t.name, "description": t.description, "parametersJsonSchema": t.parameters })
                }
            })
            .collect();
        request.insert("tools".into(), json!([{ "functionDeclarations": decls }]));
    }
    // Antigravity's native client always sends VALIDATED (Claude routes even without tools).
    if antigravity && (!ctx.tools.is_empty() || claude) {
        request.insert(
            "toolConfig".into(),
            json!({ "functionCallingConfig": { "mode": "VALIDATED" } }),
        );
    }

    if !antigravity {
        request.insert(
            "contents".into(),
            Value::Array(std::mem::take(&mut contents)),
        );
        if !gen_config.is_empty() {
            request.insert("generationConfig".into(), Value::Object(gen_config));
        }
        if let Some(id) = &opts.session_id {
            request.insert("sessionId".into(), json!(id));
        }
        return json!({ "project": project, "model": wire_model, "request": request });
    }

    // Antigravity envelope mirroring the `antigravity/hub` client (no per-conversation state kept here).
    let agent_id = uuid_v4();
    let trajectory_id = uuid_v4();
    let step = ctx.messages.len().max(1);
    let non_gemini = !model.id.starts_with("gemini");
    let mut labels = Map::new();
    labels.insert("cascade_id".into(), json!(agent_id));
    labels.insert("last_step_index".into(), json!((step - 1).to_string()));
    labels.insert("request_id".into(), json!(format!("{trajectory_id}-0")));
    labels.insert("root_cascade_id".into(), json!(agent_id));
    labels.insert("trajectory_id".into(), json!(trajectory_id));
    labels.insert("used_claude".into(), json!(claude.to_string()));
    labels.insert("used_claude_conservative".into(), json!(claude.to_string()));
    labels.insert(
        "used_non_gemini_model".into(),
        json!(non_gemini.to_string()),
    );
    request.insert("contents".into(), Value::Array(contents));
    request.insert("labels".into(), Value::Object(labels));
    if !gen_config.is_empty() {
        request.insert("generationConfig".into(), Value::Object(gen_config));
    }
    request.insert("sessionId".into(), json!(antigravity_session_id(ctx)));
    json!({
        "project": project,
        "requestId": format!("agent/{agent_id}/{}/{trajectory_id}/{step}", now_ms()),
        "request": request,
        "model": wire_model,
        "userAgent": "antigravity",
    })
}

/// omp `mapOptionsForApi` (google-gemini-cli): `maxOutputTokens` with the thinking headroom on top (the
/// caller's cap, else the model's) and `thinkingConfig`. Level models send `thinkingLevel`; budget models
/// the catalog's budget for the level, else the Gemini default, shrunk to leave an answer. None when no
/// budget fits.
fn thinking_config(model: &Model, plan: &Plan, max_tokens: Option<u64>) -> Option<(u64, Value)> {
    let base = max_tokens.unwrap_or(model.max_tokens);
    let budget = match plan.catalog_budget() {
        Some(b) if b > 0 => b as u64,
        _ => thinking::google_budget(plan.effort),
    };
    let max = thinking::with_headroom(base, model, budget);
    if plan.thinking.mode == ThinkingMode::GoogleLevel {
        let config = json!({"includeThoughts": true, "thinkingLevel": plan.google_level()});
        return Some((max, config));
    }
    let budget = match max <= budget {
        true => max.saturating_sub(thinking::MIN_OUTPUT_TOKENS),
        false => budget,
    };
    (budget > 0).then(|| {
        (
            max,
            json!({"includeThoughts": true, "thinkingBudget": budget}),
        )
    })
}

/// Negative signed decimal derived from the first user text (stable per conversation), else random.
fn antigravity_session_id(ctx: &Context) -> String {
    let first_text = ctx.messages.iter().find_map(|m| match m {
        Message::User { content, .. } => content.iter().find_map(|c| match c {
            Content::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        }),
        _ => None,
    });
    let bytes: [u8; 8] = match first_text {
        Some(t) => Sha256::digest(t.as_bytes())[..8]
            .try_into()
            .unwrap_or_default(),
        None => {
            let mut b = [0u8; 8];
            rand::fill(&mut b[..]);
            b
        }
    };
    format!("-{}", u64::from_be_bytes(bytes) & (u64::MAX >> 1))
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

/// Our messages -> Gemini `contents`.
pub(crate) fn convert_messages(model: &Model, ctx: &Context) -> Vec<Value> {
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
                let images: Vec<Value> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Image { mime_type, data } if supports_images => {
                            Some(image_part(mime_type, data))
                        }
                        _ => None,
                    })
                    .collect();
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
                    value = "(see attached image)".into();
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
                    pending_images.push(json!({ "text": "Tool result image:" }));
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

/// Reduces a JSON Schema to the subset Cloud Code Assist's legacy `parameters` field accepts.
pub(crate) fn sanitize_schema(schema: &Value) -> Value {
    let Value::Object(obj) = schema else {
        return json!({ "type": "object", "properties": {} });
    };
    let mut out = Map::new();
    // Combiners collapse to their first non-null branch (merged over the remaining keys).
    for key in ["anyOf", "oneOf"] {
        if let Some(branch) = obj.get(key).and_then(Value::as_array).and_then(|b| {
            b.iter()
                .find(|s| s.get("type").and_then(Value::as_str) != Some("null"))
        }) && let Value::Object(b) = sanitize_schema(branch)
        {
            out.extend(b);
        }
    }
    if let Some(all) = obj.get("allOf").and_then(Value::as_array) {
        let mut props = Map::new();
        let mut required: Vec<Value> = Vec::new();
        for s in all {
            if let Value::Object(b) = sanitize_schema(s) {
                if let Some(Value::Object(p)) = b.get("properties") {
                    props.extend(p.clone());
                }
                if let Some(Value::Array(r)) = b.get("required") {
                    required.extend(r.iter().cloned());
                }
                for (k, v) in b {
                    if k != "properties" && k != "required" {
                        out.insert(k, v);
                    }
                }
            }
        }
        if !props.is_empty() {
            out.insert("properties".into(), Value::Object(props));
        }
        if !required.is_empty() {
            out.insert("required".into(), Value::Array(required));
        }
    }
    for (k, v) in obj {
        if UNSUPPORTED_SCHEMA_KEYS.contains(&k.as_str())
            || matches!(k.as_str(), "anyOf" | "oneOf" | "allOf")
        {
            continue;
        }
        let v = match k.as_str() {
            "type" => match v {
                Value::Array(types) => types
                    .iter()
                    .find(|t| t.as_str() != Some("null"))
                    .cloned()
                    .unwrap_or(json!("string")),
                other => other.clone(),
            },
            "const" => {
                out.insert("enum".into(), json!([v]));
                continue;
            }
            "properties" => match v {
                Value::Object(props) => Value::Object(
                    props
                        .iter()
                        .map(|(name, s)| (name.clone(), sanitize_schema(s)))
                        .collect(),
                ),
                _ => continue,
            },
            "items" => sanitize_schema(v),
            _ => v.clone(),
        };
        out.insert(k.clone(), v);
    }
    if out.get("type").and_then(Value::as_str) == Some("object") && !out.contains_key("properties")
    {
        out.insert("properties".into(), json!({}));
    }
    if out.is_empty() {
        out.insert("type".into(), json!("object"));
        out.insert("properties".into(), json!({}));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests;
