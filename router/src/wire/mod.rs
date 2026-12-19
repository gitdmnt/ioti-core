//! OWNER: RouterCore. Hand-written wire layer: request building and stream decoding per protocol,
//! built directly from `crate` types. Bedrock (SigV4) is the only protocol still sent through genai.

mod anthropic;
pub(crate) mod audio;
mod bedrock;
mod completions;
pub(crate) mod endpoint;
mod google;
mod http;
pub(crate) mod images;
mod ollama;
mod responses;
#[cfg(test)]
mod responses_tests;
pub(crate) mod systemone;
#[cfg(test)]
mod thinking_tests;
mod transform;

#[cfg(test)]
pub(crate) use self::{
    completions::body as completions_body, endpoint::target, transform::transform_messages,
};

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::auth::ResolvedAuth;
use crate::catalog::Compat;
use crate::{
    Content, Context, Cost, Event, Model, RequestMetrics, StopReason, StreamOptions, Usage,
};

const MAX_RETRIES: u32 = 3;
/// Longest provider-requested wait we honor; longer ones fail fast.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Wire protocol of an omp API id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Anthropic,
    /// Chat Completions, including OpenRouter.
    Completions,
    /// Responses, including Azure and Codex.
    Responses,
    /// Gemini API and Vertex Gemini.
    Google,
    Ollama,
    Bedrock,
}

/// `antigravity-acp` is not listed: `crate::antigravity_cli` sends it.
pub(crate) fn protocol(api: &str) -> Option<Protocol> {
    Some(match api {
        "anthropic-messages" => Protocol::Anthropic,
        "openai-completions" | "openrouter" => Protocol::Completions,
        "openai-responses" | "azure-openai-responses" | "openai-codex-responses" => {
            Protocol::Responses
        }
        "google-generative-ai" | "google-vertex" => Protocol::Google,
        "ollama-chat" => Protocol::Ollama,
        "bedrock-converse-stream" => Protocol::Bedrock,
        _ => return None,
    })
}

/// One HTTP request of a protocol.
pub(crate) struct Request {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
    /// Newline-delimited JSON instead of server-sent events (Ollama).
    pub ndjson: bool,
}

/// Data of one SSE event (event names are redundant with the payload `type`) or one NDJSON line.
pub(crate) struct Frame {
    pub data: String,
}

/// A failure reported inside a stream.
pub(crate) struct StreamError {
    pub message: String,
    /// Transient (overloaded, rate limited): retried when nothing was streamed yet.
    pub retryable: bool,
}

impl StreamError {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

/// Protocol-specific stream decoder; a fresh one is used per attempt.
pub(crate) trait Decoder: Send {
    fn frame(&mut self, frame: &Frame, acc: &mut Acc) -> Result<(), StreamError>;
    /// Called at end of body; errors when the stream stopped before its terminal event.
    fn end(&mut self, acc: &mut Acc) -> Result<(), StreamError>;
}

/// Token counts as reported, before cost.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Part of `cache_write` written with a 1h TTL (Anthropic bills it at 2x input).
    pub cache_write_1h: u64,
}

/// One streamed assistant message being assembled; indices into `content` are the event indices.
pub(crate) struct Acc {
    tx: UnboundedSender<Event>,
    pub content: Vec<Content>,
    /// Raw argument text per tool-call content index.
    args: HashMap<usize, String>,
    /// Arguments delivered as a complete value per tool-call content index.
    args_value: HashMap<usize, Value>,
    pub tokens: Tokens,
    pub reported_cost: Option<f64>,
    pub has_input_usage: bool,
    pub has_output_usage: bool,
    pub stop: Option<StopReason>,
    tool_prefix: String,
    started: Instant,
    pub ttft: Option<Duration>,
}

impl Acc {
    fn new(tx: UnboundedSender<Event>, tool_prefix: &str) -> Self {
        Self {
            tx,
            content: Vec::new(),
            args: HashMap::new(),
            args_value: HashMap::new(),
            tokens: Tokens::default(),
            reported_cost: None,
            has_input_usage: false,
            has_output_usage: false,
            stop: None,
            tool_prefix: tool_prefix.to_string(),
            started: Instant::now(),
            ttft: None,
        }
    }

    fn send(&self, ev: Event) {
        // A dropped receiver means the caller lost interest; nothing else to do.
        let _ = self.tx.send(ev);
    }

    fn push(&mut self, c: Content) -> usize {
        self.ttft.get_or_insert_with(|| self.started.elapsed());
        self.content.push(c);
        self.content.len() - 1
    }

