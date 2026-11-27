//! Tavily web search (omp `providers/tavily.ts`): agent-focused search API returning structured
//! results with an optional synthesized answer.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Map, Value, json};

use super::utils::{classify_provider_http_error, site_hosts};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const TAVILY_SEARCH_URL: &str = "https://api.tavily.com/search";
const DEFAULT_NUM_RESULTS: u32 = 5;
const MAX_NUM_RESULTS: u32 = 20;

pub struct Provider;

#[derive(Clone, Debug, Default)]
pub struct TavilySearchParams {
    pub query: String,
    pub num_results: Option<u32>,
    pub recency: Option<Recency>,
    /// `site:` hosts → `include_domains`.
    pub include_domains: Vec<String>,
    /// `-site:` hosts → `exclude_domains`.
    pub exclude_domains: Vec<String>,
    /// `after:` → `start_date`.
    pub start_date: Option<String>,
    /// `before:` → `end_date`.
    pub end_date: Option<String>,
}

fn get_error_message(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Object(o) => ["detail", "error", "message"]
            .iter()
            .find_map(|k| o.get(*k).and_then(get_error_message)),
        _ => None,
    }
}

/// Request body. Recency is a temporal filter only (`time_range`); it never switches `topic` to
/// news, which would break technical queries. Explicit date bounds win over the recency window.
pub fn build_request_body(params: &TavilySearchParams) -> Value {
    let num_results = clamp_num_results(params.num_results, DEFAULT_NUM_RESULTS, MAX_NUM_RESULTS);
    let mut body = json!({
        "query": params.query,
        "search_depth": "basic",
        "max_results": num_results,
        "include_answer": "advanced",
        "include_raw_content": false,
    });
    if !params.include_domains.is_empty() {
        body["include_domains"] = json!(params.include_domains);
    }
    if !params.exclude_domains.is_empty() {
        body["exclude_domains"] = json!(params.exclude_domains);
    }
    if let Some(d) = params.start_date.as_deref().filter(|d| !d.is_empty()) {
        body["start_date"] = json!(d);
    }
    if let Some(d) = params.end_date.as_deref().filter(|d| !d.is_empty()) {
        body["end_date"] = json!(d);
    }
    if let Some(r) = params.recency
        && params.start_date.is_none()
        && params.end_date.is_none()
    {
        body["time_range"] = json!(r.as_str());
    }
    body
}

async fn call_tavily_search(
    api_key: &str,
    params: &TavilySearchParams,
    sp: &SearchParams<'_>,
) -> Result<Map<String, Value>, SearchError> {
    let request = async {
        let response = client()
            .post(TAVILY_SEARCH_URL)
            .header("Content-Type", "application/json")
            .bearer_auth(api_key)
            .json(&build_request_body(params))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let error_text = response.text().await?;
            if let Some(c) = classify_provider_http_error("tavily", status.as_u16(), &error_text) {
                return Err(c.into());
            }
            let mut message = error_text.trim().to_string();
            if message.is_empty() {
                message = status.canonical_reason().unwrap_or_default().to_string();
            } else if let Ok(v) = serde_json::from_str::<Value>(&error_text)
                && let Some(m) = get_error_message(&v)
            {
                message = m;
            }
            return Err(SearchProviderError::new(
                "tavily",
                format!("Tavily API error ({}): {message}", status.as_u16()),
                Some(status.as_u16()),
            )
            .into());
        }
        let payload: Value = response.json().await?;
        Ok(match payload {
            Value::Object(o) => o,
            _ => Map::new(),
        })
    };
    cancellable(&sp.cx.cancel, tokio::time::timeout(sp.timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

fn to_search_response(response: &Map<String, Value>, num_results: usize) -> SearchResponse {
    let mut sources = Vec::new();
    if let Some(results) = response.get("results").and_then(Value::as_array) {
        for result in results.iter().filter_map(Value::as_object) {
            let Some(url) = result
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            else {
                continue;
            };
            let title = result
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or(url);
            let published_date = result
                .get("published_date")
                .and_then(Value::as_str)
                .map(str::to_string);
            sources.push(SearchSource {
                title: title.to_string(),
                url: url.to_string(),
                snippet: result
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
                published_date,
                author: None,
            });
        }
    }
    sources.truncate(num_results);
    SearchResponse {
        provider: "tavily".into(),
        answer: response
            .get("answer")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string),
        sources,
        request_id: response
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        auth_mode: Some("api_key".into()),
        ..Default::default()
    }
}

fn has_renderable_response(r: &SearchResponse) -> bool {
    r.answer.as_deref().is_some_and(|a| !a.trim().is_empty()) || !r.sources.is_empty()
}

async fn search_tavily(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let parsed = params.parsed;
    let mut tp = TavilySearchParams {
        query: params.query.to_string(),
        num_results: params.num_search_results.or(params.limit),
        recency: params.recency,
        ..Default::default()
    };
    if parsed.has_directives {
        // Tavily prefers clean natural text; re-emit only phrases and -exclusions.
        tp.query = format_query(
            parsed,
            &QuerySyntax {
                phrases: true,
                negation: true,
                ..Default::default()
            },
        );
        tp.include_domains = site_hosts(&parsed.sites);
        tp.exclude_domains = site_hosts(&parsed.excluded_sites);
        tp.start_date = parsed.after.clone();
        tp.end_date = parsed.before.clone();
    }
    let api_key = params.cx.env.credential("tavily").await.ok_or_else(|| {
        SearchError::Other(
            "Tavily credentials not found. Set TAVILY_API_KEY or configure an API key for provider \"tavily\".".into(),
        )
    })?;
    let num_results =
        clamp_num_results(tp.num_results, DEFAULT_NUM_RESULTS, MAX_NUM_RESULTS) as usize;

    let response = to_search_response(
        &call_tavily_search(&api_key, &tp, params).await?,
        num_results,
    );
    let has_time_filter = tp.recency.is_some() || tp.start_date.is_some() || tp.end_date.is_some();
    if !has_time_filter || has_renderable_response(&response) {
        return Ok(response);
    }
    // Time filters commonly zero out results; retry once without them.
    let retry = TavilySearchParams {
        recency: None,
        start_date: None,
        end_date: None,
        ..tp
    };
    Ok(to_search_response(
        &call_tavily_search(&api_key, &retry, params).await?,
        num_results,
    ))
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "tavily"
    }

    fn label(&self) -> &'static str {
        "Tavily"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.credential("tavily").await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_tavily(params).boxed()
    }
}
