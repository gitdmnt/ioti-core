//! OWNER: RouterCore. genai-backed `Llm`: wire-API -> AdapterKind mapping, message conversion, retries, metrics.

mod convert;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{Future, StreamExt, stream};
use genai::chat::{
    ChatOptions, ChatRequest, ChatStreamEvent, ContentPart, StopReason as GenaiStop, StreamEnd,
};
use genai::{Client, ServiceTarget};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use crate::auth::{ResolvedAuth, request_headers};
use crate::catalog::Compat;
use crate::{
    AuthStore, Catalog, Content, Context, Cost, Event, EventStream, Llm, Model, RequestMetrics,
    StopReason, StreamOptions, SystemBlock, Usage,
};

const MAX_RETRIES: u32 = 3;
/// Longest provider-requested wait we honor; longer ones fail fast.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

pub struct Router {
    pub catalog: Arc<Catalog>,
    pub auth: Arc<AuthStore>,
    client: Client,
}

impl Router {
    pub fn new(catalog: Arc<Catalog>, auth: Arc<AuthStore>) -> anyhow::Result<Self> {
        Ok(Self {
            catalog,
            auth,
            client: Client::builder().build()?,
        })
    }
}

impl Llm for Router {
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
        let auth = self.auth.clone();
        let auth_model = model.clone();
        let resolve = async move { auth.resolve(&auth_model).await };
        let compat = self.catalog.compat(model);
        drive(produce(
            self.client.clone(),
            model.clone(),
            compat,
            ctx.clone(),
            opts.clone(),
            resolve,
        ))
    }
}

/// Runs `producer` inline while the returned stream is polled (no spawn, so no runtime needed at call time).
fn drive<F>(producer: impl FnOnce(UnboundedSender<Event>) -> F) -> EventStream
where
    F: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = unbounded_channel();
    let mut fut = Some(Box::pin(producer(tx)));
    Box::pin(stream::poll_fn(move |cx| {
        if let Some(f) = fut.as_mut()
            && f.as_mut().poll(cx).is_ready()
        {
            fut = None;
        }
        rx.poll_recv(cx)
    }))
}

fn produce<R>(
    client: Client,
    model: Model,
    compat: Compat,
    ctx: Context,
    opts: StreamOptions,
    resolve: R,
) -> impl FnOnce(UnboundedSender<Event>) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
where
    R: Future<Output = anyhow::Result<ResolvedAuth>> + Send + 'static,
{
    move |tx| {
        Box::pin(async move {
            let started = Instant::now();
            let mut run = Run {
                tx,
                model,
                started,
                metrics: RequestMetrics::default(),
                response: Arc::default(),
            };
            run.send(Event::Start);
            let cancel = opts.cancel.clone();
            let auth = match with_cancel(&cancel, resolve).await {
                None => {
                    return run.fail(
                        Vec::new(),
                        Usage::default(),
                        StopReason::Aborted,
                        "aborted".into(),
                    );
                }
                Some(Err(e)) => {
                    return run.fail(
                        Vec::new(),
                        Usage::default(),
                        StopReason::Error,
                        format!("{e:#}"),
                    );
                }
                Some(Ok(a)) => a,
            };
            if run.model.api == "google-gemini-cli" {
                let mut inner = crate::gemini_cli::stream(&run.model, &ctx, &opts, auth);
                while let Some(ev) = inner.next().await {
                    if !matches!(ev, Event::Start) {
                        run.send(ev);
                    }
                }
                return;
            }
            run.genai(&client, &compat, ctx, &opts, auth).await;
        })
    }
}

async fn with_cancel<F: Future>(cancel: &Option<CancellationToken>, f: F) -> Option<F::Output> {
    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => None,
            out = f => Some(out),
        },
        None => Some(f.await),
    }
}

