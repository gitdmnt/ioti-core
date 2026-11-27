//! Perplexity web search (omp `providers/perplexity.ts`). Auth modes, in priority order:
//! cookies (`PERPLEXITY_COOKIES`) and OAuth session via the consumer `perplexity_ask` SSE endpoint,
//! an API key via `api.perplexity.ai` (chat completions, or Responses with
//! `PI_PERPLEXITY_RESPONSES=1`), and — for explicit selection only — the anonymous ask endpoint.

use std::collections::HashMap;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use regex::Regex;
use router::Model;
use serde_json::{Map, Value, json};

use super::perplexity_auth::{
    ApiConfig, PERPLEXITY_CHAT_BASE_URL, PERPLEXITY_RESPONSES_BASE_URL, PerplexityAuth,
    get_available_auth_methods, has_credential_source, random_uuid,
};
use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client, try_parse_json};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    SearchCitation, SearchError, SearchProviderError, SearchResponse, SearchSource, SearchUsage,
};
use crate::web::search::utils::date_to_age_seconds;

const PERPLEXITY_OAUTH_ASK_URL: &str = "https://www.perplexity.ai/rest/sse/perplexity_ask";
const DEFAULT_MAX_TOKENS: u32 = 8192;
const DEFAULT_TEMPERATURE: f64 = 0.2;
const DEFAULT_NUM_SEARCH_RESULTS: u32 = 20;
const OAUTH_API_VERSION: &str = "2.18";
const OAUTH_USER_AGENT: &str = "Perplexity/641 CFNetwork/1568 Darwin/25.2.0";
const ANONYMOUS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";

/// Operators Perplexity's backend tolerates as text. `site:`/date/`lang:` map onto native request
/// fields and are stripped so the engine is not double-constrained.
const PERPLEXITY_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: true,
    site: false,
    in_url: true,
    in_title: true,
    in_text: false,
    filetype: true,
    date_range: false,
};

pub struct Provider;

fn perplexity_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("perplexity", message, status).into()
}

// =============================================================================
// SSE
// =============================================================================

/// `data:` payloads of a `text/event-stream` body, one per event (multi-line data joined by `\n`).
pub(super) struct SseEvents {
    stream: BoxStream<'static, reqwest::Result<Vec<u8>>>,
    buf: Vec<u8>,
    data: Vec<String>,
    eof: bool,
}

impl SseEvents {
    pub(super) fn new(response: reqwest::Response) -> Self {
        Self {
            stream: response
                .bytes_stream()
                .map(|r| r.map(|b| b.to_vec()))
                .boxed(),
            buf: Vec::new(),
            data: Vec::new(),
            eof: false,
        }
    }

    /// Next event's data; `None` at end of stream.
    pub(super) async fn next(&mut self) -> reqwest::Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = self.buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&raw[..raw.len() - 1]);
                let line = line.strip_suffix('\r').unwrap_or(&line);
                if line.is_empty() {
                    if !self.data.is_empty() {
                        return Ok(Some(std::mem::take(&mut self.data).join("\n")));
                    }
                } else if let Some(d) = line.strip_prefix("data:") {
                    self.data.push(d.strip_prefix(' ').unwrap_or(d).to_string());
                }
                continue;
            }
            if self.eof {
                if !self.buf.is_empty() {
                    // Final line without a trailing newline.
                    self.buf.push(b'\n');
                    continue;
                }
                if !self.data.is_empty() {
                    return Ok(Some(std::mem::take(&mut self.data).join("\n")));
                }
                return Ok(None);
            }
            match self.stream.next().await {
                Some(chunk) => self.buf.extend_from_slice(&chunk?),
                None => self.eof = true,
            }
        }
    }
}

// =============================================================================
// Native filters
// =============================================================================

/// Native Perplexity search filters derived from parsed query directives.
#[derive(Default)]
struct PerplexityNativeFilters {
    /// Query rebuilt without natively mapped directives.
    query: String,
    /// `search_domain_filter`: allow entries as bare hosts, deny entries as `-host`.
    domain_filter: Option<Vec<String>>,
    /// `search_after_date_filter`, `%m/%d/%Y`.
    after_date: Option<String>,
    /// `search_before_date_filter`, `%m/%d/%Y`.
    before_date: Option<String>,
    /// `search_language_filter`: ISO 639-1 codes.
    language_filter: Option<Vec<String>>,
}

fn site_host(site: &str) -> &str {
    site.split('/').next().unwrap_or(site)
}

/// ISO `YYYY-MM-DD` → `%m/%d/%Y` without zero padding (e.g. `3/1/2025`).
fn to_perplexity_date(iso: &str) -> String {
    let mut parts = iso.split('-');
    let year = parts.next().unwrap_or("");
    let num = |p: Option<&str>| {
        p.and_then(|s| s.parse::<u32>().ok())
            .map_or("NaN".to_string(), |n| n.to_string())
    };
    let month = num(parts.next());
    let day = num(parts.next());
    format!("{month}/{day}/{year}")
}

