//! DeepSeek web search (omp `providers/deepseek.ts`): DeepSeek's Search API
//! (`POST https://api.deepseek.com/v1/tools/search`) with the regular DeepSeek API key.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use super::utils::{
    classify_provider_http_error, normalize_http_url, normalize_search_text, read_limited_text,
    site_hosts,
};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds, recency_after_date};

const DEEPSEEK_SEARCH_URL: &str = "https://api.deepseek.com/v1/tools/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 50;
/// The API rejects queries longer than 128 Unicode characters.
const MAX_QUERY_CHARACTERS: usize = 128;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

pub struct Provider;

/// Rebuild the query in DeepSeek's operator set: phrases, `-term`, `site:` clauses joined by `OR`
/// (bare hosts), `-site:`, `lang:` (primary subtag), `after:`/`before:`. A relative recency
/// becomes an `after:` bound unless the query already carries one.
fn build_deepseek_query(parsed: &StructuredQuery, recency: Option<Recency>) -> String {
    let after = parsed
        .after
        .clone()
        .or_else(|| recency.map(recency_after_date));
    if !parsed.has_directives && after.is_none() {
        return parsed.raw.trim().to_string();
    }
    // Terms only; `raw` blanked so a directives-only query does not fall back to the verbatim string.
    let terms_only = StructuredQuery {
        raw: String::new(),
        sites: Vec::new(),
        excluded_sites: Vec::new(),
        after: None,
        before: None,
        ..parsed.clone()
    };
    let text = format_query(
        &terms_only,
        &QuerySyntax {
            phrases: true,
            negation: true,
            ..Default::default()
        },
    );
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(text);
    }
    let sites = site_hosts(&parsed.sites);
    if !sites.is_empty() {
        parts.push(
            sites
                .iter()
                .map(|s| format!("site:{s}"))
                .collect::<Vec<_>>()
                .join(" OR "),
        );
    }
    parts.extend(
        site_hosts(&parsed.excluded_sites)
            .iter()
            .map(|s| format!("-site:{s}")),
    );
    if let Some(lang) = parsed
        .lang
        .as_deref()
        .and_then(|l| l.split('-').next())
        .filter(|l| !l.is_empty())
    {
        parts.push(format!("lang:{lang}"));
    }
    if let Some(a) = after {
        parts.push(format!("after:{a}"));
    }
    if let Some(b) = &parsed.before {
        parts.push(format!("before:{b}"));
    }
    parts.join(" ")
}

async fn call_deepseek_search(
    api_key: &str,
    query: &str,
    count: u32,
    params: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let cancel = &params.cx.cancel;
    let request = async {
        let response = client()
            .post(DEEPSEEK_SEARCH_URL)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .bearer_auth(api_key)
            .json(&json!({ "query": query, "count": count }))
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text =
                read_limited_text(response, "deepseek", MAX_ERROR_BYTES, true, cancel).await?;
            if let Some(c) = classify_provider_http_error("deepseek", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "deepseek",
                format!("DeepSeek search API error ({status}): {error_text}"),
                Some(status),
            )
            .into());
        }
        let raw =
            read_limited_text(response, "deepseek", MAX_RESPONSE_BYTES, false, cancel).await?;
        serde_json::from_str(&raw).map_err(|_| {
            SearchProviderError::new(
                "deepseek",
                "DeepSeek search API returned invalid JSON",
                Some(500),
            )
            .into()
        })
    };
    cancellable(cancel, tokio::time::timeout(params.timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

async fn search_deepseek(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let count = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let query = build_deepseek_query(params.parsed, params.recency);
    if query.chars().count() > MAX_QUERY_CHARACTERS {
        return Err(SearchProviderError::new(
            "deepseek",
            format!("DeepSeek search queries cannot exceed {MAX_QUERY_CHARACTERS} characters"),
            Some(400),
        )
        .into());
    }
    let api_key = params.cx.env.credential("deepseek").await.ok_or_else(|| {
        SearchError::Other(
            "DeepSeek credentials not found. Set DEEPSEEK_API_KEY or configure an API key for provider \"deepseek\".".into(),
        )
    })?;
    let data = call_deepseek_search(&api_key, &query, count, params).await?;

    let text = |r: &Value, k: &str| {
        r.get(k)
            .and_then(Value::as_str)
            .and_then(normalize_search_text)
    };
    let mut sources = Vec::new();
    let results = data.get("results").and_then(Value::as_array);
    for r in results.into_iter().flatten().filter(|r| r.is_object()) {
        let Some(url) = r
            .get("url")
            .and_then(Value::as_str)
            .and_then(normalize_http_url)
        else {
            continue;
        };
        let published_date = r
            .get("date")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        sources.push(SearchSource {
            title: text(r, "title").unwrap_or_else(|| url.clone()),
            url,
            // `summary` is the long, model-oriented excerpt; `snippet` the short UI blurb.
            snippet: text(r, "summary").or_else(|| text(r, "snippet")),
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            author: None,
        });
    }
    sources.truncate(count as usize);
    Ok(SearchResponse {
        provider: "deepseek".into(),
        sources,
        auth_mode: Some("api_key".into()),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "deepseek"
    }

    fn label(&self) -> &'static str {
        "DeepSeek"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.credential("deepseek").await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_deepseek(params).boxed()
    }
}