/// Applies credential-specific shaping (Claude OAuth system prefix and tool-name prefix) to a copy of the context.
fn shape_context(mut ctx: Context, auth: &ResolvedAuth) -> Context {
    if let Some(prefix) = &auth.system_prefix {
        ctx.system.insert(
            0,
            SystemBlock {
                text: prefix.clone(),
                cache: None,
            },
        );
    }
    if let Some(prefix) = &auth.tool_prefix {
        for tool in &mut ctx.tools {
            tool.name = format!("{prefix}{}", tool.name);
        }
        for msg in &mut ctx.messages {
            match msg {
                crate::Message::Assistant { content, .. } => {
                    for c in content {
                        if let Content::ToolCall { name, .. } = c {
                            *name = format!("{prefix}{name}");
                        }
                    }
                }
                crate::Message::ToolResult { tool_name, .. } => {
                    *tool_name = format!("{prefix}{tool_name}")
                }
                crate::Message::User { .. } => {}
            }
        }
    }
    ctx
}

struct Run {
    tx: UnboundedSender<Event>,
    model: Model,
    started: Instant,
    metrics: RequestMetrics,
    /// Status and normalized rate limits of the latest HTTP response, set by genai's `on_response` hook.
    response: Arc<Mutex<Option<ResponseHead>>>,
}

/// HTTP status and normalized rate-limit headers of one response.
type ResponseHead = (u16, BTreeMap<String, String>);

/// One streamed assistant message being assembled; indices into `content` are the event indices.
#[derive(Default)]
struct Acc {
    content: Vec<Content>,
    /// tool call id -> content index
    tools: HashMap<String, usize>,
    /// raw argument text per tool content index
    args: HashMap<usize, String>,
    last_tool: Option<usize>,
}

enum Attempt {
    Done,
    /// Failed before any content was streamed; may be retried.
    Retry {
        error: String,
        retry_after: Option<Duration>,
    },
}

impl Run {
    fn send(&self, ev: Event) {
        // A dropped receiver means the caller lost interest; nothing else to do.
        let _ = self.tx.send(ev);
    }

    fn assistant(
        &self,
        content: Vec<Content>,
        usage: Usage,
        stop_reason: StopReason,
        error: Option<String>,
    ) -> crate::Message {
        crate::Message::Assistant {
            content,
            provider: self.model.provider.clone(),
            model: self.model.id.clone(),
            api: self.model.api.clone(),
            usage,
            stop_reason,
            error,
            timestamp: now_ms(),
        }
    }

    fn fail(
        &mut self,
        content: Vec<Content>,
        usage: Usage,
        stop_reason: StopReason,
        error: String,
    ) {
        self.absorb_response();
        self.metrics.duration_ms = self.started.elapsed().as_millis() as u64;
        let message = self.assistant(content, usage, stop_reason, Some(error));
        let metrics = std::mem::take(&mut self.metrics);
        self.send(Event::Error { message, metrics });
    }

    /// Moves the latest HTTP response status and rate limits into the metrics.
    fn absorb_response(&mut self) {
        let Some((status, limits)) = self.response.lock().unwrap().take() else {
            return;
        };
        self.metrics.http_status = Some(status);
        if !limits.is_empty() {
            self.metrics.rate_limit = limits;
        }
    }

    async fn genai(
        &mut self,
        client: &Client,
        compat: &Compat,
        ctx: Context,
        opts: &StreamOptions,
        mut auth: ResolvedAuth,
    ) {
        for (k, v) in request_headers(&self.model, &ctx, opts) {
            auth.headers.insert(k, v);
        }
        let ctx = shape_context(ctx, &auth);
        let target = match convert::target(&self.model, compat, &auth) {
            Ok(t) => t,
            Err(e) => return self.fail(Vec::new(), Usage::default(), StopReason::Error, e),
        };
        let kind = target.service.model.adapter_kind;
        let req = convert::chat_request(&self.model, compat, kind, &ctx, opts);
        let response = self.response.clone();
        let options = convert::chat_options(
            &self.model,
            compat,
            kind,
            &req,
            opts,
            target.extra_headers.clone(),
        )
        .with_on_response(move |status, headers| {
            let limits = rate_limit_headers(&header_map(headers), now_ms());
            *response.lock().unwrap() = Some((status.as_u16(), limits));
        });
        let tool_prefix = auth.tool_prefix.as_deref().unwrap_or("");

        loop {
            let attempt = self
                .attempt(
                    client,
                    &target.service,
                    &req,
                    &options,
                    &opts.cancel,
                    tool_prefix,
                )
                .await;
            let Attempt::Retry { error, retry_after } = attempt else {
                return;
            };
            if self.metrics.retries >= MAX_RETRIES
                || retry_after.is_some_and(|d| d > MAX_RETRY_AFTER)
            {
                return self.fail(Vec::new(), Usage::default(), StopReason::Error, error);
            }
            let delay = retry_after.unwrap_or(Duration::from_secs(1 << self.metrics.retries));
            self.metrics.retries += 1;
            tracing::warn!(model = %self.model.id, retries = self.metrics.retries, ?delay, "retrying: {error}");
            if with_cancel(&opts.cancel, tokio::time::sleep(delay))
                .await
                .is_none()
            {
                return self.fail(
                    Vec::new(),
                    Usage::default(),
                    StopReason::Aborted,
                    "aborted".into(),
                );
            }
        }
    }

