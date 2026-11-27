//! Shared provider helpers (omp `web/search/providers/utils.ts`). Hard timeouts are
//! `tokio::time::timeout(params.timeout, ..)` at the call site; credentials are `cx.env.credential`.

use std::sync::LazyLock;

use regex::Regex;
use tokio_util::sync::CancellationToken;

use crate::web::http::{decode_body, read_body_capped};
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchSource, provider_label};
use crate::web::search::utils::date_to_age_seconds;

/// Clamp a provider's sources to `num_results` and annotate `age_seconds` from `published_date`.
pub fn to_search_sources(sources: Vec<SearchSource>, num_results: usize) -> Vec<SearchSource> {
    sources
        .into_iter()
        .take(num_results)
        .map(|s| SearchSource {
            age_seconds: s.published_date.as_deref().and_then(date_to_age_seconds),
            author: None,
            ..s
        })
        .collect()
}

static CREDIT_BODY_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)credits?\s*(?:exhausted|exceeded)|quota|insufficient").unwrap()
});

/// Map quota/auth HTTP failures to compact provider-tagged errors; `None` when no known signal.
pub fn classify_provider_http_error(
    provider: &str,
    status: u16,
    body: &str,
) -> Option<SearchProviderError> {
    let message = if CREDIT_BODY_PATTERN.is_match(body) {
        format!("{provider}: credits exhausted")
    } else {
        match status {
            402 => format!("{provider}: 402 credits exhausted"),
            401 => format!("{provider}: 401 unauthorized"),
            403 => format!("{provider}: 403 forbidden"),
            _ => return None,
        }
    };
    Some(SearchProviderError::new(provider, message, Some(status)))
}

/// Collapse whitespace runs; `None` for blank values.
pub fn normalize_search_text(value: &str) -> Option<String> {
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// Bare, deduplicated hosts from `site:` values (`github.com/anthropics` → `github.com`) for
/// provider domain filters; paths are enforced by the lenient post-filter.
pub fn site_hosts(sites: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for site in sites {
        let host = site.split('/').next().unwrap_or("");
        if !host.is_empty() && !hosts.iter().any(|h| h == host) {
            hosts.push(host.to_string());
        }
    }
    hosts
}

/// Query text for APIs taking only plain terms. Directive-free queries pass through verbatim;
/// a directives-only query falls back to its constraint values. Errors (400) when nothing remains.
pub fn keyword_query(
    provider: &str,
    parsed: &StructuredQuery,
    syntax: &QuerySyntax,
) -> Result<String, SearchProviderError> {
    let query = if parsed.has_directives {
        format_query(
            &StructuredQuery {
                raw: String::new(),
                ..parsed.clone()
            },
            syntax,
        )
    } else {
        parsed.raw.trim().to_string()
    };
    if !query.is_empty() {
        return Ok(query);
    }
    Err(SearchProviderError::new(
        provider,
        format!(
            "{} needs search terms; date-only queries are not supported",
            provider_label(provider)
        ),
        Some(400),
    ))
}

/// Read a provider response body up to `max_bytes`, truncating or failing past the cap.
pub async fn read_limited_text(
    response: reqwest::Response,
    provider: &str,
    max_bytes: usize,
    truncate: bool,
    cancel: &CancellationToken,
) -> Result<String, SearchError> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = read_body_capped(response, max_bytes, cancel).await??;
    if body.truncated && !truncate {
        return Err(SearchProviderError::new(
            provider,
            format!("{} API response exceeded 2 MiB", provider_label(provider)),
            Some(500),
        )
        .into());
    }
    Ok(decode_body(&body.bytes, &content_type))
}

/// Keep only absolute http(s) URLs, normalized.
pub fn normalize_http_url(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}
