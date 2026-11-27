//! Exa web search (omp `providers/exa.ts`): the Search API with a credential, else Exa's
//! unauthenticated public MCP. Per-result summaries are synthesized into `answer`.

use std::sync::LazyLock;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use serde_json::{Map, Value, json};

use super::perplexity::SseEvents;
use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client, sleep, try_parse_json};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::date_to_age_seconds;

const EXA_API_URL: &str = "https://api.exa.ai/search";
const EXA_MCP_URL: &str = "https://mcp.exa.ai/mcp";
const EXA_MCP_SOURCE: &str = "oh-my-pi";
const MAX_EXA_SNIPPET_CHARS: usize = 500;
const DEFAULT_EXA_SEARCH_DELAY_MS: f64 = 1000.0;
/// Maximum number of per-result summaries in the synthesized answer.
const MAX_ANSWER_SUMMARIES: usize = 3;

pub struct Provider;

/// Earliest time (unix ms) the next Exa request may start. Holding the lock while waiting
/// serializes callers, like omp's promise chain.
static NEXT_EXA_SEARCH_REQUEST_AT: tokio::sync::Mutex<i64> = tokio::sync::Mutex::const_new(0);

fn configured_exa_search_delay_ms(cx: &WebCx) -> i64 {
    let delay = cx
        .env
        .setting::<f64>("exa.searchDelayMs")
        .unwrap_or(DEFAULT_EXA_SEARCH_DELAY_MS);
    if delay.is_finite() && delay > 0.0 {
        delay.floor() as i64
    } else {
        0
    }
}

/// Minimum spacing between Exa requests (`exa.searchDelayMs`; 0 disables pacing).
async fn wait_for_exa_search_slot(cx: &WebCx) -> Result<(), SearchError> {
    let delay_ms = configured_exa_search_delay_ms(cx);
    if delay_ms <= 0 {
        return Ok(());
    }
    let mut next = cancellable(&cx.cancel, NEXT_EXA_SEARCH_REQUEST_AT.lock()).await?;
    let wait_ms = *next - chrono::Utc::now().timestamp_millis();
    if wait_ms > 0 {
        sleep(&cx.cancel, Duration::from_millis(wait_ms as u64)).await?;
    }
    *next = chrono::Utc::now().timestamp_millis() + delay_ms;
    Ok(())
}

#[derive(Default)]
struct ExaSearchParams {
    query: String,
    num_results: Option<u32>,
    include_domains: Vec<String>,
    exclude_domains: Vec<String>,
    start_published_date: Option<String>,
    end_published_date: Option<String>,
}

fn is_search_response(data: &Value) -> bool {
    data.as_object().is_some_and(|o| {
        ["results", "statuses", "costDollars", "searchTime"]
            .iter()
            .any(|k| o.contains_key(*k))
    })
}

/// omp `normalizeMcpToolPayload`: the first search-response-shaped candidate, else the payload.
fn normalize_mcp_tool_payload(payload: &Value) -> Value {
    let mut candidates: Vec<Value> = Vec::new();
    if let Some(root) = payload.as_object() {
        for key in ["structuredContent", "data", "result"] {
            if let Some(v) = root.get(key) {
                candidates.push(v.clone());
            }
        }
        candidates.push(payload.clone());
        if let Some(content) = root.get("content").and_then(Value::as_array) {
            for part in content.iter().filter_map(Value::as_object) {
                let Some(text) = part.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if text.trim().is_empty() {
                    continue;
                }
                if let Some(parsed) = try_parse_json::<Value>(text).filter(|v| !v.is_null()) {
                    candidates.push(parsed);
                }
            }
        }
    } else {
        candidates.push(payload.clone());
    }
    candidates
        .into_iter()
        .find(is_search_response)
        .unwrap_or_else(|| payload.clone())
}

fn parse_optional_field(section: &str, label: &str) -> Option<Option<String>> {
    let re = Regex::new(&format!(r"(?:^|\n){}:\s*([^\n]*)", regex::escape(label))).ok()?;
    let value = re.captures(section)?[1].trim().to_string();
    Some((!value.is_empty()).then_some(value))
}

static TEXT_FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)(?:^|\n)Text:\s*(.*)$").unwrap());
static SECTION_BREAK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{2,}").unwrap());
static SECTION_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Title:\s*[^\n]*(?:\n(?:URL|Author|Published Date|Text):)").unwrap()
});