    /// Starts a new block without emitting anything (deltas follow).
    pub fn begin(&mut self, c: Content) -> usize {
        self.push(c)
    }

    pub fn text_at(&mut self, index: usize, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(Content::Text { text }) = self.content.get_mut(index) {
            text.push_str(delta);
            self.send(Event::TextDelta {
                index,
                delta: delta.to_string(),
            });
        }
    }

    /// Appends to the trailing text block, starting one when the last block is something else.
    pub fn text(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let index = match self.content.last() {
            Some(Content::Text { .. }) => self.content.len() - 1,
            _ => self.push(Content::Text {
                text: String::new(),
            }),
        };
        self.text_at(index, delta);
    }

    pub fn thinking_at(&mut self, index: usize, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(Content::Thinking { thinking, .. }) = self.content.get_mut(index) {
            thinking.push_str(delta);
            self.send(Event::ThinkingDelta {
                index,
                delta: delta.to_string(),
            });
        }
    }

    /// Appends to the trailing unsigned thinking block, starting one otherwise.
    pub fn thinking(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let index = match self.content.last() {
            Some(Content::Thinking {
                signature: None,
                redacted: false,
                ..
            }) => self.content.len() - 1,
            _ => self.push(Content::Thinking {
                thinking: String::new(),
                signature: None,
                redacted: false,
            }),
        };
        self.thinking_at(index, delta);
    }

    /// Appends a signature fragment to a thinking block.
    pub fn signature_at(&mut self, index: usize, sig: &str) {
        if let Some(Content::Thinking { signature, .. }) = self.content.get_mut(index) {
            signature.get_or_insert_with(String::new).push_str(sig);
        }
    }

    /// A signature-only (opaque) thinking block, e.g. a Gemini call signature or encrypted reasoning.
    pub fn opaque_thinking(&mut self, signature: String, redacted: bool) -> usize {
        self.push(Content::Thinking {
            thinking: String::new(),
            signature: Some(signature),
            redacted,
        })
    }

    pub fn tool_start(&mut self, id: &str, name: &str) -> usize {
        let name = name
            .strip_prefix(&self.tool_prefix)
            .unwrap_or(name)
            .to_string();
        let index = self.push(Content::ToolCall {
            id: id.to_string(),
            name: name.clone(),
            arguments: Value::Null,
        });
        self.send(Event::ToolCallStart {
            index,
            id: id.to_string(),
            name,
        });
        index
    }

    pub fn tool_delta(&mut self, index: usize, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.args.entry(index).or_default().push_str(delta);
        self.send(Event::ToolCallDelta {
            index,
            delta: delta.to_string(),
        });
    }

    /// Complete arguments (Gemini, Ollama, or a Responses `done` item correcting truncated deltas).
    pub fn tool_args(&mut self, index: usize, args: Value) {
        if !self.args.contains_key(&index) {
            self.tool_delta(index, &args.to_string());
        }
        self.args_value.insert(index, args);
    }

    pub fn has_tool_calls(&self) -> bool {
        self.content
            .iter()
            .any(|c| matches!(c, Content::ToolCall { .. }))
    }

    /// Resolves tool arguments and emits `ToolCallEnd` for every call.
    fn finish_tools(&mut self) {
        for i in 0..self.content.len() {
            let parsed = match self.args_value.remove(&i) {
                Some(v) => v,
                None => parse_args(self.args.get(&i).map(String::as_str).unwrap_or("")),
            };
            let Content::ToolCall {
                id,
                name,
                arguments,
            } = &mut self.content[i]
            else {
                continue;
            };
            *arguments = parsed;
            let ev = Event::ToolCallEnd {
                index: i,
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            };
            self.send(ev);
        }
    }
}

