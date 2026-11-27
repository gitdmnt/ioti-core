//! Synthetic web search (omp `providers/synthetic.ts`): zero-data-retention search API
//! (`POST https://api.synthetic.new/v2/search`).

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

const SYNTHETIC_SEARCH_URL: &str = "https://api.synthetic.new/v2/search";

pub struct Provider;

async fn call_synthetic_search(
    api_key: &str,
    query: &str,
    params: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let request = async {
        let response = client()
            .post(SYNTHETIC_SEARCH_URL)
            .header("Content-Type", "application/json")
            .bearer_auth(api_key)
            .json(&json!({ "query": query }))
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text = response.text().await?;
            if let Some(c) = classify_provider_http_error("synthetic", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "synthetic",
                format!("Synthetic API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        Ok(response.json::<Value>().await?)
    };
    cancellable(
        &params.cx.cancel,
        tokio::time::timeout(params.timeout, request),
    )
    .await?
    .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

async fn search_synthetic(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let api_key = params.cx.env.credential("synthetic").await.ok_or_else(|| {
        SearchError::Other(
            "Synthetic credentials not found. Set SYNTHETIC_API_KEY or login with 'omp /login synthetic'.".into(),
        )
    })?;
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(
            parsed,
            &QuerySyntax {
                phrases: true,
                negation: true,
                site: true,
                ..Default::default()
            },
        )
    } else {
        params.query.to_string()
    };
    let data = call_synthetic_search(&api_key, &query, params).await?;

    let str_of = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).map(str::to_string);
    let mut sources = Vec::new();
    let results = data.get("results").and_then(Value::as_array);
    for r in results.into_iter().flatten() {
        let Some(url) = str_of(r, "url").filter(|u| !u.is_empty()) else {
            continue;
        };
        sources.push(SearchSource {
            title: str_of(r, "title").unwrap_or_else(|| url.clone()),
            url,
            snippet: str_of(r, "text"),
            published_date: str_of(r, "published"),
            ..Default::default()
        });
    }
    if let Some(n) = params
        .num_search_results
        .or(params.limit)
        .filter(|n| *n > 0)
    {
        sources.truncate(n as usize);
    }
    Ok(SearchResponse {
        provider: "synthetic".into(),
        sources,
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "synthetic"
    }

    fn label(&self) -> &'static str {
        "Synthetic"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.credential("synthetic").await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_synthetic(params).boxed()
    }
}
