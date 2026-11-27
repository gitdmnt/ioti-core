//! Z.AI web search (omp `providers/zai.ts`): the remote MCP server's `web_search_prime` tool over
//! streamable HTTP (initialize → notifications/initialized → tools/call).

use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use serde_json::{Value, json};

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::date_to_age_seconds;

const ZAI_MCP_URL: &str = "https://api.z.ai/api/mcp/web_search_prime/mcp";
const ZAI_TOOL_NAME: &str = "web_search_prime";
const DEFAULT_NUM_RESULTS: u32 = 10;
const ZAI_MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// webSearchPrime exposes no native filter args, but its Bing-flavored backend parses the common
/// inline operators. Dates and language are left to the central post-filter.
const ZAI_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: false,
    site: true,
    in_url: true,
    in_title: true,
    in_text: false,
    filetype: true,
    date_range: false,
};

pub struct Provider;

fn zai_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("zai", message, status).into()
}

/// Trimmed non-empty string.
fn as_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Last JSON `data:` event of an SSE body, else the body as JSON.
fn parse_zai_mcp_response(raw_text: &str) -> Result<Value, SearchError> {
    let mut last = None;
    for line in raw_text.split('\n') {
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            last = Some(v);
        }
    }
    if let Some(v) = last {
        return Ok(v);
    }
    serde_json::from_str(raw_text)
        .map_err(|_| zai_error("Failed to parse Z.AI MCP response", Some(500)))
}

struct ZaiMcpPostResult {
    parsed: Option<Value>,
    session_id: Option<String>,
}

async fn post_zai_mcp(
    api_key: &str,
    method: &str,
    params: Value,
    session_id: Option<&str>,
    expect_response: bool,
) -> Result<ZaiMcpPostResult, SearchError> {
    let mut body = json!({ "jsonrpc": "2.0", "method": method, "params": params });
    if expect_response {
        body["id"] = json!(super::perplexity_auth::random_uuid());
    }
    let mut request = client()
        .post(ZAI_MCP_URL)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if let Some(id) = session_id {
        request = request.header("Mcp-Session-Id", id);
    }
    let response = request.json(&body).send().await?;

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text = response.text().await?;
        if let Some(c) = classify_provider_http_error("zai", status, &error_text) {
            return Err(c.into());
        }
        return Err(zai_error(
            format!("Z.AI MCP error ({status}): {error_text}"),
            Some(status),
        ));
    }

    let next_session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| session_id.map(str::to_string));
    if !expect_response {
        drop(response);
        return Ok(ZaiMcpPostResult {
            parsed: None,
            session_id: next_session_id,
        });
    }
    let text = response.text().await?;
    Ok(ZaiMcpPostResult {
        parsed: Some(parse_zai_mcp_response(&text)?),
        session_id: next_session_id,
    })
}

/// Validate a JSON-RPC payload, surfacing direct API errors and JSON-RPC errors.
fn read_json_rpc_payload(parsed: &Value) -> Result<&serde_json::Map<String, Value>, SearchError> {
    let record = parsed.as_object();
    let direct_code = record.and_then(|r| r.get("code")).and_then(Value::as_f64);
    let direct_message = record.and_then(|r| {
        as_string(r.get("msg"))
            .or_else(|| as_string(r.get("message")))
            .or_else(|| as_string(r.get("error_message")))
    });
    if record.and_then(|r| r.get("success")) == Some(&Value::Bool(false))
        && let Some(message) = direct_message
    {
        let code = direct_code
            .filter(|c| *c != 0.0)
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        return Err(zai_error(
            format!("Z.AI API error{code}: {message}"),
            direct_code.and_then(|c| u16::try_from(c as i64).ok()),
        ));
    }

    let Some(payload) = record else {
        return Err(zai_error("Failed to parse Z.AI MCP response", Some(500)));
    };
    if let Some(error) = payload.get("error").filter(|e| truthy(e)) {
        let code = error.get("code").and_then(Value::as_f64);
        let status = code.map_or(Some(400), |c| u16::try_from(c as i64).ok());
        let code_text = code
            .filter(|c| *c != 0.0)
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown error");
        return Err(zai_error(
            format!("Z.AI MCP error{code_text}: {message}"),
            status,
        ));
    }
    Ok(payload)
}

/// JS truthiness for JSON values.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

static MCP_ERROR_STATUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)MCP error\s*(-?\d+)").unwrap());

async fn call_zai_tool(api_key: &str, args: Value) -> Result<Value, SearchError> {
    let initialized = post_zai_mcp(
        api_key,
        "initialize",
        json!({
            "protocolVersion": ZAI_MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "omp-coding-agent", "version": "1.0.0" },
        }),
        None,
        true,
    )
    .await?;
    if let Some(parsed) = &initialized.parsed {
        read_json_rpc_payload(parsed)?;
    }

    post_zai_mcp(
        api_key,
        "notifications/initialized",
        json!({}),
        initialized.session_id.as_deref(),
        false,
    )
    .await?;

    let tool_call = post_zai_mcp(
        api_key,
        "tools/call",
        json!({ "name": ZAI_TOOL_NAME, "arguments": args }),
        initialized.session_id.as_deref(),
        true,
    )
    .await?;
    let parsed = tool_call.parsed.unwrap_or(Value::Null);
    let payload = read_json_rpc_payload(&parsed)?;
    let result = payload.get("result");
    if let Some(record) = result.and_then(Value::as_object)
        && record.get("isError") == Some(&Value::Bool(true))
    {
        let error_text = record
            .get("content")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| as_string(i.get("text")))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
            .trim()
            .to_string();
        let status = MCP_ERROR_STATUS
            .captures(&error_text)
            .and_then(|c| c[1].parse::<i64>().ok())
            .map_or(Some(400), |n| u16::try_from(n.abs()).ok());
        let message = if error_text.is_empty() {
            "Z.AI MCP tool call failed".to_string()
        } else {
            error_text
        };
        return Err(zai_error(message, status));
    }
    if let Some(result) = result {
        return Ok(result.clone());
    }
    Ok(parsed)
}