fn parse_args(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// Emits the events of one request and records its metrics.
pub(crate) struct Run {
    pub tx: UnboundedSender<Event>,
    pub model: Model,
    pub started: Instant,
    pub metrics: RequestMetrics,
}

pub(crate) enum Attempt {
    Done,
    /// Failed before any content was streamed; may be retried.
    Retry {
        error: String,
        retry_after: Option<Duration>,
    },
}

impl Run {
    pub fn new(tx: UnboundedSender<Event>, model: Model) -> Self {
        Self {
            tx,
            model,
            started: Instant::now(),
            metrics: RequestMetrics::default(),
        }
    }

    pub fn send(&self, ev: Event) {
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

    pub fn fail(&mut self, content: Vec<Content>, stop_reason: StopReason, error: String) {
        self.metrics.duration_ms = self.started.elapsed().as_millis() as u64;
        let message = self.assistant(content, Usage::default(), stop_reason, Some(error));
        let metrics = std::mem::take(&mut self.metrics);
        self.send(Event::Error { message, metrics });
    }

    fn abort(&mut self, content: Vec<Content>) {
        self.fail(content, StopReason::Aborted, "aborted".into());
    }

    /// Ends the stream with `Done` built from the accumulator.
    fn done(&mut self, mut acc: Acc) {
        acc.finish_tools();
        let t = acc.tokens;
        let mut usage = Usage {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            cost: Cost::default(),
        };
        usage.cost = cost(&self.model, &usage, t.cache_write_1h);
        if !acc.has_input_usage {
            usage.cost.input = None;
            usage.cost.cache_read = None;
            usage.cost.cache_write = None;
            usage.cost.total = None;
        }
        if !acc.has_output_usage {
            usage.cost.output = None;
            usage.cost.total = None;
        }
        if self.model.api == "openrouter"
            && let Some(total) = acc.reported_cost
        {
            usage.cost = Cost {
                total: Some(total),
                ..Cost::default()
            };
        }
        if matches!(
            self.model.provider.as_str(),
            "github-copilot" | "commandcode" | "opencode-go"
        ) {
            usage.cost = Cost::default();
        }
        let stop_reason = match acc.stop {
            Some(StopReason::Length) => StopReason::Length,
            _ if acc.has_tool_calls() => StopReason::ToolUse,
            Some(s) => s,
            None => StopReason::Stop,
        };
        if let Some(ttft) = acc.ttft {
            self.metrics.ttft_ms = Some(ttft.as_millis() as u64);
        }
        self.metrics.duration_ms = self.started.elapsed().as_millis() as u64;
        let message = self.assistant(acc.content, usage, stop_reason, None);
        let metrics = std::mem::take(&mut self.metrics);
        self.send(Event::Done { message, metrics });
    }

    /// Ends an attempt that failed: retryable before any content, terminal otherwise.
    fn attempt_failed(
        &mut self,
        acc: Acc,
        error: StreamError,
        retry_after: Option<Duration>,
    ) -> Attempt {
        if acc.content.is_empty() && error.retryable {
            return Attempt::Retry {
                error: error.message,
                retry_after,
            };
        }
        if let Some(ttft) = acc.ttft {
            self.metrics.ttft_ms = Some(ttft.as_millis() as u64);
        }
        self.fail(acc.content, StopReason::Error, error.message);
        Attempt::Done
    }
}

pub(crate) async fn with_cancel<F: Future>(
    cancel: &Option<CancellationToken>,
    f: F,
) -> Option<F::Output> {
    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => None,
            out = f => Some(out),
        },
        None => Some(f.await),
    }
}

/// Sends one request on `model`'s wire protocol, retrying transient failures before the first token.
pub(crate) async fn stream(
    run: &mut Run,
    compat: &Compat,
    ctx: &Context,
    opts: &StreamOptions,
    auth: &ResolvedAuth,
) {
    let Some(proto) = protocol(&run.model.api) else {
        let api = run.model.api.clone();
        return run.fail(
            Vec::new(),
            StopReason::Error,
            format!("unsupported wire api: {api}"),
        );
    };
    let tool_prefix = auth.tool_prefix.clone().unwrap_or_default();
    let model = run.model.clone();
    let prepared = match proto {
        Protocol::Bedrock => None,
        _ => match build(proto, &model, compat, ctx, opts, auth) {
            Ok(req) => Some(req),
            Err(e) => return run.fail(Vec::new(), StopReason::Error, e),
        },
    };
    loop {
        let acc = Acc::new(run.tx.clone(), &tool_prefix);
        let attempt = match &prepared {
            Some(req) => {
                let decoder = decoder(proto, compat, &req.body);
                http_attempt(run, req, decoder, acc, &opts.cancel).await
            }
            None => bedrock::attempt(run, compat, ctx, opts, auth, acc).await,
        };
        let Attempt::Retry { error, retry_after } = attempt else {
            return;
        };
        if run.metrics.retries >= MAX_RETRIES || retry_after.is_some_and(|d| d > MAX_RETRY_AFTER) {
            return run.fail(Vec::new(), StopReason::Error, error);
        }
        let delay = retry_after.unwrap_or(Duration::from_secs(1 << run.metrics.retries));
        run.metrics.retries += 1;
        tracing::warn!(model = %run.model.id, retries = run.metrics.retries, ?delay, "retrying: {error}");
        if with_cancel(&opts.cancel, tokio::time::sleep(delay))
            .await
            .is_none()
        {
            return run.abort(Vec::new());
        }
    }
}