static LANG_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z]{2})(?:[-_]|$)").unwrap());

fn build_native_filters(parsed: &StructuredQuery, raw_query: &str) -> PerplexityNativeFilters {
    if !parsed.has_directives {
        return PerplexityNativeFilters {
            query: raw_query.to_string(),
            ..Default::default()
        };
    }
    // Allow + deny share one array; the API caps it at 20 entries.
    let mut domains: Vec<String> = Vec::new();
    for d in parsed.sites.iter().map(|s| site_host(s).to_string()).chain(
        parsed
            .excluded_sites
            .iter()
            .map(|s| format!("-{}", site_host(s))),
    ) {
        if !domains.contains(&d) {
            domains.push(d);
        }
    }
    domains.truncate(20);
    let lang_code = parsed
        .lang
        .as_deref()
        .and_then(|l| LANG_CODE_RE.captures(l))
        .map(|c| c[1].to_string());
    PerplexityNativeFilters {
        query: format_query(parsed, &PERPLEXITY_QUERY_SYNTAX),
        domain_filter: (!domains.is_empty()).then_some(domains),
        after_date: parsed.after.as_deref().map(to_perplexity_date),
        before_date: parsed.before.as_deref().map(to_perplexity_date),
        language_filter: lang_code.map(|c| vec![c]),
    }
}

// =============================================================================
// Ask endpoint stream snapshots
// =============================================================================

