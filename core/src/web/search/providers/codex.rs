//! OpenAI Codex web search (omp `web/search/providers/codex.ts`): the selected Codex model's Responses
//! transport (ChatGPT backend for OAuth logins, the configured endpoint otherwise), streamed as SSE.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use regex::Regex;
use router::Model;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::providers::utils::classify_provider_http_error;
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_query};
use crate::web::search::types::{
    SearchError, SearchProviderError, SearchResponse, SearchSource, SearchUsage,
};

const DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant with web search capabilities. Search the web to answer the user's question accurately and cite your sources.";

fn err(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("codex", message, status).into()
}

/// Short prose Codex emits instead of an answer when it produced a screenshot; treated as a
/// non-answer so the chain advances.
const IMAGE_PLACEHOLDER_ANSWERS: &[&str] = &[
    "see attached image",
    "attached image",
    "see the attached image",
    "see image",
    "see image above",
    "image above",
    "see image below",
    "image below",
];

static PLACEHOLDER_LEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^[\[("'`*_]+"#).unwrap());
static PLACEHOLDER_TRAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\])"'`*_.!?]+$"#).unwrap());

fn is_image_placeholder_answer(text: &str) -> bool {
    let s = PLACEHOLDER_LEAD.replace(text.trim(), "");
    let s = PLACEHOLDER_TRAIL.replace(&s, "");
    IMAGE_PLACEHOLDER_ANSWERS.contains(&s.trim().to_lowercase().as_str())
}

static UTM_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[?&]utm_source=openai$").unwrap());

fn clean_source_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return UTM_TAIL.replace(raw, "").into_owned();
    };
    let is_openai = url
        .query_pairs()
        .find(|(k, _)| k == "utm_source")
        .is_some_and(|(_, v)| v == "openai");
    if is_openai {
        let rest: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k != "utm_source")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if rest.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(rest);
        }
    }
    url.to_string()
}

fn add_source(sources: &mut Vec<SearchSource>, mut source: SearchSource) {
    source.url = clean_source_url(&source.url);
    let Some(existing) = sources.iter_mut().find(|c| c.url == source.url) else {
        sources.push(source);
        return;
    };
    if existing.title == existing.url && source.title != source.url {
        existing.title = source.title;
    }
    if existing.snippet.as_deref().is_none_or(str::is_empty) && source.snippet.is_some() {
        existing.snippet = source.snippet;
    }
}

static MD_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());

