//! Firecrawl web search (omp `providers/firecrawl.ts`): Firecrawl's `/search` API mapped to
//! `SearchResponse`. Runs keyless when no credential is configured.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::clamp_num_results;
use crate::web::services::firecrawl::{find_firecrawl_api_key, resolve_firecrawl_url};

const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 100;

pub struct Provider;

fn recency_tbs(r: Recency) -> &'static str {
    match r {
        Recency::Day => "qdr:d",
        Recency::Week => "qdr:w",
        Recency::Month => "qdr:m",
        Recency::Year => "qdr:y",
    }
}

struct FirecrawlSearchParams {
    query: String,
    num_results: Option<u32>,
    recency: Option<Recency>,
    /// Explicit custom date range; wins over `recency`.
    tbs: Option<String>,
}

fn build_request_body(p: &FirecrawlSearchParams) -> Value {
    let mut body = json!({
        "query": p.query,
        "limit": clamp_num_results(p.num_results, DEFAULT_NUM_RESULTS, MAX_NUM_RESULTS),
        "sources": [{ "type": "web" }],
    });
    if let Some(tbs) = p
        .tbs
        .clone()
        .or_else(|| p.recency.map(|r| recency_tbs(r).to_string()))
    {
        body["tbs"] = json!(tbs);
    }
    body
}

async fn call_firecrawl_search(
    api_key: Option<&str>,
    p: &FirecrawlSearchParams,
    sp: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let url = resolve_firecrawl_url("/search")?;
    let request = async {
        let mut req = client()
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&build_request_body(p));
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        let response = req.send().await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text = response.text().await?;
            if let Some(c) = classify_provider_http_error("firecrawl", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "firecrawl",
                format!("Firecrawl API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        let data: Value = response.json().await?;
        if data.get("success") == Some(&Value::Bool(false)) {
            let msg = data
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Firecrawl request failed");
            return Err(SearchProviderError::new("firecrawl", msg, None).into());
        }
        Ok(data)
    };
    cancellable(&sp.cx.cancel, tokio::time::timeout(sp.timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

/// ISO `YYYY-MM-DD` → Google `MM/DD/YYYY`.
fn to_google_date(iso: &str) -> String {
    let mut parts = iso.split('-');
    let y = parts.next().unwrap_or("");
    let m = parts.next().unwrap_or("");
    let d = parts.next().unwrap_or("");
    format!("{m}/{d}/{y}")
}

/// Explicit `before:`/`after:` bounds as a `tbs` custom date range.
fn build_date_tbs(parsed: &StructuredQuery) -> Option<String> {
    if parsed.after.is_none() && parsed.before.is_none() {
        return None;
    }
    let mut parts = vec!["cdr:1".to_string()];
    if let Some(a) = &parsed.after {
        parts.push(format!("cd_min:{}", to_google_date(a)));
    }
    if let Some(b) = &parsed.before {
        parts.push(format!("cd_max:{}", to_google_date(b)));
    }
    Some(parts.join(","))
}

fn web_results(data: &Value) -> &[Value] {
    match data.get("data") {
        Some(Value::Array(a)) => a,
        Some(d) if d.get("web").is_some_and(Value::is_array) => d["web"].as_array().unwrap(),
        _ => data
            .get("results")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice),
    }
}

async fn search_firecrawl(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let parsed = params.parsed;
    let mut query = params.query.to_string();
    let mut tbs = None;
    if parsed.has_directives {
        // SERP-backed: Google operators pass through; absolute date bounds move to `tbs`.
        tbs = build_date_tbs(parsed);
        let syntax = if tbs.is_some() {
            QuerySyntax {
                date_range: false,
                ..GOOGLE_QUERY_SYNTAX
            }
        } else {
            GOOGLE_QUERY_SYNTAX
        };
        query = format_query(parsed, &syntax);
    }
    let fp = FirecrawlSearchParams {
        query,
        num_results: params.num_search_results.or(params.limit),
        recency: params.recency,
        tbs,
    };
    let num_results =
        clamp_num_results(fp.num_results, DEFAULT_NUM_RESULTS, MAX_NUM_RESULTS) as usize;
    let key = find_firecrawl_api_key(&params.cx.env).await;
    let data = call_firecrawl_search(key.as_deref(), &fp, params).await?;

    let str_of = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).map(str::to_string);
    let mut sources = Vec::new();
    for r in web_results(&data) {
        let Some(url) = str_of(r, "url").filter(|u| !u.is_empty()) else {
            continue;
        };
        sources.push(SearchSource {
            title: str_of(r, "title").unwrap_or_else(|| url.clone()),
            snippet: str_of(r, "description")
                .or_else(|| str_of(r, "snippet"))
                .or_else(|| str_of(r, "markdown")),
            url,
            ..Default::default()
        });
    }
    sources.truncate(num_results);
    Ok(SearchResponse {
        provider: "firecrawl".into(),
        sources,
        request_id: str_of(&data, "id"),
        auth_mode: Some(if key.is_some() { "api_key" } else { "keyless" }.into()),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "firecrawl"
    }

    fn label(&self) -> &'static str {
        "Firecrawl"
    }

    /// Always available: without a credential, search runs keyless.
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
        search_firecrawl(params).boxed()
    }
}
