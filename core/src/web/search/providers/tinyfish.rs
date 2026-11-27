//! TinyFish web search (omp `providers/tinyfish.ts`): SERP-backed search API, paged.

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use serde_json::Value;

use super::utils::{classify_provider_http_error, normalize_search_text, site_hosts};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::clamp_num_results;

const TINYFISH_SEARCH_URL: &str = "https://api.search.tinyfish.ai";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;
const MAX_PAGE: u32 = 10;

/// SERP-backed: common Google-style operators pass through.
const TINYFISH_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: false,
    site: false,
    in_url: false,
    in_title: false,
    in_text: false,
    filetype: true,
    date_range: false,
};

pub struct Provider;

fn recency_minutes(recency: Recency) -> u32 {
    match recency {
        Recency::Day => 1440,
        Recency::Week => 10080,
        Recency::Month => 43200,
        Recency::Year => 525600,
    }
}

#[derive(Default)]
struct TinyFishSearchParams {
    query: String,
    num_results: Option<u32>,
    recency: Option<Recency>,
    include_domains: Vec<String>,
    exclude_domains: Vec<String>,
    /// ISO 3166-1 alpha-2 region, e.g. `IT`.
    location: Option<String>,
    /// ISO 639-1 language, e.g. `it`.
    language: Option<String>,
}

async fn call_tinyfish_search(
    api_key: &str,
    params: &TinyFishSearchParams,
    page: u32,
) -> Result<Value, SearchError> {
    let mut url = url::Url::parse(TINYFISH_SEARCH_URL).expect("static url");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("query", &params.query);
        if let Some(r) = params.recency {
            q.append_pair("recency_minutes", &recency_minutes(r).to_string());
        }
        if !params.include_domains.is_empty() {
            q.append_pair("include_domains", &params.include_domains.join(","));
        }
        if !params.exclude_domains.is_empty() {
            q.append_pair("exclude_domains", &params.exclude_domains.join(","));
        }
        if let Some(l) = &params.location {
            q.append_pair("location", l);
        }
        if let Some(l) = &params.language {
            q.append_pair("language", l);
        }
        if let Some(n) = params.num_results {
            q.append_pair("num_results", &n.to_string());
        }
        q.append_pair("page", &page.to_string());
    }

    let response = client()
        .get(url)
        .header("Accept", "application/json")
        .header("X-API-Key", api_key)
        .send()
        .await?;

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text = response.text().await?;
        if let Some(c) = classify_provider_http_error("tinyfish", status, &error_text) {
            return Err(c.into());
        }
        return Err(SearchProviderError::new(
            "tinyfish",
            format!("TinyFish API error ({status}): {error_text}"),
            Some(status),
        )
        .into());
    }
    Ok(response.json().await?)
}

fn append_tinyfish_sources(
    sources: &mut Vec<SearchSource>,
    results: &[Value],
    seen_urls: &mut HashSet<String>,
) {
    let trimmed = |r: &Value, k: &str| {
        r.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    for result in results {
        let Some(url) = trimmed(result, "url") else {
            continue;
        };
        if !seen_urls.insert(url.clone()) {
            continue;
        }
        let site_name = trimmed(result, "site_name");
        sources.push(SearchSource {
            title: trimmed(result, "title")
                .or_else(|| site_name.clone())
                .unwrap_or_else(|| url.clone()),
            snippet: result
                .get("snippet")
                .and_then(Value::as_str)
                .and_then(normalize_search_text),
            url,
            author: site_name,
            ..Default::default()
        });
    }
}

static LOCALE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z]{2})(?:[-_]([a-z]{2}))?(?:[-_]|$)").unwrap());

/// `(location, language)` from a `lang:` directive: `lang:it` yields language only, `lang:it-it`
/// both. Non-region subtags (the script in `zh-hans`) never become a location.
fn tinyfish_locale(lang: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(lang) = lang else {
        return (None, None);
    };
    let lower = lang.to_lowercase();
    let Some(m) = LOCALE_RE.captures(&lower) else {
        return (None, None);
    };
    (
        m.get(2).map(|r| r.as_str().to_uppercase()),
        Some(m[1].to_string()),
    )
}

async fn search_tinyfish(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let page_size = num_results.min(DEFAULT_NUM_RESULTS);
    let parsed = params.parsed;
    let mut tf = TinyFishSearchParams {
        query: if parsed.has_directives {
            format_query(parsed, &TINYFISH_QUERY_SYNTAX)
        } else {
            params.query.to_string()
        },
        num_results: Some(page_size),
        recency: params.recency,
        ..Default::default()
    };
    if parsed.has_directives {
        tf.include_domains = site_hosts(&parsed.sites);
        tf.exclude_domains = site_hosts(&parsed.excluded_sites);
    }
    (tf.location, tf.language) = tinyfish_locale(parsed.lang.as_deref());

    let Some(key) = params.cx.env.credential("tinyfish").await else {
        return Err(SearchError::Other(
            "TinyFish credentials not found. Set TINYFISH_API_KEY or configure an API key for provider \"tinyfish\"."
                .into(),
        ));
    };

    let mut collected = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut page = 0;
    while page <= MAX_PAGE && collected.len() < num_results as usize {
        let fut = call_tinyfish_search(&key, &tf, page);
        let search_page = cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
            .await?
            .map_err(|_| SearchError::Other("The operation timed out.".into()))??;
        let Some(results) = search_page.get("results").and_then(Value::as_array) else {
            return Err(SearchError::Other(
                "TinyFish Search API returned an unexpected response shape".into(),
            ));
        };
        append_tinyfish_sources(&mut collected, results, &mut seen_urls);
        if results.len() < page_size as usize {
            break;
        }
        page += 1;
    }
    collected.truncate(num_results as usize);

    Ok(SearchResponse {
        provider: "tinyfish".into(),
        sources: collected,
        auth_mode: Some("api_key".into()),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "tinyfish"
    }

    fn label(&self) -> &'static str {
        "TinyFish"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move {
            cx.env
                .auth
                .status()
                .iter()
                .any(|s| s.provider == "tinyfish")
        }
        .boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_tinyfish(params).boxed()
    }
}