fn parse_text_field(section: &str) -> Option<Option<String>> {
    let value = TEXT_FIELD_RE.captures(section)?[1].trim().to_string();
    Some((!value.is_empty()).then_some(value))
}

/// Split on blank-line runs that precede a `Title:` record header.
fn split_sections(text: &str) -> Vec<&str> {
    let mut sections = Vec::new();
    let mut start = 0;
    for m in SECTION_BREAK_RE.find_iter(text) {
        if SECTION_START_RE.is_match(&text[m.end()..]) {
            sections.push(&text[start..m.start()]);
            start = m.end();
        }
    }
    sections.push(&text[start..]);
    sections
}

/// Parse the MCP tool's plain-text `Title:/URL:/Author:/Published Date:/Text:` records.
fn parse_exa_mcp_text_payload(payload: &Value) -> Option<Value> {
    let content = payload.as_object()?.get("content")?.as_array()?;
    let text_blocks: Vec<String> = content
        .iter()
        .map(|item| {
            item.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    if text_blocks.is_empty() {
        return None;
    }
    let joined = text_blocks.join("\n\n");
    let mut results = Vec::new();
    for section in split_sections(&joined)
        .into_iter()
        .map(str::trim)
        .filter(|s| s.starts_with("Title:"))
    {
        let title = parse_optional_field(section, "Title").flatten();
        let url = parse_optional_field(section, "URL").flatten();
        let author = parse_optional_field(section, "Author").flatten();
        let published_date = parse_optional_field(section, "Published Date").flatten();
        let text = parse_text_field(section).flatten();
        if title.is_none() && url.is_none() && text.is_none() {
            continue;
        }
        let mut r = Map::new();
        for (k, v) in [
            ("title", title),
            ("url", url),
            ("author", author),
            ("publishedDate", published_date),
            ("text", text),
        ] {
            if let Some(v) = v {
                r.insert(k.into(), json!(v));
            }
        }
        results.push(Value::Object(r));
    }
    (!results.is_empty()).then(|| json!({ "results": results }))
}

fn str_field<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str)
}

