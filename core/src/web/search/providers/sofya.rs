//! Sofya web search (omp `providers/sofya.ts`): `POST https://sofya.co/v1/search` with bearer auth.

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
use crate::web::search::query::{QuerySyntax, StructuredQuery, parse_date_ms};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const SOFYA_SEARCH_URL: &str = "https://sofya.co/v1/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;
/// Sofya rejects more than 10 hosts in either domain list with a 422.
const MAX_DOMAIN_FILTERS: usize = 10;
const DAY_MS: i64 = 86_400_000;

pub struct Provider;

/// `after:` is inclusive and `before:` exclusive, so a range ends the day before `before:`.
/// Sofya takes no open ranges: a missing side spans to the epoch or today.
fn sofya_freshness(parsed: &StructuredQuery, recency: Option<Recency>) -> Option<String> {
    if parsed.after.is_none() && parsed.before.is_none() {
        return recency.map(|r| r.as_str().to_string());
    }
    let end_ms = match &parsed.before {
        Some(before) => parse_date_ms(before).map(|ms| ms - DAY_MS),
        None => Some(chrono::Utc::now().timestamp_millis()),
    };
    let end = end_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    Some(format!(
        "{}:{end}",
        parsed.after.as_deref().unwrap_or("1970-01-01")
    ))
}

/// Keywords, quoted phrases, and `-` exclusions. `site:`/`-site:` hosts map to
/// `include_domains`/`exclude_domains` (capped); everything else is left to the post-filter.
fn build_sofya_body(
    parsed: &StructuredQuery,
    recency: Option<Recency>,
    max_results: u32,
) -> Result<Value, SearchError> {
    let query = keyword_query(
        "sofya",
        parsed,
        &QuerySyntax {
            phrases: true,
            negation: true,
            ..Default::default()
        },
    )?;
    let mut body = json!({
        "query": query,
        "search_depth": "snippets",
        "max_results": max_results,
    });
    let include = site_hosts(&parsed.sites);
    if !include.is_empty() {
        body["include_domains"] = json!(&include[..include.len().min(MAX_DOMAIN_FILTERS)]);
    }
    let exclude = site_hosts(&parsed.excluded_sites);
    if !exclude.is_empty() {
        body["exclude_domains"] = json!(&exclude[..exclude.len().min(MAX_DOMAIN_FILTERS)]);
    }
    if let Some(freshness) = sofya_freshness(parsed, recency) {
        body["freshness"] = json!(freshness);
    }
    Ok(body)
}

async fn call_sofya_search(
    api_key: &str,
    body: &Value,
    params: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let cancel = &params.cx.cancel;
    let response = client()
        .post(SOFYA_SEARCH_URL)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {api_key}"))
        .json(body)
        .send()
        .await?;

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text =
            read_limited_text(response, "sofya", MAX_ERROR_BYTES, true, cancel).await?;
        return Err(classify_provider_http_error("sofya", status, &error_text)
            .unwrap_or_else(|| {
                SearchProviderError::new(
                    "sofya",
                    format!("Sofya search API error ({status}): {error_text}"),
                    Some(status),
                )
            })
            .into());
    }

    let raw = read_limited_text(response, "sofya", MAX_RESPONSE_BYTES, false, cancel).await?;
    serde_json::from_str(&raw).map_err(|_| {
        SearchProviderError::new("sofya", "Sofya search API returned invalid JSON", Some(500))
            .into()
    })
}

fn text_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .and_then(normalize_search_text)
}

async fn search_sofya(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let max_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let body = build_sofya_body(params.parsed, params.recency, max_results)?;
    let Some(key) = params.cx.env.credential("sofya").await else {
        return Err(SearchError::Other(
            "Sofya credentials not found. Set SOFYA_API_KEY or configure an API key for provider \"sofya\"."
                .into(),
        ));
    };
    let fut = call_sofya_search(&key, &body, params);
    let data = cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;

    let Some(results) = data.get("results").and_then(Value::as_array) else {
        return Err(SearchProviderError::new(
            "sofya",
            "Sofya search API returned an unexpected response shape",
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
            .get("published_date")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        sources.push(SearchSource {
            title: text_field(result, "title").unwrap_or_else(|| url.clone()),
            snippet: text_field(result, "description").or_else(|| text_field(result, "content")),
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            url,
            author: None,
        });
        if sources.len() == max_results as usize {
            break;
        }
    }

    // Report a query Sofya rewrote, so a dropped `site:` or quote is visible rather than silent.
    let executed_query =
        text_field(&data, "relaxed_query").or_else(|| text_field(&data, "altered_query"));
    Ok(SearchResponse {
        provider: "sofya".into(),
        sources,
        search_queries: executed_query.into_iter().collect(),
        auth_mode: Some("api_key".into()),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "sofya"
    }

    fn label(&self) -> &'static str {
        "Sofya"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.auth.status().iter().any(|s| s.provider == "sofya") }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_sofya(params).boxed()
    }
}
