//! Parallel API client (omp `web/parallel.ts`): beta Search and Extract endpoints.

use std::time::Duration;

use serde_json::{Value, json};

use crate::web::http::{cancellable, client};
use crate::web::search::types::{
    DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS, SearchError, SearchProviderError,
};
use crate::web::{WebCx, WebEnv};

pub const PARALLEL_SEARCH_URL: &str = "https://api.parallel.ai/v1beta/search";
const PARALLEL_EXTRACT_URL: &str = "https://api.parallel.ai/v1beta/extract";
pub const PARALLEL_BETA_HEADER: &str = "search-extract-2025-10-10";

#[derive(Clone, Debug, Default)]
pub struct ParallelUsageItem {
    pub name: Option<String>,
    pub count: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelSearchSource {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
    pub published_date: Option<String>,
    pub excerpts: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelSearchResult {
    pub request_id: String,
    pub sources: Vec<ParallelSearchSource>,
    pub warnings: Vec<String>,
    pub usage: Vec<ParallelUsageItem>,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelExtractDocument {
    pub url: String,
    pub title: Option<String>,
    pub published_date: Option<String>,
    pub excerpts: Vec<String>,
    pub full_content: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelExtractErrorEntry {
    pub url: String,
    pub error_type: Option<String>,
    pub http_status_code: Option<f64>,
    pub content: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelExtractResult {
    pub request_id: String,
    pub results: Vec<ParallelExtractDocument>,
    pub errors: Vec<ParallelExtractErrorEntry>,
    pub warnings: Vec<String>,
    pub usage: Vec<ParallelUsageItem>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParallelSearchMode {
    #[default]
    Fast,
    Research,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelSearchOptions {
    pub mode: ParallelSearchMode,
    pub max_chars_per_result: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct ParallelExtractOptions {
    pub objective: Option<String>,
    pub search_queries: Option<Vec<String>>,
    /// Defaults to `true`.
    pub excerpts: Option<bool>,
    /// Defaults to `false`.
    pub full_content: Option<bool>,
}

/// `ParallelApiError`: message plus optional HTTP status.
pub fn parallel_api_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchError::Provider(SearchProviderError::new("parallel", message, status))
}

fn get_string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn get_number(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

fn get_object_array<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|i| i.is_object())
}

fn get_string_array(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|i| i.as_str().map(str::to_string))
        .collect()
}

fn extract_parallel_error_message(payload: &Value) -> Option<String> {
    if !payload.is_object() {
        return None;
    }
    let direct = get_string(payload, "message")
        .or_else(|| get_string(payload, "detail"))
        .or_else(|| get_string(payload, "error"));
    if let Some(d) = direct
        && !d.trim().is_empty()
    {
        return Some(d.trim().to_string());
    }
    if let Some(err) = payload.get("error").filter(|e| e.is_object()) {
        let nested = get_string(err, "message").or_else(|| get_string(err, "detail"));
        if let Some(n) = nested
            && !n.trim().is_empty()
        {
            return Some(n.trim().to_string());
        }
    }
    None
}

fn create_parallel_api_error(status: u16, detail: Option<&str>) -> SearchError {
    match detail {
        Some(d) if !d.is_empty() => {
            parallel_api_error(format!("Parallel API error ({status}): {d}"), Some(status))
        }
        _ => parallel_api_error(format!("Parallel API error ({status})"), Some(status)),
    }
}

pub fn parse_parallel_error_response(status: u16, text: &str) -> SearchError {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return create_parallel_api_error(status, None);
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(payload) => {
            let msg =
                extract_parallel_error_message(&payload).unwrap_or_else(|| trimmed.to_string());
            create_parallel_api_error(status, Some(&msg))
        }
        Err(_) => create_parallel_api_error(status, Some(trimmed)),
    }
}

/// `"search"` or `"extract"` operation body parse.
pub fn parse_parallel_json_response(text: &str, operation: &str) -> Result<Value, SearchError> {
    serde_json::from_str(text).map_err(|e| {
        parallel_api_error(
            format!("Parallel {operation} returned invalid JSON: {e}"),
            None,
        )
    })
}

fn parse_warnings(payload: Option<&Value>) -> Vec<String> {
    let Some(items) = payload.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => get_string(item, "message").or_else(|| get_string(item, "warning")),
            _ => None,
        })
        .collect()
}

fn parse_usage_items(payload: Option<&Value>) -> Vec<ParallelUsageItem> {
    let Some(items) = payload.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|i| i.is_object())
        .map(|i| ParallelUsageItem {
            name: get_string(i, "name"),
            count: get_number(i, "count"),
        })
        .collect()
}

/// Parse a search payload; `parse_metadata` (default true in omp) controls warnings/usage.
pub fn parse_parallel_search_payload(
    payload: &Value,
    parse_metadata: bool,
) -> Result<ParallelSearchResult, SearchError> {
    if !payload.is_object() {
        return Err(parallel_api_error(
            "Parallel search returned an invalid response payload.",
            None,
        ));
    }
    let sources = get_object_array(payload, "results")
        .filter_map(|item| {
            let url = get_string(item, "url")?;
            let excerpts = get_string_array(item, "excerpts");
            let snippet = (!excerpts.is_empty()).then(|| excerpts.join("\n\n"));
            Some(ParallelSearchSource {
                title: get_string(item, "title").unwrap_or_else(|| url.clone()),
                url,
                snippet,
                published_date: get_string(item, "publish_date"),
                excerpts,
            })
        })
        .collect();
    Ok(ParallelSearchResult {
        request_id: get_string(payload, "search_id").unwrap_or_default(),
        sources,
        warnings: if parse_metadata {
            parse_warnings(payload.get("warnings"))
        } else {
            Vec::new()
        },
        usage: if parse_metadata {
            parse_usage_items(payload.get("usage"))
        } else {
            Vec::new()
        },
    })
}

pub async fn find_parallel_api_key(env: &WebEnv) -> Option<String> {
    env.credential("parallel").await
}

/// Excerpts joined, else the full content, trimmed.
pub fn get_parallel_extract_content(document: &ParallelExtractDocument) -> String {
    let excerpts = document
        .excerpts
        .iter()
        .filter(|e| !e.trim().is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n\n");
    let excerpts = excerpts.trim();
    if !excerpts.is_empty() {
        return excerpts.to_string();
    }
    document
        .full_content
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

fn parse_extract_payload(payload: &Value) -> Result<ParallelExtractResult, SearchError> {
    if !payload.is_object() {
        return Err(parallel_api_error(
            "Parallel extract returned an invalid response payload.",
            None,
        ));
    }
    let results = get_object_array(payload, "results")
        .filter_map(|item| {
            Some(ParallelExtractDocument {
                url: get_string(item, "url")?,
                title: get_string(item, "title"),
                published_date: get_string(item, "publish_date"),
                excerpts: get_string_array(item, "excerpts"),
                full_content: get_string(item, "full_content"),
            })
        })
        .collect();
    let errors = get_object_array(payload, "errors")
        .filter_map(|item| {
            Some(ParallelExtractErrorEntry {
                url: get_string(item, "url")?,
                error_type: get_string(item, "error_type"),
                http_status_code: get_number(item, "http_status_code"),
                content: get_string(item, "content"),
            })
        })
        .collect();
    Ok(ParallelExtractResult {
        request_id: get_string(payload, "extract_id").unwrap_or_default(),
        results,
        errors,
        warnings: parse_warnings(payload.get("warnings")),
        usage: parse_usage_items(payload.get("usage")),
    })
}

const MISSING_KEY: &str =
    "Parallel credentials not found. Set PARALLEL_API_KEY or login with 'omp /login parallel'.";

/// POST `body` with Parallel auth headers under the hard timeout; returns the parsed JSON.
pub async fn post_parallel(
    url: &str,
    api_key: &str,
    body: &Value,
    operation: &str,
    timeout: Duration,
    cx: &WebCx,
) -> Result<Value, SearchError> {
    let request = async {
        let res = client()
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("x-api-key", api_key)
            .header("parallel-beta", PARALLEL_BETA_HEADER)
            .json(body)
            .send()
            .await?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            return Err(parse_parallel_error_response(status.as_u16(), &text));
        }
        parse_parallel_json_response(&text, operation)
    };
    cancellable(&cx.cancel, tokio::time::timeout(timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

fn default_timeout() -> Duration {
    Duration::from_secs(DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS)
}

pub async fn search_with_parallel(
    objective: &str,
    queries: &[String],
    options: &ParallelSearchOptions,
    cx: &WebCx,
) -> Result<ParallelSearchResult, SearchError> {
    let api_key = find_parallel_api_key(&cx.env)
        .await
        .ok_or_else(|| parallel_api_error(MISSING_KEY, None))?;
    let body = json!({
        "objective": objective,
        "search_queries": queries,
        "mode": if options.mode == ParallelSearchMode::Research { "one-shot" } else { "fast" },
        "excerpts": { "max_chars_per_result": options.max_chars_per_result.unwrap_or(10_000) },
    });
    let payload = post_parallel(
        PARALLEL_SEARCH_URL,
        &api_key,
        &body,
        "search",
        default_timeout(),
        cx,
    )
    .await?;
    parse_parallel_search_payload(&payload, true)
}

pub async fn extract_with_parallel(
    urls: &[String],
    options: &ParallelExtractOptions,
    cx: &WebCx,
) -> Result<ParallelExtractResult, SearchError> {
    let api_key = find_parallel_api_key(&cx.env)
        .await
        .ok_or_else(|| parallel_api_error(MISSING_KEY, None))?;
    let mut body = json!({
        "urls": urls,
        "excerpts": options.excerpts.unwrap_or(true),
        "full_content": options.full_content.unwrap_or(false),
    });
    if let Some(o) = &options.objective {
        body["objective"] = json!(o);
    }
    if let Some(q) = &options.search_queries {
        body["search_queries"] = json!(q);
    }
    let payload = post_parallel(
        PARALLEL_EXTRACT_URL,
        &api_key,
        &body,
        "extract",
        default_timeout(),
        cx,
    )
    .await?;
    parse_extract_payload(&payload)
}
