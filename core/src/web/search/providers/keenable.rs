//! Keenable web search (omp `providers/keenable.ts`): `POST /v1/search` with `X-API-Key` when a
//! credential resolves; otherwise (explicit selection only) the keyless, per-IP rate-limited
//! `/v1/search/public` endpoint.

use std::collections::HashSet;

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use super::utils::{
    classify_provider_http_error, keyword_query, normalize_http_url, normalize_search_text,
    read_limited_text, site_hosts,
};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, StructuredQuery};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const KEENABLE_SEARCH_URL: &str = "https://api.keenable.ai/v1/search";
const KEENABLE_PUBLIC_SEARCH_URL: &str = "https://api.keenable.ai/v1/search/public";
/// App identifier the keyless endpoint requires; requests without it are rejected with 400.
const KEENABLE_APP_TITLE: &str = "oh-my-pi";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 50;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

pub struct Provider;

/// Keenable accepts relative deltas on its date filters.
fn recency_delta(recency: Recency) -> &'static str {
    match recency {
        Recency::Day => "1d",
        Recency::Week => "7d",
        Recency::Month => "1mo",
        Recency::Year => "1y",
    }
}

/// Plain keywords and quoted phrases; a single `site:` host maps to `site`, date bounds to
/// `published_after`/`published_before`. Everything else is left to the post-filter.
fn build_keenable_body(
    parsed: &StructuredQuery,
    recency: Option<Recency>,
    max_results: u32,
) -> Result<Value, SearchError> {
    let query = keyword_query(
        "keenable",
        parsed,
        &QuerySyntax {
            phrases: true,
            ..Default::default()
        },
    )?;
    let mut body = json!({ "query": query, "max_results": max_results });
    let sites = site_hosts(&parsed.sites);
    if sites.len() == 1 {
        body["site"] = json!(sites[0]);
    }
    let after = parsed
        .after
        .clone()
        .or_else(|| recency.map(|r| recency_delta(r).to_string()));
    if let Some(after) = after {
        body["published_after"] = json!(after);
    }
    if let Some(before) = &parsed.before {
        body["published_before"] = json!(before);
    }
    Ok(body)
}

async fn call_keenable_search(
    api_key: Option<&str>,
    body: &Value,
    params: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let cancel = &params.cx.cancel;
    let mut request = client()
        .post(if api_key.is_some() {
            KEENABLE_SEARCH_URL
        } else {
            KEENABLE_PUBLIC_SEARCH_URL
        })
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    request = match api_key {
        Some(key) => request.header("X-API-Key", key),
        None => request.header("X-Keenable-Title", KEENABLE_APP_TITLE),
    };
    let fut = async {
        let response = request.json(body).send().await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text =
                read_limited_text(response, "keenable", MAX_ERROR_BYTES, true, cancel).await?;
            if let Some(c) = classify_provider_http_error("keenable", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "keenable",
                format!("Keenable search API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        let raw =
            read_limited_text(response, "keenable", MAX_RESPONSE_BYTES, false, cancel).await?;
        serde_json::from_str::<Value>(&raw).map_err(|_| {
            SearchError::from(SearchProviderError::new(
                "keenable",
                "Keenable search API returned invalid JSON",
                Some(500),
            ))
        })
    };
    cancellable(cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

fn has_source(cx: &WebCx) -> bool {
    cx.env
        .auth
        .status()
        .iter()
        .any(|s| s.provider == "keenable")
}

async fn search_keenable(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let max_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let body = build_keenable_body(params.parsed, params.recency, max_results)?;
    let api_key = params.cx.env.credential("keenable").await;
    let data = match &api_key {
        Some(key) => call_keenable_search(Some(key), &body, params).await?,
        // A configured credential that fails to resolve must not silently downgrade to anonymous search.
        None if has_source(params.cx) => {
            return Err(SearchProviderError::new(
                "keenable",
                "Keenable credentials could not be resolved. Check your configured API key or credential helper.",
                None,
            )
            .into());
        }
        None => call_keenable_search(None, &body, params).await?,
    };

    let Some(results) = data.get("results").and_then(Value::as_array) else {
        return Err(SearchProviderError::new(
            "keenable",
            "Keenable search API returned an unexpected response shape",
            Some(500),
        )
        .into());
    };

    let mut sources = Vec::new();
    let mut seen = HashSet::new();
    for result in results.iter().filter(|e| e.is_object()) {
        let Some(url) = result
            .get("url")
            .and_then(Value::as_str)
            .and_then(normalize_http_url)
        else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let published_date = result
            .get("published_at")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        let text = |k: &str| {
            result
                .get(k)
                .and_then(Value::as_str)
                .and_then(normalize_search_text)
        };
        sources.push(SearchSource {
            title: text("title").unwrap_or_else(|| url.clone()),
            snippet: text("snippet"),
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            url,
            author: None,
        });
    }
    sources.truncate(max_results as usize);

    Ok(SearchResponse {
        provider: "keenable".into(),
        sources,
        auth_mode: Some(
            if api_key.is_some() {
                "api_key"
            } else {
                "anonymous"
            }
            .into(),
        ),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "keenable"
    }

    fn label(&self) -> &'static str {
        "Keenable"
    }

    /// The auto chain admits Keenable only when a key is configured.
    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { has_source(cx) }.boxed()
    }

    /// An explicit `web/keenable` selection works without a key via the public endpoint.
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
        search_keenable(params).boxed()
    }
}
