//! Brave web search (omp `providers/brave.ts`): Brave's web search REST API mapped to `SearchResponse`.

use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use serde_json::Value;

use super::utils::{classify_provider_http_error, read_limited_text};
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const BRAVE_SEARCH_URL: &str = "https://api.search.brave.com/res/v1/web/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;
const MAX_QUERY_CHARACTERS: usize = 500;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

/// Classic operators inline; date bounds go to the native `freshness` param instead.
const BRAVE_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    date_range: false,
    ..GOOGLE_QUERY_SYNTAX
};

pub struct Provider;

fn recency_code(r: Recency) -> &'static str {
    match r {
        Recency::Day => "pd",
        Recency::Week => "pw",
        Recency::Month => "pm",
        Recency::Year => "py",
    }
}

/// Explicit `after:`/`before:` bounds win over recency, as `YYYY-MM-DDtoYYYY-MM-DD`.
fn brave_freshness(parsed: &StructuredQuery, recency: Option<Recency>) -> Option<String> {
    if parsed.after.is_some() || parsed.before.is_some() {
        let start = parsed.after.clone().unwrap_or_else(|| "1970-01-01".into());
        let end = parsed
            .before
            .clone()
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d").to_string());
        return Some(format!("{start}to{end}"));
    }
    recency.map(|r| recency_code(r).to_string())
}

static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

fn truncate_chars(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn normalize_text(value: Option<&Value>, max: usize) -> Option<String> {
    let s = value?.as_str()?;
    let text = TAG_RE.replace_all(s, " ");
    let text = WS_RE.replace_all(&text, " ").trim().to_string();
    (!text.is_empty()).then(|| truncate_chars(text, max))
}

fn normalize_url(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    if s.len() > 2048 {
        return None;
    }
    let url = url::Url::parse(s).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

fn build_snippet(result: &Value) -> Option<String> {
    let mut snippets: Vec<String> = Vec::new();
    let mut add = |s: Option<String>| {
        if let Some(s) = s
            && !snippets.contains(&s)
        {
            snippets.push(s);
        }
    };
    add(normalize_text(result.get("description"), 8_000));
    if let Some(extras) = result.get("extra_snippets").and_then(Value::as_array) {
        for v in extras {
            add(normalize_text(Some(v), 8_000));
        }
    }
    let combined = snippets.join("\n");
    (!combined.is_empty()).then(|| truncate_chars(combined, 8_000))
}

async fn call_brave_search(
    api_key: &str,
    params: &SearchParams<'_>,
    num_results: u32,
) -> Result<(Value, Option<String>), SearchError> {
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(parsed, &BRAVE_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    // JS `length` counts UTF-16 units.
    if query.encode_utf16().count() > MAX_QUERY_CHARACTERS {
        return Err(SearchProviderError::new(
            "brave",
            format!("Brave search queries cannot exceed {MAX_QUERY_CHARACTERS} characters"),
            Some(400),
        )
        .into());
    }
    let mut url = url::Url::parse(BRAVE_SEARCH_URL).expect("static url");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("q", &query)
            .append_pair("count", &num_results.to_string())
            .append_pair("extra_snippets", "true")
            .append_pair("text_decorations", "false")
            .append_pair("safesearch", "moderate");
        if let Some(f) = brave_freshness(parsed, params.recency) {
            q.append_pair("freshness", &f);
        }
    }
    let cancel = &params.cx.cancel;
    let request = async {
        let response = client()
            .get(url)
            .header("Accept", "application/json")
            .header("X-Subscription-Token", api_key)
            .send()
            .await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let error_text =
                read_limited_text(response, "brave", MAX_ERROR_BYTES, true, cancel).await?;
            if let Some(c) = classify_provider_http_error("brave", status, &error_text) {
                return Err(c.into());
            }
            return Err(SearchProviderError::new(
                "brave",
                format!("Brave API error ({status}): {error_text}"),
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
        let request_id = header("x-request-id").or_else(|| header("request-id"));
        let raw = read_limited_text(response, "brave", MAX_RESPONSE_BYTES, false, cancel).await?;
        let data: Value = serde_json::from_str(&raw).map_err(|_| {
            SearchProviderError::new("brave", "Brave API returned invalid JSON", Some(500))
        })?;
        Ok((data, request_id))
    };
    cancellable(cancel, tokio::time::timeout(params.timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

async fn search_brave(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let api_key = params.cx.env.credential("brave").await.ok_or_else(|| {
        SearchError::Other(
            "Brave credentials not found. Set BRAVE_API_KEY or configure an API key for provider \"brave\".".into(),
        )
    })?;
    let (response, request_id) = call_brave_search(&api_key, params, num_results).await?;

    let mut sources = Vec::new();
    let results = response
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(Value::as_array);
    for result in results.into_iter().flatten().filter(|r| r.is_object()) {
        let Some(url) = normalize_url(result.get("url")) else {
            continue;
        };
        let published_date = normalize_text(result.get("age"), 100);
        sources.push(SearchSource {
            title: normalize_text(result.get("title"), 300).unwrap_or_else(|| url.clone()),
            url,
            snippet: build_snippet(result),
            age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
            published_date,
            author: None,
        });
    }
    sources.truncate(num_results as usize);
    Ok(SearchResponse {
        provider: "brave".into(),
        sources,
        request_id,
        auth_mode: Some("api_key".into()),
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "brave"
    }

    fn label(&self) -> &'static str {
        "Brave"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.credential("brave").await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_brave(params).boxed()
    }
}