    async fn attempt(
        &mut self,
        client: &Client,
        target: &ServiceTarget,
        req: &ChatRequest,
        options: &ChatOptions,
        cancel: &Option<CancellationToken>,
        tool_prefix: &str,
    ) -> Attempt {
        let attempt_started = Instant::now();
        let mut acc = Acc::default();
        let call = client.exec_chat_stream(target.clone(), req.clone(), Some(options));
        let response = match with_cancel(cancel, call).await {
            None => {
                self.fail(
                    Vec::new(),
                    Usage::default(),
                    StopReason::Aborted,
                    "aborted".into(),
                );
                return Attempt::Done;
            }
            Some(Err(e)) => return self.on_error(&e, acc),
            Some(Ok(r)) => r,
        };
        let mut events = response.stream;
        loop {
            let Some(next) = with_cancel(cancel, events.next()).await else {
                self.fail(
                    acc.content,
                    Usage::default(),
                    StopReason::Aborted,
                    "aborted".into(),
                );
                return Attempt::Done;
            };
            let ev = match next {
                None => {
                    self.fail(
                        acc.content,
                        Usage::default(),
                        StopReason::Error,
                        "stream ended without a final event".into(),
                    );
                    return Attempt::Done;
                }
                Some(Err(e)) => return self.on_error(&e, acc),
                Some(Ok(ev)) => ev,
            };
            let had_content = !acc.content.is_empty();
            match ev {
                ChatStreamEvent::Start | ChatStreamEvent::Heartbeat => {}
                ChatStreamEvent::Chunk(c) => self.text(&mut acc, c.content),
                ChatStreamEvent::ReasoningChunk(c) => self.thinking(&mut acc, c.content),
                ChatStreamEvent::ThoughtSignatureChunk(c) => signature(&mut acc, c.content),
                ChatStreamEvent::ToolCallChunk(c) => {
                    self.tool_chunk(&mut acc, c.tool_call, tool_prefix)
                }
                ChatStreamEvent::End(end) => {
                    self.finish(acc, end, tool_prefix);
                    return Attempt::Done;
                }
            }
            if !had_content && !acc.content.is_empty() && self.metrics.ttft_ms.is_none() {
                self.metrics.ttft_ms = Some(attempt_started.elapsed().as_millis() as u64);
            }
        }
    }

    /// Errors before any content are retryable when transient; later ones end the stream with what we have.
    fn on_error(&mut self, e: &genai::Error, acc: Acc) -> Attempt {
        self.absorb_response();
        let (status, headers) = http_failure(e);
        // Mid-stream failures after a 200 carry no status: they count as transport errors.
        self.metrics.http_status = status;
        let error = e.to_string();
        if acc.content.is_empty() && is_transient(e, status) {
            return Attempt::Retry {
                error,
                retry_after: retry_after(&headers),
            };
        }
        self.fail(acc.content, Usage::default(), StopReason::Error, error);
        Attempt::Done
    }

    fn text(&self, acc: &mut Acc, delta: String) {
        if delta.is_empty() {
            return;
        }
        match acc.content.last_mut() {
            Some(Content::Text { text }) => text.push_str(&delta),
            _ => acc.content.push(Content::Text {
                text: delta.clone(),
            }),
        }
        self.send(Event::TextDelta {
            index: acc.content.len() - 1,
            delta,
        });
    }

    fn thinking(&self, acc: &mut Acc, delta: String) {
        if delta.is_empty() {
            return;
        }
        match acc.content.last_mut() {
            Some(Content::Thinking {
                thinking,
                signature: None,
                redacted: false,
            }) => thinking.push_str(&delta),
            _ => acc.content.push(Content::Thinking {
                thinking: delta.clone(),
                signature: None,
                redacted: false,
            }),
        }
        self.send(Event::ThinkingDelta {
            index: acc.content.len() - 1,
            delta,
        });
    }

