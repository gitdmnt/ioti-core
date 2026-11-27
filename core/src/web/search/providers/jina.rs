//! Jina Reader web search (omp `providers/jina.ts`): the `s.jina.ai` endpoint.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::Value;

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::clamp_num_results;

const JINA_SEARCH_URL: &str = "https://s.jina.ai";
const DEFAULT_NUM_RESULTS: u32 = 5;
const MAX_NUM_RESULTS: u32 = 20;

pub struct Provider;

fn provider_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("jina", message, status).into()
}

async fn call_jina_search(
    api_key: &str,
    query: &str,
    num_results: u32,
    site: Option<&str>,
) -> Result<Vec<Value>, SearchError> {
    let mut url = url::Url::parse(&format!("{JINA_SEARCH_URL}/{}", urlencoding::encode(query)))
        .map_err(|e| SearchError::Other(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("count", &num_results.to_string());

    let mut request = client()
        .get(url)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {api_key}"));
    if let Some(site) = site {
        request = request.header("X-Site", site);
    }
    let response = request
        .header("X-Respond-With", "no-content")
        .header("X-Retain-Images", "none")
        .send()
        .await?;

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text = response.text().await?;
        if let Some(c) = classify_provider_http_error("jina", status, &error_text) {
            return Err(c.into());
        }
        return Err(provider_error(
            format!("Jina API error ({status}): {error_text}"),
            Some(status),
        ));
    }

    let payload: Value = response.json().await?;
    match payload {
        Value::Array(items) => Ok(items),
        Value::Object(obj) => {
            if let Some(code) = obj.get("code").and_then(Value::as_f64)
                && code != 200.0
            {
                return Err(provider_error(
                    format!("Jina API response reported failure ({code})"),
                    u16::try_from(code as i64).ok(),
                ));
            }
            match obj.get("data") {
                Some(Value::Array(items)) => Ok(items.clone()),
                _ => Err(provider_error(
                    "Jina API returned invalid response: expected data array",
                    None,
                )),
            }
        }
        _ => Err(provider_error(
            "Jina API returned invalid response: expected an object or array",
            None,
        )),
    }
}

fn str_field<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str)
}

async fn search_jina(
    query: &str,
    num_results: Option<u32>,
    site: Option<&str>,
    params: &SearchParams<'_>,
) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(num_results, DEFAULT_NUM_RESULTS, MAX_NUM_RESULTS);
    let Some(api_key) = params.cx.env.credential("jina").await else {
        return Err(SearchError::Other(
            "Jina credentials not found. Set JINA_API_KEY or configure an API key for provider \"jina\"."
                .into(),
        ));
    };
    let fut = call_jina_search(&api_key, query, num_results, site);
    let response = cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;

    let mut sources = Vec::new();
    for result in &response {
        let Some(url) = str_field(result, "url").filter(|u| !u.is_empty()) else {
            continue;
        };
        let snippet = str_field(result, "description")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                str_field(result, "content")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        sources.push(SearchSource {
            title: str_field(result, "title").unwrap_or(url).to_string(),
            url: url.to_string(),
            snippet: snippet.map(str::to_string),
            ..Default::default()
        });
    }
    sources.truncate(num_results as usize);

    Ok(SearchResponse {
        provider: "jina".into(),
        sources,
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "jina"
    }

    fn label(&self) -> &'static str {
        "Jina"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.auth.status().iter().any(|s| s.provider == "jina") }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            let parsed = params.parsed;
            let mut query = params.query.to_string();
            let mut site = None;
            if parsed.has_directives {
                // Jina's X-Site header takes a single domain; with exactly one include site, send
                // its host there and strip site: tokens. Multiple sites stay inline (Bing parses them).
                if parsed.sites.len() == 1 {
                    site = parsed.sites[0].split('/').next().map(str::to_string);
                }
                query = format_query(
                    parsed,
                    &QuerySyntax {
                        phrases: true,
                        negation: true,
                        site: site.is_none(),
                        in_title: true,
                        in_url: true,
                        filetype: true,
                        ..Default::default()
                    },
                );
            }
            search_jina(
                &query,
                params.num_search_results.or(params.limit),
                site.as_deref(),
                params,
            )
            .await
        }
        .boxed()
    }
}