/// Answer from up to three per-result summaries; `None` when none are non-empty.
fn synthesize_answer(results: &[&Value]) -> Option<String> {
    let mut parts = Vec::new();
    for r in results {
        if parts.len() >= MAX_ANSWER_SUMMARIES {
            break;
        }
        let Some(summary) = str_field(r, "summary")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let title = str_field(r, "title")
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .or_else(|| str_field(r, "url").filter(|u| !u.is_empty()))
            .unwrap_or("Untitled");
        parts.push(format!("**{title}**: {summary}"));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn build_exa_request_body(params: &ExaSearchParams) -> Value {
    let mut body = json!({
        "query": params.query,
        "numResults": params.num_results.unwrap_or(10),
        "type": "auto",
        "contents": { "summary": { "query": params.query } },
    });
    if !params.include_domains.is_empty() {
        body["includeDomains"] = json!(params.include_domains);
    }
    if !params.exclude_domains.is_empty() {
        body["excludeDomains"] = json!(params.exclude_domains);
    }
    if let Some(d) = params
        .start_published_date
        .as_deref()
        .filter(|d| !d.is_empty())
    {
        body["startPublishedDate"] = json!(d);
    }
    if let Some(d) = params
        .end_published_date
        .as_deref()
        .filter(|d| !d.is_empty())
    {
        body["endPublishedDate"] = json!(d);
    }
    body
}

async fn with_timeout<T>(
    p: &SearchParams<'_>,
    fut: impl Future<Output = Result<T, SearchError>>,
) -> Result<T, SearchError> {
    cancellable(&p.cx.cancel, tokio::time::timeout(p.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

async fn call_exa_search(
    api_key: &str,
    params: &ExaSearchParams,
    p: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let body = build_exa_request_body(params);
    wait_for_exa_search_slot(p.cx).await?;
    with_timeout(p, async {
        let response = client()
            .post(EXA_API_URL)
            .header("Content-Type", "application/json")
            .header("x-api-key", api_key)
            .json(&body)
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text = response.text().await?;
            if let Some(c) = classify_provider_http_error("exa", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "exa",
                format!("Exa API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        Ok(response.json::<Value>().await?)
    })
    .await
}

fn build_exa_mcp_args(params: &ExaSearchParams) -> Value {
    let mut parts = vec![params.query.clone()];
    for d in params
        .include_domains
        .iter()
        .map(|d| d.trim())
        .filter(|d| !d.is_empty())
    {
        parts.push(format!("site:{d}"));
    }
    for d in params
        .exclude_domains
        .iter()
        .map(|d| d.trim())
        .filter(|d| !d.is_empty())
    {
        parts.push(format!("-site:{d}"));
    }
    if let Some(d) = params
        .start_published_date
        .as_deref()
        .filter(|d| !d.is_empty())
    {
        parts.push(format!("after:{d}"));
    }
    if let Some(d) = params
        .end_published_date
        .as_deref()
        .filter(|d| !d.is_empty())
    {
        parts.push(format!("before:{d}"));
    }
    let mut args = json!({ "query": parts.join(" ") });
    if let Some(n) = params.num_results {
        args["numResults"] = json!(n);
    }
    args
}

/// Validate one JSON-RPC message; `Ok(None)` for requests/notifications (omp `decodeJsonRpcResponse`).
fn decode_json_rpc_response(message: &Value) -> Result<Option<&Value>, SearchError> {
    let malformed = |what: &str| SearchError::Other(format!("Malformed JSON-RPC {what}"));
    let Some(obj) = message
        .as_object()
        .filter(|o| o.get("jsonrpc") == Some(&json!("2.0")))
    else {
        return Err(malformed("message"));
    };
    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    if let Some(method) = obj.get("method") {
        let bad_id = obj
            .get("id")
            .is_some_and(|id| !id.is_string() && !id.is_number());
        let bad_params = obj
            .get("params")
            .is_some_and(|p| !p.is_object() && !p.is_array());
        if !method.is_string() || has_result || has_error || bad_id || bad_params {
            return Err(malformed("request"));
        }
        return Ok(None);
    }
    if !obj
        .get("id")
        .is_some_and(|id| id.is_string() || id.is_number())
        || has_result == has_error
    {
        return Err(malformed("response"));
    }
    if has_error && !obj.get("error").is_some_and(Value::is_object) {
        return Err(malformed("response"));
    }
    Ok(Some(message))
}

/// The JSON-RPC response matching `id` from a JSON or SSE body (omp `readMcpJsonRpcResponse`).
async fn read_mcp_json_rpc_response(
    response: reqwest::Response,
    id: &str,
    cx: &WebCx,
) -> Result<Value, SearchError> {
    let mut saw_unmatched = false;
    let mut select = |payload: &Value| -> Result<Option<Value>, SearchError> {
        let messages: Vec<&Value> = match payload {
            Value::Array(a) => a.iter().collect(),
            v => vec![v],
        };
        for m in messages {
            if let Some(decoded) = decode_json_rpc_response(m)? {
                if decoded.get("id") == Some(&json!(id)) {
                    return Ok(Some(decoded.clone()));
                }
                saw_unmatched = true;
            }
        }
        Ok(None)
    };
    let is_sse = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        let mut events = SseEvents::new(response);
        while let Some(data) = cancellable(&cx.cancel, events.next()).await?? {
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                break;
            }
            let payload: Value = serde_json::from_str(&data)?;
            if let Some(m) = select(&payload)? {
                return Ok(m);
            }
        }
    } else {
        let payload: Value = cancellable(&cx.cancel, response.json()).await??;
        if let Some(m) = select(&payload)? {
            return Ok(m);
        }
    }
    if saw_unmatched {
        return Err(SearchError::Other(
            "MCP response ID did not match request ID".into(),
        ));
    }
    Err(SearchError::Other(
        "MCP response did not include a result or error".into(),
    ))
}

async fn call_exa_mcp_search(
    params: &ExaSearchParams,
    p: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let mut url = url::Url::parse(EXA_MCP_URL).expect("static url");
    {
        let mut q = url.query_pairs_mut();
        if let Some(key) = router::env_var("EXA_API_KEY").filter(|k| !k.is_empty()) {
            q.append_pair("exaApiKey", &key);
        }
        q.append_pair("tools", "web_search_exa");
    }
    wait_for_exa_search_slot(p.cx).await?;
    let request_id = format!("{:x}", rand::random::<u64>());
    let body = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "tools/call",
        "params": { "name": "web_search_exa", "arguments": build_exa_mcp_args(params) },
    });
    let mcp_response = with_timeout(p, async {
        let response = client()
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("x-exa-source", EXA_MCP_SOURCE)
            .json(&body)
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text = response.text().await?;
            if let Some(c) = classify_provider_http_error("exa", status, &error_text) {
                return Err(c.into());
            }
            if status == 429 {
                return Err(SearchProviderError::new(
                    "exa",
                    "exa: MCP rate limit reached (429); configure an Exa API key for higher limits",
                    Some(status),
                )
                .into());
            }
            return Err(SearchProviderError::new(
                "exa",
                format!("Exa MCP request failed ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        read_mcp_json_rpc_response(response, &request_id, p.cx).await
    })
    .await?;

    if let Some(error) = mcp_response.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("undefined");
        return Err(SearchError::Other(format!("MCP error: {message}")));
    }
    let result = mcp_response.get("result").cloned().unwrap_or(Value::Null);
    if result.get("isError") == Some(&Value::Bool(true)) {
        let message = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|i| {
                    (i.get("type") == Some(&json!("text")))
                        .then(|| str_field(i, "text"))
                        .flatten()
                        .map(|t| t.trim().to_string())
                })
            })
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "Exa MCP returned an error".into());
        return Err(SearchProviderError::new("exa", message, None).into());
    }
    let payload = normalize_mcp_tool_payload(&result);
    if is_search_response(&payload) {
        return Ok(payload);
    }
    if let Some(parsed) = parse_exa_mcp_text_payload(&payload) {
        return Ok(parsed);
    }
    Err(SearchError::Other(
        "Exa MCP search returned unexpected response shape.".into(),
    ))
}

async fn search_exa(
    params: &ExaSearchParams,
    p: &SearchParams<'_>,
) -> Result<SearchResponse, SearchError> {
    let response = match p.cx.env.credential("exa").await {
        Some(key) => call_exa_search(&key, params, p).await?,
        None => call_exa_mcp_search(params, p).await?,
    };

    let results: Vec<&Value> = response
        .get("results")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let with_url: Vec<&Value> = results
        .iter()
        .copied()
        .filter(|r| str_field(r, "url").is_some_and(|u| !u.is_empty()))
        .collect();

    let mut sources = Vec::new();
    for result in &with_url {
        let url = str_field(result, "url").unwrap_or_default();
        let highlights = result.get("highlights").and_then(Value::as_array).map(|h| {
            h.iter()
                .map(|x| x.as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ")
        });
        let snippet = str_field(result, "summary")
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                str_field(result, "text")
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or(highlights.filter(|h| !h.is_empty()))
            .map(|s| s.chars().take(MAX_EXA_SNIPPET_CHARS).collect());
        let published_date = str_field(result, "publishedDate").map(str::to_string);
        sources.push(SearchSource {
            title: str_field(result, "title").unwrap_or(url).to_string(),
            url: url.to_string(),
            snippet,
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            author: str_field(result, "author").map(str::to_string),
        });
    }
    if let Some(n) = params.num_results.filter(|n| *n > 0) {
        sources.truncate(n as usize);
    }

    Ok(SearchResponse {
        provider: "exa".into(),
        answer: synthesize_answer(&with_url),
        sources,
        request_id: str_field(&response, "requestId").map(str::to_string),
        ..Default::default()
    })
}

/// Map directives onto Exa's native parameters: `site:`/`-site:` → include/excludeDomains (bare
/// hosts), `after:`/`before:` → start/endPublishedDate. Exa's neural search prefers natural
/// language, so the query keeps quoted phrases only. Directive-free queries pass through verbatim.
fn directive_params(parsed: &StructuredQuery) -> ExaSearchParams {
    if !parsed.has_directives {
        return ExaSearchParams {
            query: parsed.raw.clone(),
            ..Default::default()
        };
    }
    let hosts = |sites: &[String]| {
        let mut out: Vec<String> = Vec::new();
        for h in sites
            .iter()
            .map(|s| s.split('/').next().unwrap_or("").to_string())
        {
            if !out.contains(&h) {
                out.push(h);
            }
        }
        out
    };
    ExaSearchParams {
        query: format_query(
            parsed,
            &QuerySyntax {
                phrases: true,
                ..Default::default()
            },
        ),
        include_domains: hosts(&parsed.sites),
        exclude_domains: hosts(&parsed.excluded_sites),
        start_published_date: parsed.after.clone(),
        end_published_date: parsed.before.clone(),
        num_results: None,
    }
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "exa"
    }

    fn label(&self) -> &'static str {
        "Exa"
    }

    /// Available unless `exa.enabled` is false: without a credential, search runs through the
    /// unauthenticated public MCP.
    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.setting::<bool>("exa.enabled") != Some(false) }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            let exa = ExaSearchParams {
                num_results: params.num_search_results.or(params.limit),
                ..directive_params(params.parsed)
            };
            search_exa(&exa, params).await
        }
        .boxed()
    }
}