fn build(
    proto: Protocol,
    model: &Model,
    compat: &Compat,
    ctx: &Context,
    opts: &StreamOptions,
    auth: &ResolvedAuth,
) -> Result<Request, String> {
    let ep = endpoint::target(model, compat, auth)?;
    let mut body = match proto {
        Protocol::Anthropic => anthropic::body(model, compat, ctx, opts, ep.vertex_anthropic),
        Protocol::Completions => completions::body(model, compat, ctx, opts),
        Protocol::Responses => responses::body(model, compat, ctx, opts),
        Protocol::Google => google::body(model, compat, ctx, opts),
        Protocol::Ollama => ollama::body(model, compat, ctx, opts),
        Protocol::Bedrock => unreachable!("bedrock is sent through genai"),
    };
    let mut headers = ep.headers;
    if proto == Protocol::Anthropic {
        anthropic::add_binding_beta(&mut body, &mut headers, ep.vertex_anthropic);
    }
    Ok(Request {
        url: ep.url,
        headers,
        body,
        ndjson: proto == Protocol::Ollama,
    })
}

fn decoder(proto: Protocol, compat: &Compat, body: &Value) -> Box<dyn Decoder> {
    match proto {
        Protocol::Anthropic => Box::<anthropic::Stream>::default(),
        Protocol::Completions => Box::<completions::Stream>::default(),
        Protocol::Responses => Box::new(responses::Stream::new(
            compat.prefix_binding.then(|| responses::prefix_hash(body)),
        )),
        Protocol::Google => Box::<google::Stream>::default(),
        Protocol::Ollama => Box::<ollama::Stream>::default(),
        Protocol::Bedrock => unreachable!("bedrock is sent through genai"),
    }
}

async fn http_attempt(
    run: &mut Run,
    req: &Request,
    mut decoder: Box<dyn Decoder>,
    mut acc: Acc,
    cancel: &Option<CancellationToken>,
) -> Attempt {
    let Some(sent) = with_cancel(cancel, http::send(req)).await else {
        run.abort(Vec::new());
        return Attempt::Done;
    };
    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            run.metrics.http_status = None;
            return run.attempt_failed(
                acc,
                StreamError {
                    message: e,
                    retryable: true,
                },
                None,
            );
        }
    };
    let status = resp.status().as_u16();
    let headers = http::header_map(resp.headers());
    run.metrics.http_status = Some(status);
    let limits = rate_limit_headers(&headers, now_ms());
    if !limits.is_empty() {
        run.metrics.rate_limit = limits;
    }
    let mut quota = crate::quota::from_headers(&headers, now_ms());
    if !resp.status().is_success() {
        let body = with_cancel(cancel, resp.text()).await;
        let Some(body) = body else {
            run.abort(Vec::new());
            return Attempt::Done;
        };
        let body = body.unwrap_or_default();
        if status == 429 {
            crate::quota::apply_rejection(&mut quota, &body);
        }
        let error = usage_limit_error(status, &body, &quota);
        if !quota.is_empty() {
            run.metrics.quota = quota;
        }
        return run.attempt_failed(acc, error, retry_after(&headers));
    }
    if !quota.is_empty() {
        run.metrics.quota = quota;
    }

    let mut body = http::Frames::new(resp, req.ndjson);
    loop {
        let Some(next) = with_cancel(cancel, body.next()).await else {
            run.abort(acc.content);
            return Attempt::Done;
        };
        match next {
            Some(Ok(frame)) => {
                if let Err(e) = decoder.frame(&frame, &mut acc) {
                    return run.attempt_failed(acc, e, None);
                }
            }
            Some(Err(e)) => {
                // Transport failure after a 200 carries no status.
                run.metrics.http_status = None;
                let error = StreamError {
                    message: e,
                    retryable: true,
                };
                return run.attempt_failed(acc, error, None);
            }
            None => {
                return match decoder.end(&mut acc) {
                    Ok(()) => {
                        run.done(acc);
                        Attempt::Done
                    }
                    Err(e) => run.attempt_failed(acc, e, None),
                };
            }
        }
    }
}