/// JS truthiness for JSON values.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `{...a, ...b}` for JSON objects.
fn spread(a: Option<&Value>, b: &Value) -> Map<String, Value> {
    let mut out = a.and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(b) = b.as_object() {
        for (k, v) in b {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn merge_markdown_block(existing: Option<&Value>, incoming: &Value) -> Value {
    let Some(existing) = existing.filter(|e| truthy(Some(e))) else {
        return incoming.clone();
    };
    let mut result = spread(Some(existing), incoming);
    if let Some(chunks) = incoming
        .get("chunks")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
    {
        let offset = incoming
            .get("chunk_starting_offset")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let merged: Vec<Value> = if offset == 0 {
            chunks.clone()
        } else {
            let prior = existing
                .get("chunks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            prior[..offset.min(prior.len())]
                .iter()
                .chain(chunks)
                .cloned()
                .collect()
        };
        result.insert("chunks".into(), Value::Array(merged));
    }
    Value::Object(result)
}

fn merge_blocks(existing: &[Value], incoming: &[Value]) -> Vec<Value> {
    // Insertion-ordered map keyed by `intended_usage`.
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, Value> = HashMap::new();
    for block in existing {
        if let Some(usage) = block
            .get("intended_usage")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        {
            if !map.contains_key(usage) {
                order.push(usage.to_string());
            }
            map.insert(usage.to_string(), block.clone());
        }
    }
    for block in incoming {
        let Some(usage) = block
            .get("intended_usage")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        let prev = map.get(usage);
        let mut merged = spread(prev, block);
        if truthy(block.get("markdown_block")) {
            merged.insert(
                "markdown_block".into(),
                merge_markdown_block(
                    prev.and_then(|p| p.get("markdown_block")),
                    &block["markdown_block"],
                ),
            );
        }
        if !map.contains_key(usage) {
            order.push(usage.to_string());
        }
        map.insert(usage.to_string(), Value::Object(merged));
    }
    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

fn merge_oauth_event_snapshot(existing: &Value, incoming: &Value) -> Value {
    let mut merged = spread(Some(existing), incoming);
    let existing_blocks = existing
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let blocks = match incoming
        .get("blocks")
        .and_then(Value::as_array)
        .filter(|b| !b.is_empty())
    {
        Some(inc) => merge_blocks(existing_blocks, inc),
        None => existing_blocks.to_vec(),
    };
    merged.insert("blocks".into(), Value::Array(blocks));
    if !truthy(merged.get("sources_list"))
        && let Some(prev) = existing.get("sources_list").filter(|v| truthy(Some(v)))
    {
        merged.insert("sources_list".into(), prev.clone());
    }
    Value::Object(merged)
}

fn text_from_chunks(value: Option<&Value>) -> Option<String> {
    let chunks = value?.as_array().filter(|a| !a.is_empty())?;
    let mut text = String::new();
    for chunk in chunks {
        text.push_str(chunk.as_str()?);
    }
    (!text.is_empty()).then_some(text)
}

fn text_from_structured_answer(value: Option<&Value>) -> Option<String> {
    for item in value?.as_array()? {
        if !item.is_object() {
            continue;
        }
        if let Some(text) = item
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            return Some(text.to_string());
        }
        if let Some(chunks) = text_from_chunks(item.get("chunks")) {
            return Some(chunks);
        }
    }
    None
}

fn answer_from_text_payload(payload: &Map<String, Value>) -> Option<String> {
    text_from_structured_answer(payload.get("structured_answer"))
        .or_else(|| text_from_chunks(payload.get("chunks")))
        .or_else(|| {
            payload
                .get("answer")
                .and_then(Value::as_str)
                .filter(|a| !a.is_empty())
                .map(str::to_string)
        })
}

fn step_answer(item: &Value) -> Option<&str> {
    item.get("content")?
        .get("answer")?
        .as_str()
        .filter(|a| !a.is_empty())
}

fn parse_oauth_text_payload(text: &str) -> Option<Map<String, Value>> {
    let parsed = try_parse_json::<Value>(text)?;
    if let Value::Object(direct) = parsed {
        return Some(direct);
    }
    for item in parsed.as_array()? {
        let Some(answer) = step_answer(item) else {
            continue;
        };
        if let Some(Value::Object(payload)) = try_parse_json::<Value>(answer) {
            return Some(payload);
        }
    }
    None
}

fn parse_oauth_text_answer(text: &str) -> String {
    if let Some(answer) = parse_oauth_text_payload(text)
        .as_ref()
        .and_then(answer_from_text_payload)
    {
        return answer;
    }
    if let Some(Value::Array(steps)) = try_parse_json::<Value>(text)
        && let Some(answer) = steps.iter().find_map(step_answer)
    {
        return answer.to_string();
    }
    text.to_string()
}

fn source_from(
    url: &str,
    title: Option<&Value>,
    snippet: Option<&Value>,
    date: Option<&Value>,
) -> SearchSource {
    let date = date.and_then(Value::as_str).map(str::to_string);
    SearchSource {
        title: title.and_then(Value::as_str).unwrap_or(url).to_string(),
        url: url.to_string(),
        snippet: snippet.and_then(Value::as_str).map(str::to_string),
        age_seconds: date.as_deref().and_then(date_to_age_seconds),
        published_date: date,
        author: None,
    }
}

fn sources_from_text_payload(text: Option<&str>) -> Vec<SearchSource> {
    let Some(payload) = text
        .filter(|t| !t.is_empty())
        .and_then(parse_oauth_text_payload)
    else {
        return Vec::new();
    };
    let Some(web_results) = payload.get("web_results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut sources = Vec::new();
    for result in web_results.iter().filter(|r| r.is_object()) {
        let Some(url) = result
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        let name = result
            .get("name")
            .filter(|v| !v.is_null())
            .or_else(|| result.get("title"))
            .filter(|n| n.as_str().is_some_and(|s| !s.is_empty()));
        sources.push(source_from(
            url,
            name,
            result.get("snippet"),
            result.get("timestamp"),
        ));
    }
    sources
}

fn web_results_of(event: &Value) -> Option<&Vec<Value>> {
    event
        .get("blocks")?
        .as_array()?
        .iter()
        .find(|b| b.get("intended_usage").and_then(Value::as_str) == Some("web_results"))?
        .get("web_result_block")?
        .get("web_results")?
        .as_array()
}

fn has_url(v: &&Value) -> bool {
    v.get("url")
        .and_then(Value::as_str)
        .is_some_and(|u| !u.is_empty())
}

fn build_oauth_sources(event: &Value) -> Vec<SearchSource> {
    if let Some(results) = web_results_of(event).filter(|r| !r.is_empty()) {
        return results
            .iter()
            .filter(has_url)
            .map(|r| {
                let url = r["url"].as_str().unwrap_or_default();
                source_from(
                    url,
                    r.get("name").filter(|v| !v.is_null()),
                    r.get("snippet"),
                    r.get("timestamp"),
                )
            })
            .collect();
    }
    let sources: Vec<SearchSource> = event
        .get("sources_list")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter(has_url)
                .map(|s| {
                    let url = s["url"].as_str().unwrap_or_default();
                    source_from(
                        url,
                        s.get("title").filter(|v| !v.is_null()),
                        s.get("snippet"),
                        s.get("date"),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if !sources.is_empty() {
        return sources;
    }
    sources_from_text_payload(event.get("text").and_then(Value::as_str))
}

/// Where a snapshot's answer comes from, resolved without materializing the text.
enum OAuthAnswerSource {
    Chunks(Vec<Value>),
    Answer(String),
    Text(String),
}

fn markdown_answer(block: &Value) -> Option<OAuthAnswerSource> {
    if let Some(chunks) = block
        .get("chunks")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
    {
        return Some(OAuthAnswerSource::Chunks(chunks.clone()));
    }
    block
        .get("answer")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
        .map(|a| OAuthAnswerSource::Answer(a.to_string()))
}

fn resolve_oauth_answer_source(event: &Value) -> Option<OAuthAnswerSource> {
    let text = event.get("text").and_then(Value::as_str);
    let blocks = event
        .get("blocks")
        .and_then(Value::as_array)
        .filter(|b| !b.is_empty());
    let Some(blocks) = blocks else {
        return text.map(|t| OAuthAnswerSource::Text(t.to_string()));
    };
    let find_block = |pred: &dyn Fn(&str) -> bool| {
        blocks
            .iter()
            .find(|b| {
                b.get("intended_usage")
                    .and_then(Value::as_str)
                    .is_some_and(pred)
                    && truthy(b.get("markdown_block"))
            })
            .map(|b| &b["markdown_block"])
    };
    if let Some(answer) = find_block(&|u| u.contains("markdown")).and_then(markdown_answer) {
        return Some(answer);
    }
    if let Some(answer) = find_block(&|u| u == "ask_text").and_then(markdown_answer) {
        return Some(answer);
    }
    text.filter(|t| !t.is_empty())
        .map(|t| OAuthAnswerSource::Text(t.to_string()))
}

/// JS `String(v)` for array-join purposes (`null` renders as "").
fn js_join_part(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(js_join_part).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

fn oauth_answer_is_non_empty(source: &OAuthAnswerSource) -> bool {
    match source {
        OAuthAnswerSource::Chunks(chunks) => chunks.iter().any(|c| !js_join_part(c).is_empty()),
        OAuthAnswerSource::Answer(_) => true,
        OAuthAnswerSource::Text(t) => !t.is_empty(),
    }
}

fn materialize_oauth_answer(source: &OAuthAnswerSource) -> String {
    match source {
        OAuthAnswerSource::Chunks(chunks) => chunks.iter().map(js_join_part).collect(),
        OAuthAnswerSource::Answer(a) => a.clone(),
        OAuthAnswerSource::Text(t) => parse_oauth_text_answer(t),
    }
}

fn oauth_source_key(url: &str) -> String {
    let trimmed = url.trim();
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    match url::Url::parse(trimmed) {
        Ok(u) => {
            let href = u.to_string();
            href.strip_suffix('/').map(str::to_string).unwrap_or(href)
        }
        Err(_) => trimmed.to_lowercase(),
    }
}

/// IANA zone of this machine (omp `Intl.DateTimeFormat().resolvedOptions().timeZone`).
fn local_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if tz.contains('/') || tz == "UTC" {
            return tz.to_string();
        }
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            let s = p.to_string_lossy().into_owned();
            s.split_once("zoneinfo/").map(|(_, z)| z.to_string())
        })
        .unwrap_or_else(|| "UTC".into())
}

enum AskAuth<'a> {
    Oauth(&'a str),
    Cookies(&'a str),
    Anonymous,
}

struct AskResult {
    answer: String,
    sources: Vec<SearchSource>,
    model: Option<String>,
    request_id: String,
}

async fn call_perplexity_ask(
    auth: &AskAuth<'_>,
    params: &SearchParams<'_>,
    filters: &PerplexityNativeFilters,
) -> Result<AskResult, SearchError> {
    let anonymous = matches!(auth, AskAuth::Anonymous);
    let subscription_model = router::env_var("PI_PERPLEXITY_MODEL")
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "experimental".into());
    let request_id = random_uuid();
    // The consumer ask endpoint has no system-message slot; a prepended system prompt reads as a
    // meta-instruction and the model refuses, so ask searches send the bare query.
    let effective_query = &filters.query;

    let mut headers: Vec<(&str, String)> = vec![
        ("Content-Type", "application/json".into()),
        ("Accept", "text/event-stream".into()),
        ("Origin", "https://www.perplexity.ai".into()),
        ("Referer", "https://www.perplexity.ai/".into()),
        (
            "User-Agent",
            if anonymous {
                ANONYMOUS_USER_AGENT
            } else {
                OAUTH_USER_AGENT
            }
            .into(),
        ),
        ("X-Request-ID", request_id.clone()),
    ];
    match auth {
        // The ask endpoint authenticates via the next-auth session cookie, not a bearer header
        // (a bearer is ignored and the request silently runs as anonymous `turbo`).
        AskAuth::Oauth(token) => headers.push((
            "Cookie",
            format!("__Secure-next-auth.session-token={token}"),
        )),
        AskAuth::Cookies(cookies) => headers.push(("Cookie", cookies.to_string())),
        AskAuth::Anonymous => {}
    }
    if !anonymous {
        headers.push(("X-App-ApiClient", "default".into()));
        headers.push(("X-App-ApiVersion", OAUTH_API_VERSION.into()));
        headers.push(("X-Perplexity-Request-Reason", "submit".into()));
    }

    // Recency cannot be combined with absolute date filters; explicit bounds take precedence.
    let recency = if filters.after_date.is_some() || filters.before_date.is_some() {
        Value::Null
    } else {
        params.recency.map_or(Value::Null, |r| json!(r.as_str()))
    };
    let mut request_params = json!({
        "query_str": effective_query,
        "search_focus": "internet",
        "mode": "copilot",
        "model_preference": subscription_model,
        "sources": ["web"],
        "attachments": [],
        "frontend_uuid": random_uuid(),
        "frontend_context_uuid": random_uuid(),
        "version": OAUTH_API_VERSION,
        "language": "en-US",
        "timezone": local_timezone(),
        "search_recency_filter": recency,
        "is_incognito": true,
        "use_schematized_api": true,
        // Always retrieve: the skip classifier would otherwise run ungrounded and refuse.
        "skip_search_enabled": false,
        "always_search_override": true,
        "prompt_source": "user",
        "source": "default",
        "local_search_enabled": false,
        // No tool-approval UI and no local browser agent, so the stream never stalls on a confirmation.
        "should_ask_for_mcp_tool_confirmation": false,
        "supports_tool_approval_modal": false,
        "force_enable_browser_agent": false,
        "is_local_browser_available": false,
        "is_local_browser_allowed": false,
    });
    if anonymous {
        request_params["send_back_text_in_streaming_api"] = json!(true);
    }
    if let Some(d) = &filters.domain_filter {
        request_params["search_domain_filter"] = json!(d);
    }
    if let Some(d) = &filters.after_date {
        request_params["search_after_date_filter"] = json!(d);
    }
    if let Some(d) = &filters.before_date {
        request_params["search_before_date_filter"] = json!(d);
    }
    if let Some(l) = &filters.language_filter {
        request_params["search_language_filter"] = json!(l);
    }
    let body = json!({ "query_str": effective_query, "params": request_params }).to_string();

    let send = || {
        let mut req = client().post(PERPLEXITY_OAUTH_ASK_URL);
        for (k, v) in &headers {
            req = req.header(*k, v);
        }
        req.body(body.clone()).send()
    };
    // The ask endpoint intermittently drops the socket before responding: retry the transport
    // exactly once. Any HTTP response, including non-2xx, is final.
    let response = match send().await {
        Ok(r) => r,
        Err(_) => send().await?,
    };

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text = response.text().await?;
        if let Some(c) = classify_provider_http_error("perplexity", status, &error_text) {
            return Err(c.into());
        }
        return Err(perplexity_error(
            format!("Perplexity ask API error ({status}): {error_text}"),
            Some(status),
        ));
    }

    let mut model: Option<String> = None;
    let mut final_request_id: Option<String> = None;
    let mut order: Vec<String> = Vec::new();
    let mut sources_by_url: HashMap<String, SearchSource> = HashMap::new();
    let mut merged_event = json!({ "blocks": [] });
    // Answer of the latest snapshot that had one; materialized once after the stream.
    let mut answer_source: Option<OAuthAnswerSource> = None;

    let mut events = SseEvents::new(response);
    while let Some(data) = events.next().await? {
        if data == "[DONE]" {
            break;
        }
        let event: Value = serde_json::from_str(&data)?;
        if let Some(code) = event.get("error_code").filter(|c| truthy(Some(c))) {
            let message = event
                .get("error_message")
                .filter(|m| !m.is_null())
                .unwrap_or(code);
            let message = message
                .as_str()
                .map_or_else(|| message.to_string(), str::to_string);
            return Err(perplexity_error(
                format!("Perplexity ask stream error: {message}"),
                Some(400),
            ));
        }

        merged_event = merge_oauth_event_snapshot(&merged_event, &event);

        if let Some(snapshot) = resolve_oauth_answer_source(&merged_event)
            && oauth_answer_is_non_empty(&snapshot)
        {
            answer_source = Some(snapshot);
        }
        for source in build_oauth_sources(&merged_event) {
            let key = oauth_source_key(&source.url);
            if !sources_by_url.contains_key(&key) {
                order.push(key.clone());
            }
            sources_by_url.insert(key, source);
        }

        let field = |k: &str| {
            merged_event
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        if let Some(m) = [field("user_selected_model"), field("display_model")]
            .into_iter()
            .flatten()
            .find(|m| m != "turbo")
        {
            model = Some(m);
        }
        if let Some(uuid) = field("uuid") {
            final_request_id = Some(uuid);
        }
        if truthy(merged_event.get("final")) || field("status").as_deref() == Some("COMPLETED") {
            break;
        }
    }
    let answer = answer_source
        .as_ref()
        .map(materialize_oauth_answer)
        .unwrap_or_default();

    // A signed-out ask answers 200 with a short signup-wall message and zero sources (anonymous
    // quota exhaustion or a session the service no longer honors). A grounded ask always returns
    // web results, so an unsourced answer is classified as a provider failure and the chain advances.
    if sources_by_url.is_empty() {
        return Err(match auth {
            AskAuth::Anonymous => perplexity_error(
                "Perplexity anonymous ask returned no sources (likely signup wall or exhausted anonymous quota); sign in with `/login perplexity` or configure another provider.",
                Some(429),
            ),
            AskAuth::Oauth(_) => perplexity_error(
                "Perplexity ask returned no sources (likely signup wall: the stored session is signed out); re-run `/login perplexity` or configure another provider.",
                Some(204),
            ),
            AskAuth::Cookies(_) => perplexity_error(
                "Perplexity ask returned no sources (likely signup wall: `PERPLEXITY_COOKIES` is signed out); refresh the cookies or configure another provider.",
                Some(204),
            ),
        });
    }

    let model = model.or_else(|| {
        if anonymous {
            merged_event
                .get("display_model")
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            Some(subscription_model)
        }
    });
    Ok(AskResult {
        answer,
        sources: order
            .into_iter()
            .filter_map(|k| sources_by_url.remove(&k))
            .collect(),
        model,
        request_id: final_request_id.unwrap_or(request_id),
    })
}

// =============================================================================
// API-key endpoint
// =============================================================================

struct PerplexityRequest {
    model: String,
    system_prompt: Option<String>,
    query: String,
    max_tokens: u32,
    temperature: f64,
    /// Perplexity-specific body fields (omp `buildPerplexityExtraBody`); null entries are dropped.
    extra: Map<String, Value>,
}

#[derive(Default)]
struct PerplexityApiStreamMetadata {
    id: Option<String>,
    model: Option<String>,
    citations: Option<Vec<Value>>,
    search_results: Option<Vec<Value>>,
    related_questions: Option<Vec<Value>>,
}

fn array_of(v: Option<&Value>) -> Option<Vec<Value>> {
    v.and_then(Value::as_array).cloned()
}

fn collect_output_metadata(metadata: &mut PerplexityApiStreamMetadata, output: Option<&Value>) {
    let Some(items) = output.and_then(Value::as_array) else {
        return;
    };
    for record in items.iter().filter(|i| i.is_object()) {
        if let Some(a) = array_of(record.get("search_results")) {
            metadata.search_results = Some(a);
        }
        if let Some(a) = array_of(record.get("results")) {
            metadata.search_results = Some(a);
        }
        if let Some(a) = array_of(record.get("citations")) {
            metadata.citations = Some(a);
        }
        if let Some(a) = array_of(record.get("related_questions")) {
            metadata.related_questions = Some(a);
        }
        collect_output_metadata(metadata, record.get("content"));
    }
}

fn collect_metadata_from_record(metadata: &mut PerplexityApiStreamMetadata, record: &Value) {
    let s = |k: &str| {
        record
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    if let Some(id) = s("id") {
        metadata.id = Some(id);
    }
    if let Some(model) = s("model") {
        metadata.model = Some(model);
    }
    if let Some(a) = array_of(record.get("citations")) {
        metadata.citations = Some(a);
    }
    if let Some(a) = array_of(record.get("search_results")) {
        metadata.search_results = Some(a);
    }
    if let Some(a) = array_of(record.get("related_questions")) {
        metadata.related_questions = Some(a);
    }
    if let Some(a) = array_of(record.get("results")) {
        metadata.search_results = Some(a);
    }
    collect_output_metadata(metadata, record.get("output"));
    if let Some(response) = record.get("response").filter(|r| r.is_object()) {
        collect_output_metadata(metadata, response.get("output"));
        collect_metadata_from_record(metadata, response);
    }
}

/// Assistant output of one streamed API call (omp's drained `AssistantMessage`).
#[derive(Default)]
struct StreamedMessage {
    text: String,
    response_id: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
}

/// A failed API call: HTTP-style status and details (omp `throwPerplexityStreamError`).
fn stream_error(status: u16, details: &str) -> SearchError {
    if let Some(c) = classify_provider_http_error("perplexity", status, details) {
        return c.into();
    }
    perplexity_error(
        format!("Perplexity API error ({status}): {details}"),
        Some(status),
    )
}

fn api_body(config: &ApiConfig, request: &PerplexityRequest) -> Value {
    let mut body = if config.use_responses {
        let mut input = Vec::new();
        if let Some(system) = &request.system_prompt {
            input.push(json!({ "role": "system", "content": system }));
        }
        input.push(json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": request.query }],
        }));
        json!({
            "model": request.model,
            "input": input,
            "stream": true,
            "max_output_tokens": request.max_tokens,
            "temperature": request.temperature,
        })
    } else {
        let mut messages = Vec::new();
        if let Some(system) = &request.system_prompt {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.push(json!({ "role": "user", "content": request.query }));
        json!({
            "model": request.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
            "max_tokens": request.max_tokens,
            "temperature": request.temperature,
        })
    };
    for (k, v) in &request.extra {
        if !v.is_null() {
            body[k] = v.clone();
        }
    }
    body
}

/// Apply one SSE data payload to the streamed message; `Err((status, details))` on a stream error.
fn apply_api_event(
    msg: &mut StreamedMessage,
    data: &Value,
    responses: bool,
) -> Result<(), (u16, String)> {
    let err_message = |e: &Value| {
        e.get("message")
            .and_then(Value::as_str)
            .map_or_else(|| e.to_string(), str::to_string)
    };
    if responses {
        match data.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = data.get("delta").and_then(Value::as_str) {
                    msg.text.push_str(d);
                }
            }
            "response.completed" | "response.done" => {
                let response = &data["response"];
                if let Some(id) = response.get("id").and_then(Value::as_str) {
                    msg.response_id = Some(id.to_string());
                }
                let usage = &response["usage"];
                msg.input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
                msg.output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
                msg.total_tokens = usage["total_tokens"]
                    .as_u64()
                    .unwrap_or(msg.input_tokens + msg.output_tokens);
            }
            "response.failed" => {
                let e = &data["response"]["error"];
                return Err((500, err_message(e)));
            }
            "error" => return Err((500, err_message(data))),
            _ => {}
        }
        return Ok(());
    }
    if let Some(e) = data.get("error").filter(|e| !e.is_null()) {
        return Err((500, err_message(e)));
    }
    if msg.response_id.is_none()
        && let Some(id) = data.get("id").and_then(Value::as_str)
    {
        msg.response_id = Some(id.to_string());
    }
    if let Some(d) = data
        .pointer("/choices/0/delta/content")
        .and_then(Value::as_str)
    {
        msg.text.push_str(d);
    }
    if let Some(usage) = data.get("usage").filter(|u| u.is_object()) {
        msg.input_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
        msg.output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
        msg.total_tokens = usage["total_tokens"]
            .as_u64()
            .unwrap_or(msg.input_tokens + msg.output_tokens);
    }
    Ok(())
}

/// Stream the API-key endpoint (chat completions or Responses), collecting Perplexity metadata.
async fn call_perplexity_api(
    config: &ApiConfig,
    request: &PerplexityRequest,
) -> Result<SearchResponse, SearchError> {
    let url = if config.use_responses {
        format!("{PERPLEXITY_RESPONSES_BASE_URL}/responses")
    } else {
        format!("{PERPLEXITY_CHAT_BASE_URL}/chat/completions")
    };
    let response = client()
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("Authorization", format!("Bearer {}", config.api_key))
        .json(&api_body(config, request))
        .send()
        .await
        .map_err(|e| stream_error(500, &e.to_string()))?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(stream_error(status, &format!("{status} {text}")));
    }

    let mut metadata = PerplexityApiStreamMetadata::default();
    let mut message = StreamedMessage::default();
    let mut events = SseEvents::new(response);
    loop {
        let data = match events.next().await {
            Ok(Some(d)) => d,
            Ok(None) => break,
            Err(e) => return Err(stream_error(500, &e.to_string())),
        };
        if data == "[DONE]" {
            break;
        }
        let Some(record) = try_parse_json::<Value>(&data).filter(Value::is_object) else {
            continue;
        };
        collect_metadata_from_record(&mut metadata, &record);
        apply_api_event(&mut message, &record, config.use_responses)
            .map_err(|(status, details)| stream_error(status, &details))?;
    }
    Ok(parse_streamed_api_response(
        &message,
        metadata,
        &request.model,
    ))
}

fn parse_streamed_api_response(
    message: &StreamedMessage,
    metadata: PerplexityApiStreamMetadata,
    request_model: &str,
) -> SearchResponse {
    let search_results: Vec<&Value> = metadata
        .search_results
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|r| {
            r.get("url")
                .and_then(Value::as_str)
                .is_some_and(|u| !u.is_empty())
        })
        .collect();
    let citation_urls: Vec<&str> = metadata
        .citations
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .filter(|u| !u.is_empty())
        .collect();
    let related_questions: Vec<String> = metadata
        .related_questions
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .filter(|q| !q.trim().is_empty())
        .map(str::to_string)
        .collect();

    let mut sources = Vec::new();
    let mut citations = Vec::new();
    let str_of = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).map(str::to_string);
    if !citation_urls.is_empty() {
        for url in citation_urls {
            let result = search_results
                .iter()
                .find(|r| r.get("url").and_then(Value::as_str) == Some(url));
            let title = result
                .and_then(|r| str_of(r, "title"))
                .unwrap_or_else(|| url.to_string());
            let date = result.and_then(|r| str_of(r, "date"));
            sources.push(SearchSource {
                title: title.clone(),
                url: url.to_string(),
                snippet: result.and_then(|r| str_of(r, "snippet")),
                age_seconds: date.as_deref().and_then(date_to_age_seconds),
                published_date: date,
                author: None,
            });
            citations.push(SearchCitation {
                url: url.to_string(),
                title,
                cited_text: None,
            });
        }
    } else {
        for r in &search_results {
            let url = str_of(r, "url").unwrap_or_default();
            let date = str_of(r, "date");
            sources.push(SearchSource {
                title: str_of(r, "title").unwrap_or_else(|| url.clone()),
                snippet: str_of(r, "snippet"),
                age_seconds: date.as_deref().and_then(date_to_age_seconds),
                published_date: date,
                url,
                author: None,
            });
        }
    }

    let usage =
        (message.input_tokens != 0 || message.output_tokens != 0 || message.total_tokens != 0)
            .then_some(SearchUsage {
                input_tokens: Some(message.input_tokens),
                output_tokens: Some(message.output_tokens),
                total_tokens: Some(message.total_tokens),
                search_requests: None,
            });
    SearchResponse {
        provider: "perplexity".into(),
        answer: (!message.text.is_empty()).then(|| message.text.clone()),
        sources,
        citations,
        related_questions,
        usage,
        model: Some(metadata.model.unwrap_or_else(|| request_model.to_string())),
        request_id: metadata.id.or_else(|| message.response_id.clone()),
        ..Default::default()
    }
}

// =============================================================================
// Search
// =============================================================================

fn apply_source_limit(mut result: SearchResponse, limit: Option<u32>) -> SearchResponse {
    if let Some(limit) = limit.filter(|l| *l > 0) {
        result.sources.truncate(limit as usize);
    }
    result
}

async fn with_timeout<T>(
    params: &SearchParams<'_>,
    fut: impl Future<Output = Result<T, SearchError>>,
) -> Result<T, SearchError> {
    cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

async fn search_perplexity(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let filters = build_native_filters(params.parsed, params.query);

    let mut extra = Map::new();
    extra.insert("search_mode".into(), json!("web"));
    extra.insert(
        "num_search_results".into(),
        json!(
            params
                .num_search_results
                .unwrap_or(DEFAULT_NUM_SEARCH_RESULTS)
        ),
    );
    extra.insert(
        "web_search_options".into(),
        json!({ "search_type": "pro", "search_context_size": "high" }),
    );
    extra.insert("enable_search_classifier".into(), json!(true));
    extra.insert("reasoning_effort".into(), json!("medium"));
    extra.insert("language_preference".into(), json!("en"));
    extra.insert("return_related_questions".into(), json!(true));
    // The API rejects recency combined with absolute date filters; explicit bounds take precedence.
    if let Some(r) = params.recency
        && filters.after_date.is_none()
        && filters.before_date.is_none()
    {
        extra.insert("search_recency_filter".into(), json!(r.as_str()));
    }
    if let Some(d) = &filters.domain_filter {
        extra.insert("search_domain_filter".into(), json!(d));
    }
    if let Some(d) = &filters.after_date {
        extra.insert("search_after_date_filter".into(), json!(d));
    }
    if let Some(d) = &filters.before_date {
        extra.insert("search_before_date_filter".into(), json!(d));
    }
    if let Some(l) = &filters.language_filter {
        extra.insert("search_language_filter".into(), json!(l));
    }
    let request = PerplexityRequest {
        model: router::env_var("PI_PERPLEXITY_API_MODEL")
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "sonar-pro".into()),
        system_prompt: (!params.system_prompt.is_empty()).then(|| params.system_prompt.to_string()),
        query: filters.query.clone(),
        max_tokens: params.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        temperature: params.temperature.unwrap_or(DEFAULT_TEMPERATURE),
        extra,
    };

    let auth_methods: Vec<PerplexityAuth> = get_available_auth_methods(&params.cx.env)
        .await
        .into_iter()
        .filter(|a| *a != PerplexityAuth::Anonymous || params.explicit)
        .collect();
    let mut last_error: Option<SearchError> = None;

    for auth in &auth_methods {
        let attempt = match auth {
            PerplexityAuth::ApiKey(config) => {
                with_timeout(params, call_perplexity_api(config, &request))
                    .await
                    .map(|mut r| {
                        r.auth_mode = Some("api_key".into());
                        r
                    })
            }
            other => {
                let ask_auth = match other {
                    PerplexityAuth::Oauth(token) => AskAuth::Oauth(token),
                    PerplexityAuth::Cookies(cookies) => AskAuth::Cookies(cookies),
                    _ => AskAuth::Anonymous,
                };
                with_timeout(params, call_perplexity_ask(&ask_auth, params, &filters))
                    .await
                    .map(|ask| SearchResponse {
                        provider: "perplexity".into(),
                        answer: (!ask.answer.is_empty()).then_some(ask.answer),
                        sources: ask.sources,
                        model: ask.model,
                        request_id: Some(ask.request_id),
                        auth_mode: Some(
                            if matches!(ask_auth, AskAuth::Anonymous) {
                                "anonymous"
                            } else {
                                "oauth"
                            }
                            .into(),
                        ),
                        ..Default::default()
                    })
            }
        };
        match attempt {
            Ok(result) => return Ok(apply_source_limit(result, params.limit)),
            Err(SearchError::Aborted) => return Err(SearchError::Aborted),
            Err(_) if params.cx.cancel.is_cancelled() => return Err(SearchError::Aborted),
            Err(e) => last_error = Some(e),
        }
    }

    Err(last_error
        .unwrap_or_else(|| perplexity_error("No authentication method available.", Some(401))))
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "perplexity"
    }

    fn label(&self) -> &'static str {
        "Perplexity"
    }

    /// Auto-chain admission requires a direct Perplexity credential (`PERPLEXITY_COOKIES`, OAuth
    /// session, or API key). OpenRouter keys are never borrowed.
    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move {
            router::env_var("PERPLEXITY_COOKIES").is_some_and(|c| !c.trim().is_empty())
                || has_credential_source(&cx.env)
        }
        .boxed()
    }

    /// Explicit selection always runs: the anonymous ask endpoint needs no credential.
    fn is_explicitly_available<'a>(
        &'a self,
        _cx: &'a WebCx,
        _model: Option<&'a Model>,
    ) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_perplexity(params).boxed()
    }
}