/// Up to 100 UTF-16 units around the annotated span, links flattened, capped at 300.
fn extract_citation_snippet(text: &str, start: Option<u64>, end: Option<u64>) -> Option<String> {
    let (start, end) = (start? as usize, end? as usize);
    if text.is_empty() {
        return None;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let before = start.saturating_sub(100).min(units.len());
    let after = (end + 100).min(units.len());
    if before >= after {
        return None;
    }
    let slice = String::from_utf16_lossy(&units[before..after]);
    let snippet = MD_LINK.replace_all(&slice, "$1").trim().to_string();
    if snippet.is_empty() {
        return None;
    }
    let su: Vec<u16> = snippet.encode_utf16().collect();
    Some(if su.len() > 300 {
        format!("{}...", String::from_utf16_lossy(&su[..297]))
    } else {
        snippet
    })
}

fn count(text: &str, c: char) -> usize {
    text.chars().filter(|x| *x == c).count()
}

/// Strips prose punctuation and unmatched closing delimiters from URLs found in answer text.
fn normalize_extracted_url(candidate: &str) -> Option<String> {
    let mut url = candidate.trim().to_string();
    while let Some(last) = url.chars().last() {
        let strip = matches!(last, '.' | ',' | '!' | '?' | ';' | ':' | '\'' | '"')
            || (last == ')' && count(&url, ')') > count(&url, '('))
            || (last == ']' && count(&url, ']') > count(&url, '['))
            || (last == '}' && count(&url, '}') > count(&url, '{'));
        if !strip {
            break;
        }
        url.pop();
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    url::Url::parse(&url).ok().map(|u| u.to_string())
}

fn find_markdown_link_url_end(chars: &[char], open: usize) -> Option<usize> {
    let mut depth: i32 = 0;
    for (i, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '\n' => return None,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

static BARE_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://\S+").unwrap());

/// Sources from markdown links and bare URLs, for answers without `url_citation` annotations.
fn extract_text_sources(text: &str) -> Vec<SearchSource> {
    let mut sources = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '['
            && let Some(title_end) = (i + 1..chars.len()).find(|&j| chars[j] == ']')
            && chars.get(title_end + 1) == Some(&'(')
            && let Some(url_end) = find_markdown_link_url_end(&chars, title_end + 1)
        {
            let title: String = chars[i + 1..title_end].iter().collect();
            let raw: String = chars[title_end + 2..url_end].iter().collect();
            if let Some(url) = normalize_extracted_url(&raw) {
                let title = title.trim();
                add_source(
                    &mut sources,
                    SearchSource {
                        title: if title.is_empty() {
                            url.clone()
                        } else {
                            title.to_string()
                        },
                        url,
                        ..Default::default()
                    },
                );
            }
            i = url_end;
        }
        i += 1;
    }
    for m in BARE_URL.find_iter(text) {
        if let Some(url) = normalize_extracted_url(m.as_str()) {
            add_source(
                &mut sources,
                SearchSource {
                    title: url.clone(),
                    url,
                    ..Default::default()
                },
            );
        }
    }
    sources
}

/// Backend `{code, message}` from an SSE error event: top-level, nested `error`, or `response.error`.
fn extract_sse_error(event: &Value) -> (String, String) {
    let candidates = [
        Some(event),
        event.get("error"),
        event.pointer("/response/error"),
    ];
    let (mut code, mut message) = (String::new(), String::new());
    for c in candidates.into_iter().flatten().filter(|c| c.is_object()) {
        let field = |k: &str| c.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        if code.is_empty()
            && let Some(v) = field("code")
        {
            code = v.to_string();
        }
        if message.is_empty()
            && let Some(v) = field("message")
        {
            message = v.to_string();
        }
    }
    (code, message)
}

static RE_429: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"rate[- ]?limit|too many requests|quota|\b429\b").unwrap());
static RE_401: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"unauthori[sz]ed|\b401\b").unwrap());
static RE_403: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"forbidden|\b403\b").unwrap());
static RE_504: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"timeout|timed out").unwrap());

fn classify_sse_error_status(code: &str, message: &str) -> u16 {
    let detail = format!("{code} {message}").to_lowercase();
    if RE_429.is_match(&detail) {
        429
    } else if RE_401.is_match(&detail) {
        401
    } else if RE_403.is_match(&detail) {
        403
    } else if RE_504.is_match(&detail) {
        504
    } else {
        500
    }
}

struct CodexResult {
    answer: String,
    sources: Vec<SearchSource>,
    model: String,
    request_id: String,
    usage: Option<SearchUsage>,
}

#[derive(Default)]
struct StreamState {
    answer_parts: Vec<String>,
    streamed: Vec<String>,
    sources: Vec<SearchSource>,
    model: String,
    request_id: String,
    usage: Option<SearchUsage>,
    /// Completions that never invoked the hosted tool are rejected rather than returned as answers.
    web_search_invoked: bool,
}

