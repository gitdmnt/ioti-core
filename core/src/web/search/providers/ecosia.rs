//! Ecosia web search (omp `providers/ecosia.ts`). Ecosia serves a server-rendered results page:
//! `<article data-test-id="organic-result">` blocks whose title anchor carries the target URL
//! directly. The site sits behind Cloudflare; challenge pages are reported as blocks.
//!
//! Recency is ignored: Ecosia exposes no working date filter.

use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use scraper::Html;

use super::browser_page::{BrowserFetchOptions, LoadedHtmlPage, browser_fetch};
use super::google::{closest, sel, text_of};
use super::utils::{classify_provider_http_error, normalize_search_text};
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_scraper_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::clamp_num_results;

const ECOSIA_HOME_URL: &str = "https://www.ecosia.org/";
const ECOSIA_SEARCH_URL: &str = "https://www.ecosia.org/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;

#[derive(Debug, PartialEq)]
struct ParsedResult {
    title: String,
    url: String,
    snippet: Option<String>,
}

/// Accept http(s) targets that do not point back at ecosia.org.
fn resolve_result_url(href: &str) -> Option<String> {
    let url = url::Url::parse(ECOSIA_HOME_URL).ok()?.join(href).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || matches!(url.host_str(), Some("ecosia.org" | "www.ecosia.org"))
    {
        return None;
    }
    Some(url.to_string())
}

/// Organic results in document order. The inner `web-result-description` paragraph is preferred
/// over its `result-description` container, which also holds screen-reader thumbnail captions.
/// Ads and infobox cards use other test-ids.
fn parse_html_results(html: &str) -> Vec<ParsedResult> {
    let document = Html::parse_document(html);
    let title_sel = sel(r#"[data-test-id="result-title"]"#);
    let desc_sel = sel(r#"[data-test-id="web-result-description"]"#);
    let container_sel = sel(r#"[data-test-id="result-description"]"#);
    let anchor_sel = sel("a");
    let mut results = Vec::new();
    for article in document.select(&sel(r#"article[data-test-id="organic-result"]"#)) {
        let Some(heading) = article.select(&title_sel).next() else {
            continue;
        };
        let Some(href) = closest(heading, &anchor_sel).and_then(|a| a.value().attr("href")) else {
            continue;
        };
        let Some(url) = resolve_result_url(href) else {
            continue;
        };
        let Some(title) = normalize_search_text(&text_of(heading)) else {
            continue;
        };
        let snippet = article
            .select(&desc_sel)
            .next()
            .or_else(|| article.select(&container_sel).next())
            .and_then(|d| normalize_search_text(&text_of(d)));
        results.push(ParsedResult {
            title,
            url,
            snippet,
        });
    }
    results
}

static ROBOT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)confirm you.{0,3}re not a robot").unwrap());

/// Cloudflare's managed challenge ("Ecosia Firewall") instead of results.
fn is_blocked_page(page: &LoadedHtmlPage) -> bool {
    page.status == 403
        || page.status == 429
        || page.html.contains("Ecosia Firewall")
        || page.html.contains("_cf_chl_opt")
        || page.html.contains("/cdn-cgi/challenge-platform/")
        || ROBOT_RE.is_match(&page.html)
}

fn provider_error(message: impl Into<String>, status: u16) -> SearchError {
    SearchProviderError::new("ecosia", message, Some(status)).into()
}

async fn call_ecosia_html(params: &SearchParams<'_>) -> Result<String, SearchError> {
    let mut url = url::Url::parse(ECOSIA_SEARCH_URL).unwrap();
    // Google-backed results: classic operators pass through inline.
    url.query_pairs_mut().append_pair(
        "q",
        &format_scraper_query(params.query, params.parsed, &GOOGLE_QUERY_SYNTAX),
    );
    let fetched = tokio::time::timeout(
        params.timeout,
        browser_fetch(
            url.as_str(),
            BrowserFetchOptions {
                referer: Some(ECOSIA_HOME_URL),
                ..Default::default()
            },
            &params.cx.cancel,
        ),
    )
    .await;
    let page = match fetched {
        Err(_) => return Err(provider_error("Ecosia search timed out.", 504)),
        Ok(Err(SearchError::Other(message))) => {
            return Err(provider_error(
                format!("Ecosia search failed: {message}"),
                503,
            ));
        }
        Ok(r) => r?,
    };
    if is_blocked_page(&page) {
        return Err(provider_error(
            "Ecosia blocked the request with a Cloudflare bot challenge. Ecosia's firewall throttles automated searches from datacenter/shared-egress IPs; try another web search provider such as DuckDuckGo, Brave, or Tavily.",
            429,
        ));
    }
    if !(200..300).contains(&page.status) {
        if let Some(e) = classify_provider_http_error("ecosia", page.status, &page.html) {
            return Err(e.into());
        }
        return Err(provider_error(
            format!("Ecosia HTML error ({})", page.status),
            page.status,
        ));
    }
    Ok(page.html)
}

async fn search_ecosia(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let html = call_ecosia_html(params).await?;
    let mut seen = std::collections::HashSet::new();
    let sources = parse_html_results(&html)
        .into_iter()
        .filter(|r| seen.insert(r.url.clone()))
        .take(num_results as usize)
        .map(|r| SearchSource {
            title: r.title,
            url: r.url,
            snippet: r.snippet,
            ..Default::default()
        })
        .collect();
    Ok(SearchResponse {
        provider: "ecosia".into(),
        sources,
        ..Default::default()
    })
}

/// Ecosia (no API key required).
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "ecosia"
    }
    fn label(&self) -> &'static str {
        "Ecosia"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_ecosia(params).boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_results() {
        let html = r#"<main>
<article data-test-id="organic-result">
  <a href="https://example.com/a"><h2 data-test-id="result-title"> Example A </h2></a>
  <div data-test-id="result-description"><span>Video caption</span><p data-test-id="web-result-description">Desc A</p></div>
</article>
<article data-test-id="ad-google"><a href="https://ads.example"><h2 data-test-id="result-title">Ad</h2></a></article>
<article data-test-id="organic-result"><a href="/images?q=x"><h2 data-test-id="result-title">Images</h2></a></article>
<article data-test-id="organic-result">
  <a href="https://example.org/b"><h2 data-test-id="result-title">B</h2></a>
  <div data-test-id="result-description">Desc B</div>
</article>
</main>"#;
        assert_eq!(
            parse_html_results(html),
            vec![
                ParsedResult {
                    title: "Example A".into(),
                    url: "https://example.com/a".into(),
                    snippet: Some("Desc A".into()),
                },
                ParsedResult {
                    title: "B".into(),
                    url: "https://example.org/b".into(),
                    snippet: Some("Desc B".into()),
                },
            ]
        );
    }
}