    fn tool_chunk(&self, acc: &mut Acc, call: genai::chat::ToolCall, prefix: &str) {
        let index = match acc.tools.get(&call.call_id) {
            Some(&i) => i,
            None if call.call_id.is_empty() && acc.last_tool.is_some() => acc.last_tool.unwrap(),
            None => {
                let name = strip_prefix(&call.fn_name, prefix);
                acc.content.push(Content::ToolCall {
                    id: call.call_id.clone(),
                    name: name.clone(),
                    arguments: Value::Null,
                });
                let i = acc.content.len() - 1;
                acc.tools.insert(call.call_id.clone(), i);
                acc.last_tool = Some(i);
                self.send(Event::ToolCallStart {
                    index: i,
                    id: call.call_id,
                    name,
                });
                i
            }
        };
        let full = match call.fn_arguments {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let prev = acc.args.entry(index).or_default();
        let delta = match full.strip_prefix(prev.as_str()) {
            Some(rest) => rest.to_string(),
            // Not a continuation (e.g. a complete call after partial deltas): the full text replaces it.
            None => full.clone(),
        };
        *prev = full;
        if !delta.is_empty() {
            self.send(Event::ToolCallDelta { index, delta });
        }
    }

    fn finish(&mut self, mut acc: Acc, end: StreamEnd, prefix: &str) {
        let captured_calls: HashMap<String, Value> = end
            .captured_tool_calls()
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.call_id.clone(), c.fn_arguments.clone()))
            .collect();
        let mut tool_indices: Vec<usize> = acc.tools.values().copied().collect();
        tool_indices.sort_unstable();
        for &i in &tool_indices {
            let Content::ToolCall {
                id,
                name,
                arguments,
            } = &mut acc.content[i]
            else {
                continue;
            };
            let raw = acc.args.get(&i).map(String::as_str).unwrap_or("");
            *arguments = match captured_calls.get(id.as_str()) {
                Some(Value::String(s)) => parse_args(s),
                Some(Value::Null) | None => parse_args(raw),
                Some(v) => v.clone(),
            };
            let ev = Event::ToolCallEnd {
                index: i,
                id: id.clone(),
                name: strip_prefix(name, prefix),
                arguments: arguments.clone(),
            };
            self.send(ev);
        }