async fn call_zai_search(
    api_key: &str,
    query: &str,
    num_results: Option<u32>,
) -> Result<Value, SearchError> {
    let count = num_results.unwrap_or(DEFAULT_NUM_RESULTS);
    let attempts = [
        json!({ "query": query, "count": count }),
        json!({ "search_query": query, "count": count }),
        json!({ "search_query": query, "search_engine": "search-prime", "count": count }),
    ];
    let last = attempts.len() - 1;
    for (i, args) in attempts.into_iter().enumerate() {
        match call_zai_tool(api_key, args).await {
            Ok(v) => return Ok(v),
            Err(SearchError::Provider(e)) if i < last => {
                let message = e.message.to_lowercase();
                let looks_like_arg_error = e.status == Some(400)
                    || ["invalid", "argument", "search_query", "query"]
                        .iter()
                        .any(|w| message.contains(w));
                if !looks_like_arg_error {
                    return Err(e.into());
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(zai_error("Z.AI search failed", Some(500)))
}

fn get_search_results(value: &Value) -> &[Value] {
    match value {
        Value::Array(a) => a,
        Value::Object(o) => o
            .get("search_result")
            .and_then(Value::as_array)
            .or_else(|| o.get("results").and_then(Value::as_array))
            .map_or(&[], Vec::as_slice),
        _ => &[],
    }
}

struct ParsedPayload {
    results: Vec<Value>,
    answer: Option<String>,
    request_id: Option<String>,
}

fn parse_search_payload(raw_result: &Value) -> ParsedPayload {
    let mut candidates: Vec<Value> = vec![raw_result.clone()];
    let mut text_parts: Vec<String> = Vec::new();

    if let Some(obj) = raw_result.as_object() {
        for key in ["structuredContent", "data", "result"] {
            if let Some(v) = obj.get(key).filter(|v| truthy(v)) {
                candidates.push(v.clone());
            }
        }
        if let Some(content) = obj.get("content").and_then(Value::as_array) {
            for part in content {
                let Some(text) = as_string(part.get("text")) else {
                    continue;
                };
                match serde_json::from_str::<Value>(&text) {
                    Ok(mut parsed) => {
                        // A decoded string may itself be another JSON payload, else answer text.
                        if let Value::String(s) = &parsed
                            && let Ok(inner) = serde_json::from_str::<Value>(s)
                        {
                            parsed = inner;
                        }
                        if get_search_results(&parsed).is_empty() {
                            text_parts.push(text);
                        }
                        candidates.push(parsed);
                    }
                    // Non-JSON content is preserved as answer text.
                    Err(_) => text_parts.push(text),
                }
            }
        }
    }

    let answer = (!text_parts.is_empty()).then(|| text_parts.join("\n\n"));
    for candidate in &candidates {
        let results = get_search_results(candidate);
        if !results.is_empty() {
            let request_id = candidate.as_object().and_then(|o| {
                ["request_id", "requestId", "id"]
                    .iter()
                    .find_map(|k| o.get(*k).filter(|v| !v.is_null()))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
            return ParsedPayload {
                results: results.to_vec(),
                answer,
                request_id,
            };
        }
    }
    ParsedPayload {
        results: Vec::new(),
        answer,
        request_id: None,
    }
}

fn to_sources(results: &[Value]) -> Vec<SearchSource> {
    let mut sources = Vec::new();
    for result in results {
        let Some(url) = as_string(result.get("link")).or_else(|| as_string(result.get("url")))
        else {
            continue;
        };
        let published_date = as_string(result.get("publish_date"))
            .or_else(|| as_string(result.get("publishedDate")));
        sources.push(SearchSource {
            title: as_string(result.get("title")).unwrap_or_else(|| url.clone()),
            snippet: as_string(result.get("content")),
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            author: as_string(result.get("media")),
            url,
        });
    }
    sources
}

async fn search_zai(
    query: &str,
    num_results: Option<u32>,
    params: &SearchParams<'_>,
) -> Result<SearchResponse, SearchError> {
    let Some(key) = params.cx.env.credential("zai").await else {
        return Err(SearchError::Other(
            "Z.AI credentials not found. Set ZAI_API_KEY or login with 'omp /login zai'.".into(),
        ));
    };
    // Each MCP POST carries its own hard timeout in omp; one bound over the exchange here.
    let fut = call_zai_search(&key, query, num_results);
    let raw_result = cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;
    let payload = parse_search_payload(&raw_result);
    let mut sources = to_sources(&payload.results);
    if let Some(n) = num_results.filter(|n| *n > 0) {
        sources.truncate(n as usize);
    }
    Ok(SearchResponse {
        provider: "zai".into(),
        answer: payload.answer,
        sources,
        request_id: payload.request_id,
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "zai"
    }

    fn label(&self) -> &'static str {
        "Z.AI"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.auth.status().iter().any(|s| s.provider == "zai") }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            let parsed = params.parsed;
            let query = if parsed.has_directives {
                format_query(parsed, &ZAI_QUERY_SYNTAX)
            } else {
                params.query.to_string()
            };
            search_zai(&query, params.num_search_results.or(params.limit), params).await
        }
        .boxed()
    }
}
