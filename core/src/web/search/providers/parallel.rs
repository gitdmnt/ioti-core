//! Parallel web search (omp `providers/parallel.ts`): the beta Search API with a credential, else
//! the keyless public MCP endpoint.

use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use router::Model;
use serde_json::{Value, json};

use super::utils::{classify_provider_http_error, site_hosts, to_search_sources};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, recency_after_date};
use crate::web::services::parallel::{
    PARALLEL_SEARCH_URL, ParallelSearchResult, find_parallel_api_key,
    parse_parallel_search_payload, post_parallel,
};

const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 40;
const PARALLEL_MCP_URL: &str = "https://search.parallel.ai/mcp";
const USER_AGENT: &str = concat!("omp/", env!("CARGO_PKG_VERSION"));

/// Natural-language objective: no field operators.
const PARALLEL_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: true,
    site: false,
    in_url: false,
    in_title: false,
    in_text: false,
    filetype: false,
    date_range: false,
};
/// The public MCP takes search operators in `search_queries` instead of REST `source_policy`.
const PARALLEL_MCP_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    site: true,
    date_range: true,
    ..PARALLEL_QUERY_SYNTAX
};

pub struct Provider;

fn provider_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("parallel", message, status).into()
}

/// `site:`/`-site:`/`after:` and recency as Parallel's `source_policy`. An explicit `after:` wins.
/// `exclude_domains` is ignored by Parallel when `include_domains` is set, so it is sent only
/// without an allow list (the central filter enforces exclusions regardless).
fn to_source_policy(parsed: &StructuredQuery, recency: Option<Recency>) -> Option<Value> {
    let mut policy = serde_json::Map::new();
    let include = site_hosts(&parsed.sites);
    let exclude = site_hosts(&parsed.excluded_sites);
    if !include.is_empty() {
        policy.insert("include_domains".into(), json!(include));
    } else if !exclude.is_empty() {
        policy.insert("exclude_domains".into(), json!(exclude));
    }
    if let Some(after) = parsed
        .after
        .clone()
        .or_else(|| recency.map(recency_after_date))
    {
        policy.insert("after_date".into(), json!(after));
    }
    (!policy.is_empty()).then_some(Value::Object(policy))
}

/// Pick the JSON-RPC response matching `id` from one message or a batch.
fn select_response(
    payload: &Value,
    id: &str,
    saw_unmatched: &mut bool,
) -> Result<Option<Value>, String> {
    let messages: Vec<&Value> = match payload {
        Value::Array(a) => a.iter().collect(),
        v => vec![v],
    };
    for m in messages {
        let Some(obj) = m
            .as_object()
            .filter(|o| o.get("jsonrpc") == Some(&json!("2.0")))
        else {
            return Err("Malformed JSON-RPC message".into());
        };
        if obj.contains_key("method") {
            continue;
        }
        if (obj.contains_key("result")) == (obj.contains_key("error")) {
            return Err("Malformed JSON-RPC response".into());
        }
        match obj.get("id") {
            Some(Value::String(s)) if s == id => return Ok(Some(m.clone())),
            Some(Value::String(_) | Value::Number(_)) => *saw_unmatched = true,
            _ => return Err("Malformed JSON-RPC response".into()),
        }
    }
    Ok(None)
}

/// JSON-RPC `tools/call web_search` against the public MCP (omp `callMCP`): JSON or SSE response.
async fn call_mcp(arguments: Value) -> Result<Value, SearchError> {
    let id = format!("{:x}", rand::random::<u64>());
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": "web_search", "arguments": arguments },
    });
    let response = client()
        .post(PARALLEL_MCP_URL)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("User-Agent", USER_AGENT)
        .json(&body)
        .send()
        .await?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text = response.text().await?;
        if let Some(c) = classify_provider_http_error("parallel", status, &error_text) {
            return Err(c.into());
        }
        if status == 429 {
            return Err(provider_error(
                "parallel: MCP rate limit reached (429); configure a Parallel API key for higher limits",
                Some(status),
            ));
        }
        return Err(provider_error(
            format!("Parallel MCP request failed ({status}): {error_text}"),
            Some(status),
        ));
    }
    let parse_error = || provider_error("Failed to parse Parallel MCP response", None);
    let is_sse = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.to_ascii_lowercase().contains("text/event-stream"));
    let mut saw_unmatched = false;
    if is_sse {
        let mut stream = response.bytes_stream();
        let mut buf = String::new();
        let mut data = Vec::<String>::new();
        while let Some(chunk) = stream.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk?));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].trim_end_matches('\r').to_string();
                buf.drain(..=pos);
                if let Some(d) = line.strip_prefix("data:") {
                    data.push(d.strip_prefix(' ').unwrap_or(d).to_string());
                    continue;
                }
                if !line.is_empty() {
                    continue;
                }
                let event = data.join("\n");
                data.clear();
                if event.is_empty() {
                    continue;
                }
                if event == "[DONE]" {
                    break;
                }
                let payload: Value = serde_json::from_str(&event).map_err(|_| parse_error())?;
                if let Some(m) =
                    select_response(&payload, &id, &mut saw_unmatched).map_err(|_| parse_error())?
                {
                    return Ok(m);
                }
            }
        }
    } else {
        let payload: Value =
            serde_json::from_str(&response.text().await?).map_err(|_| parse_error())?;
        if let Some(m) =
            select_response(&payload, &id, &mut saw_unmatched).map_err(|_| parse_error())?
        {
            return Ok(m);
        }
    }
    Err(parse_error())
}