        // Signed/redacted thought blocks genai only reports at the end (Responses encrypted reasoning,
        // Anthropic redacted_thinking, OpenRouter reasoning_details) are appended so streamed indices stay valid.
        if let Some(captured) = &end.captured_content {
            for part in captured.iter() {
                match part {
                    ContentPart::ThoughtSignature(sig) if !has_signature(&acc.content, sig) => {
                        acc.content.push(Content::Thinking {
                            thinking: String::new(),
                            signature: Some(sig.clone()),
                            redacted: false,
                        });
                    }
                    ContentPart::Custom(custom) if custom.typ() == Some("redacted_thinking") => {
                        if let Some(data) = custom.data().get("data").and_then(Value::as_str)
                            && !has_signature(&acc.content, data)
                        {
                            acc.content.push(Content::Thinking {
                                thinking: String::new(),
                                signature: Some(data.into()),
                                redacted: true,
                            });
                        }
                    }
                    // OpenRouter needs its reasoning_details back verbatim; kept as JSON in the signature.
                    ContentPart::Custom(custom)
                        if custom.typ().is_some_and(|t| t.starts_with("reasoning.")) =>
                    {
                        let detail = custom.data().to_string();
                        if !has_signature(&acc.content, &detail) {
                            acc.content.push(Content::Thinking {
                                thinking: String::new(),
                                signature: Some(detail),
                                redacted: false,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        let usage = usage(&self.model, end.captured_usage.as_ref());
        let has_tools = !tool_indices.is_empty();
        let stop_reason = match end.captured_stop_reason {
            Some(GenaiStop::MaxTokens(_)) => StopReason::Length,
            _ if has_tools => StopReason::ToolUse,
            _ => StopReason::Stop,
        };
        self.absorb_response();
        self.metrics.duration_ms = self.started.elapsed().as_millis() as u64;
        let message = self.assistant(acc.content, usage, stop_reason, None);
        let metrics = std::mem::take(&mut self.metrics);
        self.send(Event::Done { message, metrics });
    }
}

fn signature(acc: &mut Acc, sig: String) {
    if sig.is_empty() || has_signature(&acc.content, &sig) {
        return;
    }
    match acc.content.last_mut() {
        Some(Content::Thinking {
            signature: slot @ None,
            redacted: false,
            ..
        }) => *slot = Some(sig),
        _ => acc.content.push(Content::Thinking {
            thinking: String::new(),
            signature: Some(sig),
            redacted: false,
        }),
    }
}

fn has_signature(content: &[Content], sig: &str) -> bool {
    content
        .iter()
        .any(|c| matches!(c, Content::Thinking { signature: Some(s), .. } if s == sig))
}

fn strip_prefix(name: &str, prefix: &str) -> String {
    name.strip_prefix(prefix).unwrap_or(name).to_string()
}

fn parse_args(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn usage(model: &Model, u: Option<&genai::chat::Usage>) -> Usage {
    let Some(u) = u else { return Usage::default() };
    let details = u.prompt_tokens_details.as_ref();
    let cache_read = details.and_then(|d| d.cached_tokens).unwrap_or(0).max(0) as u64;
    let cache_write = details
        .and_then(|d| d.cache_creation_tokens)
        .unwrap_or(0)
        .max(0) as u64;
    let write_1h = details
        .and_then(|d| d.cache_creation_details.as_ref())
        .and_then(|d| d.ephemeral_1h_tokens)
        .unwrap_or(0)
        .max(0) as u64;
    let prompt = u.prompt_tokens.unwrap_or(0).max(0) as u64;
    let mut usage = Usage {
        input: prompt.saturating_sub(cache_read + cache_write),
        output: u.completion_tokens.unwrap_or(0).max(0) as u64,
        cache_read,
        cache_write,
        cost: Cost::default(),
    };
    usage.cost = cost(model, &usage, write_1h);
    usage
}

/// USD cost from `Model::cost` (USD per million tokens). 1h cache writes bill at 2x input (Anthropic).
pub fn cost(model: &Model, usage: &Usage, cache_write_1h: u64) -> Cost {
    let rate = model.cost;
    let per = |r: f64, n: u64| r * n as f64 / 1_000_000.0;
    let write_1h = cache_write_1h.min(usage.cache_write);
    let mut c = Cost {
        input: per(rate.input, usage.input),
        output: per(rate.output, usage.output),
        cache_read: per(rate.cache_read, usage.cache_read),
        cache_write: per(rate.cache_write, usage.cache_write - write_1h)
            + per(rate.input * 2.0, write_1h),
        total: 0.0,
    };
    c.total = c.input + c.output + c.cache_read + c.cache_write;
    c
}

/// Status and response headers of an HTTP failure, looking through genai's stream error wrapper.
fn http_failure(e: &genai::Error) -> (Option<u16>, BTreeMap<String, String>) {
    let inner = match e {
        genai::Error::WebStream { error, .. } => error.downcast_ref::<genai::Error>(),
        _ => None,
    };
    let e = inner.unwrap_or(e);
    let headers = e.headers().map(header_map).unwrap_or_default();
    (e.status().map(|s| s.as_u16()), headers)
}

/// Header names are lowercase in `HeaderMap`; non-UTF-8 values are dropped.
fn header_map(h: &reqwest::header::HeaderMap) -> BTreeMap<String, String> {
    h.iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect()
}

fn is_transient(e: &genai::Error, status: Option<u16>) -> bool {
    match status {
        Some(s) => matches!(s, 408 | 409 | 425 | 429 | 500..=599),
        // No HTTP response at all: connection/transport failure.
        None => matches!(
            e,
            genai::Error::WebStream { .. } | genai::Error::WebModelCall { .. }
        ),
    }
}

fn retry_after(headers: &BTreeMap<String, String>) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        return Some(Duration::from_millis(ms.max(0.0) as u64));
    }
    let secs = headers.get("retry-after")?.trim().parse::<f64>().ok()?;
    Some(Duration::from_millis((secs.max(0.0) * 1000.0) as u64))
}

/// Normalizes provider rate-limit headers to `<resource>-<field>`: resource is `requests`, `tokens`,
/// `input-tokens` or `output-tokens`; field is `limit`/`remaining` (integers) or `reset` (unix ms).
/// Anthropic is `anthropic-ratelimit-<resource>-<field>`, OpenAI/Groq/xAI `x-ratelimit-<field>-<resource>`,
/// OpenRouter `x-ratelimit-<field>` (requests). Other keys (e.g. Anthropic `unified-*`) are dropped.
fn rate_limit_headers(headers: &BTreeMap<String, String>, now: i64) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        let Some(rest) = ["x-ratelimit-", "anthropic-ratelimit-", "ratelimit-"]
            .iter()
            .find_map(|p| k.strip_prefix(p))
        else {
            continue;
        };
        let (resource, field) = match rest.split_once('-') {
            Some((field @ ("limit" | "remaining" | "reset"), resource)) => (resource, field),
            Some(_) => match rest.rsplit_once('-') {
                Some(pair) => pair,
                None => continue,
            },
            None => ("requests", rest),
        };
        if !matches!(
            resource,
            "requests" | "tokens" | "input-tokens" | "output-tokens"
        ) {
            continue;
        }
        let v = v.trim();
        let value = match field {
            "limit" | "remaining" => v
                .parse::<u64>()
                .ok()
                .or_else(|| {
                    v.parse::<f64>()
                        .ok()
                        .filter(|n| *n >= 0.0)
                        .map(|n| n as u64)
                })
                .map(|n| n.to_string()),
            "reset" => reset_ms(v, now).map(|ms| ms.to_string()),
            _ => None,
        };
        if let Some(value) = value {
            out.insert(format!("{resource}-{field}"), value);
        }
    }
    out
}

/// Reset time as unix ms from an RFC 3339 timestamp (Anthropic), a Go-style duration such as
/// `6m0s` or `20ms` (OpenAI, Groq), or a bare number: epoch ms (OpenRouter), epoch seconds, or seconds from now.
fn reset_ms(v: &str, now: i64) -> Option<i64> {
    if let Ok(n) = v.parse::<f64>() {
        return Some(match n {
            n if n >= 1e12 => n as i64,
            n if n >= 1e9 => (n * 1000.0) as i64,
            n => now + (n.max(0.0) * 1000.0) as i64,
        });
    }
    if v.contains('T') {
        return rfc3339_ms(v);
    }
    let mut total = 0.0;
    let mut rest = v;
    while !rest.is_empty() {
        let num_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let unit_end = rest[num_end..]
            .find(|c: char| c.is_ascii_digit())
            .map_or(rest.len(), |i| num_end + i);
        let n: f64 = rest[..num_end].parse().ok()?;
        let unit_ms = match &rest[num_end..unit_end] {
            "ms" => 1.0,
            "s" => 1e3,
            "m" => 60e3,
            "h" => 3600e3,
            _ => return None,
        };
        total += n * unit_ms;
        rest = &rest[unit_end..];
    }
    Some(now + total as i64)
}

/// `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` to unix ms.
fn rfc3339_ms(v: &str) -> Option<i64> {
    let (date, time) = v.split_once(['T', 't'])?;
    let mut d = date.splitn(3, '-').map(str::parse::<i64>);
    let (y, mo, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (clock, offset_min) = match time.strip_suffix(['Z', 'z']) {
        Some(clock) => (clock, 0),
        None => {
            let (clock, off) = time.split_at(time.rfind(['+', '-'])?);
            let (h, m) = off[1..].split_once(':')?;
            let min = h.parse::<i64>().ok()? * 60 + m.parse::<i64>().ok()?;
            (clock, if off.starts_with('-') { -min } else { min })
        }
    };
    let mut t = clock.splitn(3, ':');
    let (h, mi) = (
        t.next()?.parse::<i64>().ok()?,
        t.next()?.parse::<i64>().ok()?,
    );
    let secs: f64 = t.next()?.parse().ok()?;
    // Days since the epoch (Howard Hinnant's days_from_civil).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(
        (days * 86_400 + h * 3600 + mi * 60 - offset_min * 60) * 1000
            + (secs * 1000.0).round() as i64,
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