impl StreamState {
    fn event(&mut self, event: &Value) -> Result<(), SearchError> {
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
        if ty.is_empty() {
            return Ok(());
        }
        if ty.starts_with("response.web_search_call") {
            self.web_search_invoked = true;
        }
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        match ty {
            "response.created" => {
                if let Some(resp) = event.get("response") {
                    if let Some(id) = s(resp, "id").filter(|x| !x.is_empty()) {
                        self.request_id = id;
                    }
                    if let Some(m) = s(resp, "model").filter(|x| !x.is_empty()) {
                        self.model = m;
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = s(event, "delta").filter(|d| !d.is_empty()) {
                    self.streamed.push(d);
                }
            }
            "response.output_item.done" => {
                let Some(item) = event.get("item").filter(|i| i.is_object()) else {
                    return Ok(());
                };
                let item_ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                if item_ty == "web_search_call" {
                    self.web_search_invoked = true;
                    for group in [
                        item.pointer("/action/sources"),
                        item.get("sources"),
                        item.get("results"),
                    ] {
                        for src in group.and_then(Value::as_array).into_iter().flatten() {
                            let Some(url) = s(src, "url").or_else(|| s(src, "source_website_url"))
                            else {
                                continue;
                            };
                            if url.is_empty() {
                                continue;
                            }
                            let title = s(src, "title")
                                .or_else(|| s(src, "caption"))
                                .unwrap_or_else(|| url.clone());
                            add_source(
                                &mut self.sources,
                                SearchSource {
                                    title,
                                    url,
                                    ..Default::default()
                                },
                            );
                        }
                    }
                }
                if item_ty == "message"
                    && let Some(content) = item.get("content").and_then(Value::as_array)
                {
                    for part in content {
                        let Some(text) = s(part, "text").filter(|t| !t.is_empty()) else {
                            continue;
                        };
                        if part.get("type").and_then(Value::as_str) != Some("output_text") {
                            continue;
                        }
                        for a in part
                            .get("annotations")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                        {
                            if a.get("type").and_then(Value::as_str) != Some("url_citation") {
                                continue;
                            }
                            let Some(url) = s(a, "url").filter(|u| !u.is_empty()) else {
                                continue;
                            };
                            add_source(
                                &mut self.sources,
                                SearchSource {
                                    title: s(a, "title").unwrap_or_else(|| url.clone()),
                                    url,
                                    snippet: extract_citation_snippet(
                                        &text,
                                        a.get("start_index").and_then(Value::as_u64),
                                        a.get("end_index").and_then(Value::as_u64),
                                    ),
                                    ..Default::default()
                                },
                            );
                        }
                        self.answer_parts.push(text);
                    }
                }
                if item_ty == "reasoning"
                    && let Some(summary) = item.get("summary").and_then(Value::as_array)
                {
                    for part in summary {
                        if part.get("type").and_then(Value::as_str) == Some("summary_text")
                            && let Some(t) = s(part, "text").filter(|t| !t.is_empty())
                        {
                            self.answer_parts.push(t);
                        }
                    }
                }
            }
            "response.completed" | "response.done" => {
                if let Some(resp) = event.get("response").filter(|r| r.is_object()) {
                    if let Some(m) = s(resp, "model").filter(|x| !x.is_empty()) {
                        self.model = m;
                    }
                    if let Some(id) = s(resp, "id").filter(|x| !x.is_empty()) {
                        self.request_id = id;
                    }
                    if let Some(u) = resp.get("usage").filter(|u| u.is_object()) {
                        let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
                        let cached = n("/input_tokens_details/cached_tokens");
                        self.usage = Some(SearchUsage {
                            input_tokens: Some(n("/input_tokens").saturating_sub(cached)),
                            output_tokens: Some(n("/output_tokens")),
                            total_tokens: Some(n("/total_tokens")),
                            search_requests: None,
                        });
                    }
                }
            }
            "error" => {
                let (code, message) = extract_sse_error(event);
                let status = classify_sse_error_status(&code, &message);
                let message = if message.is_empty() {
                    "Unknown error".into()
                } else {
                    message
                };
                return Err(err(
                    format!("Codex error ({code}): {message}"),
                    Some(status),
                ));
            }
            "response.failed" => {
                let (code, message) = extract_sse_error(event);
                let status = classify_sse_error_status(&code, &message);
                let message = if message.is_empty() {
                    "Request failed".into()
                } else {
                    message
                };
                let detail = if code.is_empty() {
                    format!("Codex request failed: {message}")
                } else {
                    format!("Codex request failed ({code}): {message}")
                };
                return Err(err(detail, Some(status)));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<CodexResult, SearchError> {
        if !self.web_search_invoked {
            return Err(err(
                "Codex returned a completion without running web search (no web_search_call event); refusing to treat a non-search answer as a search result",
                Some(502),
            ));
        }
        let final_answer = self.answer_parts.join("\n\n").trim().to_string();
        let streamed = self.streamed.concat().trim().to_string();
        // Image placeholder prose (final or streamed) is no answer; advance the chain.
        let has_final = !final_answer.is_empty() && !is_image_placeholder_answer(&final_answer);
        let has_streamed = !streamed.is_empty() && !is_image_placeholder_answer(&streamed);
        let mut sources = self.sources;
        if !has_final && !has_streamed && sources.is_empty() {
            return Err(err("Codex returned image-only response", Some(502)));
        }
        let answer = if has_final {
            final_answer
        } else if has_streamed {
            streamed
        } else {
            String::new()
        };
        // Without url_citation annotations, scrape markdown links and bare URLs from the answer.
        if sources.is_empty() && !answer.is_empty() {
            for s in extract_text_sources(&answer) {
                add_source(&mut sources, s);
            }
        }
        Ok(CodexResult {
            answer,
            sources,
            model: self.model,
            request_id: self.request_id,
            usage: self.usage,
        })
    }
}

/// Feeds each complete SSE event's `data:` JSON to `state`.
fn drain_events(buf: &mut String, state: &mut StreamState) -> Result<(), SearchError> {
    loop {
        let Some((end, sep_len)) = [
            buf.find("\n\n").map(|i| (i, 2)),
            buf.find("\r\n\r\n").map(|i| (i, 4)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(i, _)| *i) else {
            return Ok(());
        };
        let block: String = buf.drain(..end + sep_len).collect();
        dispatch_block(&block, state)?;
    }
}

fn dispatch_block(block: &str, state: &mut StreamState) -> Result<(), SearchError> {
    let data: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    if data.is_empty() {
        return Ok(());
    }
    let data = data.join("\n");
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return Ok(());
    }
    match serde_json::from_str::<Value>(&data) {
        Ok(event) if event.is_object() => state.event(&event),
        _ => Ok(()),
    }
}

async fn call_codex_search(
    params: &SearchParams<'_>,
    model: &Model,
    query: &str,
) -> Result<CodexResult, SearchError> {
    let auth = params.cx.env.auth.resolve(model).await.map_err(|_| {
        err(
            format!(
                "Codex credentials not found for selected provider \"{}\".",
                model.provider
            ),
            None,
        )
    })?;
    let compat = params.cx.env.catalog.compat(model);
    let endpoint = router::wire_endpoint(model, &compat, &auth).map_err(SearchError::Other)?;
    let body = json!({
        "model": model.id,
        "stream": true,
        "store": false,
        "include": ["web_search_call.action.sources"],
        "parallel_tool_calls": true,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": query}],
        }],
        "tools": [{"type": "web_search", "search_context_size": "high"}],
        "tool_choice": {"type": "web_search"},
        "instructions": if params.system_prompt.is_empty() { DEFAULT_INSTRUCTIONS } else { params.system_prompt },
    });

    let mut req = client().post(&endpoint.url);
    // Router headers: model + credential headers (account id, residency, originator, version,
    // user agent), `Authorization: Bearer`, `content-type`.
    for (k, v) in endpoint.headers.iter().filter(|(k, _)| *k != "x-api-key") {
        req = req.header(k, v);
    }
    let req = req
        .header("accept", "text/event-stream")
        .body(body.to_string());

    let resp = req.send().await?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        if let Some(e) = classify_provider_http_error("codex", status, &text) {
            return Err(e.into());
        }
        return Err(err(
            format!("Codex API error ({status}): {text}"),
            Some(status),
        ));
    }

    let mut state = StreamState {
        model: model.id.clone(),
        ..Default::default()
    };
    let mut stream = resp.bytes_stream();
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        pending.extend_from_slice(&chunk?);
        // Keep an incomplete UTF-8 tail for the next chunk.
        let valid = match std::str::from_utf8(&pending) {
            Ok(s) => s.len(),
            Err(e) => e.valid_up_to(),
        };
        buf.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
        pending.drain(..valid);
        drain_events(&mut buf, &mut state)?;
    }
    buf.push_str(&String::from_utf8_lossy(&pending));
    drain_events(&mut buf, &mut state)?;
    dispatch_block(&buf, &mut state)?;
    state.finish()
}

async fn search_codex(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let model = params
        .model
        .ok_or_else(|| SearchError::Other("Codex web search requires a model".into()))?;
    // The ChatGPT Codex backend cannot be trusted with `filters.allowed_domains`; directive queries
    // are re-emitted with Google-style operators, directive-free queries pass through unchanged.
    let query = if params.parsed.has_directives {
        format_query(params.parsed, &GOOGLE_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let fut = call_codex_search(params, model, &query);
    let result = cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;

    let mut sources = result.sources;
    if let Some(n) = params
        .num_search_results
        .or(params.limit)
        .filter(|n| *n > 0)
    {
        sources.truncate(n as usize);
    }
    Ok(SearchResponse {
        provider: "codex".into(),
        answer: (!result.answer.is_empty()).then_some(result.answer),
        sources,
        usage: result.usage,
        model: Some(result.model),
        request_id: Some(result.request_id),
        ..Default::default()
    })
}

pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn label(&self) -> &'static str {
        "OpenAI"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        let available = match model {
            Some(m) => cx.env.auth.has_credentials(m),
            None => cx
                .env
                .auth
                .status()
                .iter()
                .any(|s| s.provider == "openai-codex"),
        };
        async move { available }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_codex(params).boxed()
    }
}