async fn search_with_public_mcp(
    objective: &str,
    queries: &[String],
    params: &SearchParams<'_>,
) -> Result<ParallelSearchResult, SearchError> {
    let mut arguments = json!({ "objective": objective, "search_queries": queries });
    if let Some(name) = params
        .model
        .map(|m| m.id.as_str())
        .filter(|n| n.len() <= 100)
    {
        arguments["model_name"] = json!(name);
    }
    let response = call_mcp(arguments).await?;
    if let Some(err) = response.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(provider_error(format!("Parallel MCP error: {msg}"), None));
    }
    let Some(result) = response.get("result").filter(|r| r.is_object()) else {
        return Err(provider_error(
            "Parallel MCP search returned an unexpected response shape.",
            None,
        ));
    };
    let content: Vec<&Value> = result
        .get("content")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|i| i.get("type").is_some_and(Value::is_string))
                .collect()
        })
        .unwrap_or_default();
    fn text_of<'v>(i: &&'v Value) -> Option<&'v str> {
        (i.get("type") == Some(&json!("text")))
            .then(|| i.get("text").and_then(Value::as_str))
            .flatten()
    }
    if result.get("isError") == Some(&Value::Bool(true)) {
        let msg = content
            .iter()
            .find_map(text_of)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("Parallel MCP returned an error");
        return Err(provider_error(msg, None));
    }
    if let Some(structured) = result.get("structuredContent") {
        return parse_parallel_search_payload(structured, false);
    }
    for text in content.iter().filter_map(text_of) {
        if let Ok(payload) = serde_json::from_str::<Value>(text) {
            return parse_parallel_search_payload(&payload, false);
        }
    }
    parse_parallel_search_payload(&json!({ "results": [] }), false)
}

async fn search_parallel(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let parsed = params.parsed;
    // Directives are removed only where Parallel has a native equivalent.
    let query = if parsed.has_directives {
        format_query(parsed, &PARALLEL_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let source_policy = to_source_policy(parsed, params.recency);
    let raw_mcp_query = if parsed.has_directives {
        format_query(parsed, &PARALLEL_MCP_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let policy_after = source_policy
        .as_ref()
        .and_then(|p| p.get("after_date"))
        .and_then(Value::as_str);
    let mcp_query = match policy_after {
        Some(after) if parsed.after.is_none() => format!("{raw_mcp_query} after:{after}"),
        _ => raw_mcp_query,
    };

    let result = match find_parallel_api_key(&params.cx.env).await {
        None => {
            let fut = search_with_public_mcp(&query, std::slice::from_ref(&mcp_query), params);
            cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
                .await?
                .map_err(|_| SearchError::Other("The operation timed out.".into()))??
        }
        Some(key) => {
            let mut body = json!({
                "objective": query,
                "search_queries": [query],
                "mode": "fast",
                "excerpts": { "max_chars_per_result": 10_000 },
            });
            if let Some(p) = source_policy {
                body["source_policy"] = p;
            }
            let rest = async {
                let payload = post_parallel(
                    PARALLEL_SEARCH_URL,
                    &key,
                    &body,
                    "search",
                    params.timeout,
                    params.cx,
                )
                .await?;
                parse_parallel_search_payload(&payload, false)
            };
            match rest.await {
                Err(SearchError::Provider(e)) => {
                    if let Some(status) = e.status
                        && let Some(c) =
                            classify_provider_http_error("parallel", status, &e.message)
                    {
                        return Err(c.into());
                    }
                    return Err(SearchError::Provider(e));
                }
                r => r?,
            }
        }
    };

    let sources = result
        .sources
        .into_iter()
        .map(|s| SearchSource {
            title: s.title,
            url: s.url,
            snippet: s.snippet,
            published_date: s.published_date,
            ..Default::default()
        })
        .collect();
    Ok(SearchResponse {
        provider: "parallel".into(),
        sources: to_search_sources(sources, num_results as usize),
        request_id: Some(result.request_id),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "parallel"
    }

    fn label(&self) -> &'static str {
        "Parallel"
    }

    /// Always available: without a credential, search runs through the keyless public MCP.
    fn is_available<'a>(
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
        search_parallel(params).boxed()
    }
}
