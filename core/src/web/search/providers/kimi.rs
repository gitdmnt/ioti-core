//! Kimi web search (omp `providers/kimi.ts`): the Kimi Code search API
//! (`POST https://api.kimi.com/coding/v1/search`). This is the Kimi Code membership service, not
//! the Moonshot Open Platform: it needs a Kimi Code credential (`kimi-code` login or
//! `MOONSHOT_SEARCH_API_KEY` / `KIMI_SEARCH_API_KEY`), never `MOONSHOT_API_KEY`.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const KIMI_SEARCH_URL: &str = "https://api.kimi.com/coding/v1/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;
const DEFAULT_TIMEOUT_SECONDS: u32 = 30;

/// Bing-flavored: re-emit the operators Bing parses; dates/lang stay with the central filter.
const KIMI_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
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

fn env_trimmed(name: &str) -> Option<String> {
    router::env_var(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn resolve_base_url() -> String {
    env_trimmed("MOONSHOT_SEARCH_BASE_URL")
        .or_else(|| env_trimmed("KIMI_SEARCH_BASE_URL"))
        .unwrap_or_else(|| KIMI_SEARCH_URL.to_string())
}

/// Explicit search-key env override, else a stored `kimi-code` credential. A `moonshot`
/// credential is NOT accepted: it 401s against Kimi Code.
async fn resolve_key(cx: &WebCx) -> Option<String> {
    if let Some(k) =
        env_trimmed("MOONSHOT_SEARCH_API_KEY").or_else(|| env_trimmed("KIMI_SEARCH_API_KEY"))
    {
        return Some(k);
    }
    cx.env.credential("kimi-code").await
}

async fn call_kimi_search(
    api_key: &str,
    query: &str,
    limit: u32,
    include_content: bool,
    params: &SearchParams<'_>,
) -> Result<(Value, Option<String>), SearchError> {
    let request = async {
        let response = client()
            .post(resolve_base_url())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .bearer_auth(api_key)
            .json(&json!({
                "text_query": query,
                "limit": limit,
                "enable_page_crawling": include_content,
                "timeout_seconds": DEFAULT_TIMEOUT_SECONDS,
            }))
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text = response.text().await?;
            if let Some(c) = classify_provider_http_error("kimi", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "kimi",
                format!("Kimi search API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        let header = |k: &str| {
            response
                .headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let request_id = header("x-request-id").or_else(|| header("x-msh-request-id"));
        let data: Value = response.json().await?;
        Ok((data, request_id))
    };
    cancellable(
        &params.cx.cancel,
        tokio::time::timeout(params.timeout, request),
    )
    .await?
    .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

fn trimmed(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn search_kimi(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let Some(api_key) = resolve_key(params.cx).await else {
        return Err(SearchError::Other(
            "Kimi search credentials not found. Kimi web search uses the Kimi Code service (api.kimi.com); set MOONSHOT_SEARCH_API_KEY / KIMI_SEARCH_API_KEY to a Kimi Code Console key, or login with 'omp /login kimi-code'. A Moonshot Open Platform key (MOONSHOT_API_KEY) is not accepted here.".into(),
        ));
    };
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(parsed, &KIMI_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let limit = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let (response, request_id) = call_kimi_search(&api_key, &query, limit, false, params).await?;

    let mut sources = Vec::new();
    let results = response.get("search_results").and_then(Value::as_array);
    for r in results.into_iter().flatten() {
        let Some(url) = r
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        let published_date = trimmed(r, "date");
        sources.push(SearchSource {
            title: trimmed(r, "title").unwrap_or_else(|| url.to_string()),
            url: url.to_string(),
            snippet: trimmed(r, "snippet").or_else(|| trimmed(r, "content")),
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            author: trimmed(r, "site_name"),
        });
    }
    sources.truncate(limit as usize);
    Ok(SearchResponse {
        provider: "kimi".into(),
        sources,
        request_id,
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "kimi"
    }

    fn label(&self) -> &'static str {
        "Kimi"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { resolve_key(cx).await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_kimi(params).boxed()
    }
}
