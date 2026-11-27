//! Ollama web search (omp `providers/ollama.ts`): Ollama's hosted web search API
//! (`POST https://ollama.com/api/web_search`) with an `ollama-cloud` credential.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use super::utils::{classify_provider_http_error, normalize_search_text, read_limited_text};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::clamp_num_results;

const OLLAMA_SEARCH_URL: &str = "https://ollama.com/api/web_search";
const DEFAULT_NUM_RESULTS: u32 = 5;
const MAX_NUM_RESULTS: u32 = 10;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

pub struct Provider;

async fn call_ollama_search(
    api_key: &str,
    query: &str,
    max_results: u32,
    params: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let cancel = &params.cx.cancel;
    let request = async {
        let response = client()
            .post(OLLAMA_SEARCH_URL)
            .header("Content-Type", "application/json")
            .bearer_auth(api_key)
            .json(&json!({ "query": query, "max_results": max_results }))
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text =
                read_limited_text(response, "ollama", MAX_ERROR_BYTES, true, cancel).await?;
            if let Some(c) = classify_provider_http_error("ollama", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "ollama",
                format!("Ollama API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        let raw = read_limited_text(response, "ollama", MAX_RESPONSE_BYTES, false, cancel).await?;
        serde_json::from_str(&raw).map_err(|_| {
            SearchProviderError::new("ollama", "Ollama API returned invalid JSON", Some(500)).into()
        })
    };
    cancellable(cancel, tokio::time::timeout(params.timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

fn to_search_sources(response: &Value, num_results: usize) -> Vec<SearchSource> {
    let text = |r: &Value, k: &str| {
        r.get(k)
            .and_then(Value::as_str)
            .and_then(normalize_search_text)
    };
    let Some(results) = response.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    results
        .iter()
        .filter(|r| r.is_object())
        .filter_map(|r| {
            let url = text(r, "url")?;
            Some(SearchSource {
                title: text(r, "title").unwrap_or_else(|| url.clone()),
                snippet: text(r, "content"),
                url,
                ..Default::default()
            })
        })
        .take(num_results)
        .collect()
}

async fn search_ollama(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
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
    let api_key = params.cx.env.credential("ollama-cloud").await.ok_or_else(|| {
        SearchError::Other(
            "Ollama Cloud credentials not found. Set OLLAMA_CLOUD_API_KEY or configure an API key for provider \"ollama-cloud\".".into(),
        )
    })?;
    let data = call_ollama_search(&api_key, &query, num_results, params).await?;
    Ok(SearchResponse {
        provider: "ollama".into(),
        sources: to_search_sources(&data, num_results as usize),
        auth_mode: Some("api_key".into()),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "ollama"
    }

    fn label(&self) -> &'static str {
        "Ollama"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.credential("ollama-cloud").await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_ollama(params).boxed()
    }
}