/// A refused request; a subscription window at its limit is not retried (it reopens at `resets_at`).
fn usage_limit_error(status: u16, body: &str, quota: &[crate::quota::QuotaWindow]) -> StreamError {
    match crate::quota::limit_hit(quota).filter(|_| status == 429) {
        Some(w) => StreamError::fatal(format!(
            "HTTP {status}: usage limit reached ({} {}, resets {}): {body}",
            w.provider,
            w.window,
            w.resets_at
                .map_or_else(|| "at an unknown time".into(), crate::quota::fmt_iso),
        )),
        None => StreamError {
            message: format!("HTTP {status}: {body}"),
            retryable: is_transient(status),
        },
    }
}

fn is_transient(status: u16) -> bool {
    matches!(status, 408 | 409 | 425 | 429 | 500..=599)
}

/// USD cost from `Model::cost` (USD per million tokens). 1h cache writes bill at 2x input (Anthropic).
pub fn cost(model: &Model, usage: &Usage, cache_write_1h: u64) -> Cost {
    let prompt = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    let rate = crate::catalog::cost_for_prompt(model, prompt);
    let per = |r: f64, n: u64| (n == 0 || r > 0.0).then_some(r * n as f64 / 1_000_000.0);
    let write_1h = cache_write_1h.min(usage.cache_write);
    let input = per(rate.input, usage.input);
    let output = per(rate.output, usage.output);
    let cache_read = per(rate.cache_read, usage.cache_read);
    let cache_write = per(rate.cache_write, usage.cache_write - write_1h)
        .zip(per(rate.input * 2.0, write_1h))
        .map(|(a, b)| a + b);
    let total = input
        .zip(output)
        .zip(cache_read)
        .zip(cache_write)
        .map(|(((a, b), c), d)| a + b + c + d);
    Cost {
        input,
        output,
        cache_read,
        cache_write,
        total,
    }
}

pub(crate) fn retry_after(headers: &BTreeMap<String, String>) -> Option<Duration> {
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
pub(crate) fn rate_limit_headers(
    headers: &BTreeMap<String, String>,
    now: i64,
) -> BTreeMap<String, String> {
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

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Output cap when the caller sets none: the model's own limit, capped so one turn cannot run away.
pub(crate) fn default_max_tokens(model: &Model) -> u64 {
    match model.max_tokens {
        0 => 8_192,
        n => n.min(32_000),
    }
}

/// Model id a Chat Completions or Responses body sends (omp `applyWireModelIdTransform`): the level's id
/// (`thinking::wire_model_id`) in the host's wire form. ClinePass ids take `cline-pass/`; Fireworks and Fire
/// Pass ids take `accounts/fireworks/models/` or `accounts/fireworks/routers/`, with `p` for a dot between
/// digits (`glm-5.2-fast` is `accounts/fireworks/routers/glm-5p2-fast`).
pub(crate) fn wire_model(
    model: &Model,
    compat: &Compat,
    plan: Option<&crate::thinking::Plan>,
) -> String {
    let id = crate::thinking::wire_model_id(model, compat, plan);
    let fireworks = |prefix: &str| {
        let bare = id.strip_prefix(prefix).unwrap_or(id);
        let chars: Vec<char> = bare.chars().collect();
        let dotted = |i: usize| {
            chars[i] == '.'
                && i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(char::is_ascii_digit)
        };
        let bare: String = (0..chars.len())
            .map(|i| if dotted(i) { 'p' } else { chars[i] })
            .collect();
        format!("{prefix}{bare}")
    };
    match compat.wire_model_id_mode.as_deref() {
        Some("cline-pass") if id.starts_with("cline-pass/") => id.to_string(),
        Some("cline-pass") => format!("cline-pass/{id}"),
        Some("fireworks") => fireworks("accounts/fireworks/models/"),
        Some("firepass") => fireworks("accounts/fireworks/routers/"),
        _ => id.to_string(),
    }
}

/// Text of a message's text blocks joined with newlines.
pub(crate) fn joined_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn accepts_images(model: &Model) -> bool {
    model.input.iter().any(|i| i == "image")
}

pub(crate) const IMAGE_OMITTED: &str = "[image omitted: this model does not accept images]";

/// Tools sorted by name: providers serialize them first, so order changes bust the cache.
pub(crate) fn sorted_tools(ctx: &Context) -> Vec<&crate::ToolDef> {
    let mut tools: Vec<&crate::ToolDef> = ctx.tools.iter().collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools
}
