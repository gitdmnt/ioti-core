//! Google web search by fetching the HTML results page (omp `providers/google.ts`). omp escalates
//! blocked pages to a headless browser; without one the block is reported directly.

use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use scraper::{ElementRef, Html, Selector};

use super::browser_page::{BrowserFetchOptions, LoadedHtmlPage, browser_fetch};
use super::utils::normalize_search_text;
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_scraper_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::clamp_num_results;

const GOOGLE_HOME_URL: &str = "https://www.google.com/";
const GOOGLE_SEARCH_URL: &str = "https://www.google.com/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;

fn recency_to_tbs(recency: Recency) -> &'static str {
    match recency {
        Recency::Day => "qdr:d",
        Recency::Week => "qdr:w",
        Recency::Month => "qdr:m",
        Recency::Year => "qdr:y",
    }
}

const GOOGLE_SNIPPET_SELECTORS: &[&str] = &[
    "[data-sncf='1'] .VwiC3b",
    ".VwiC3b",
    ".IsZvec",
    ".BNeawe.s3v9rd",
    "[data-sncf='1']",
];

#[derive(Debug, PartialEq)]
struct ParsedResult {
    title: String,
    url: String,
    snippet: Option<String>,
}

pub(super) fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("valid selector")
}

/// DOM `Element.closest`: the element itself or its nearest ancestor matching `selector`.
pub(super) fn closest<'a>(el: ElementRef<'a>, selector: &Selector) -> Option<ElementRef<'a>> {
    std::iter::once(el)
        .chain(el.ancestors().filter_map(ElementRef::wrap))
        .find(|e| selector.matches(e))
}

pub(super) fn text_of(el: ElementRef<'_>) -> String {
    el.text().collect()
}

fn is_google_host(url: &url::Url) -> bool {
    matches!(url.host_str(), Some("google.com" | "www.google.com"))
}

/// Resolve a result href, unwrapping `/url?q=` redirects; drops Google-internal and non-http links.
fn unwrap_result_url(href: &str) -> Option<String> {
    let base = url::Url::parse(GOOGLE_HOME_URL).ok()?;
    let mut url = base.join(href).ok()?;
    if is_google_host(&url) && url.path() == "/url" {
        let get = |k: &str| {
            url.query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
                .filter(|v| !v.is_empty())
        };
        let target = get("q").or_else(|| get("url"))?;
        url = url::Url::parse(&target).ok()?;
    }
    if !matches!(url.scheme(), "http" | "https") || is_google_host(&url) {
        return None;
    }
    Some(url.to_string())
}

static READ_MORE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s*Read more$").unwrap());

fn find_snippet(heading: ElementRef<'_>) -> Option<String> {
    let container = closest(heading, &sel(".tF2Cxc, .MjjYud, .Gx5Zad")).or_else(|| {
        heading
            .parent()
            .and_then(|p| p.parent())
            .and_then(ElementRef::wrap)
    })?;
    GOOGLE_SNIPPET_SELECTORS.iter().find_map(|s| {
        let text = container
            .select(&sel(s))
            .next()
            .and_then(|e| normalize_search_text(&text_of(e)))
            .unwrap_or_default();
        let text = READ_MORE_RE.replace(&text, "").into_owned();
        (!text.is_empty()).then_some(text)
    })
}

fn parse_html_results(html: &str) -> Vec<ParsedResult> {
    let document = Html::parse_document(html);
    let anchor_sel = sel("a");
    let mut results = Vec::new();
    for heading in document.select(&sel("h3")) {
        let Some(href) = closest(heading, &anchor_sel).and_then(|a| a.value().attr("href")) else {
            continue;
        };
        let Some(url) = unwrap_result_url(href) else {
            continue;
        };
        let Some(title) = normalize_search_text(&text_of(heading)) else {
            continue;
        };
        results.push(ParsedResult {
            title,
            url,
            snippet: find_snippet(heading),
        });
    }
    results
}

fn build_search_url(params: &SearchParams<'_>, num_results: u32) -> String {
    let mut url = url::Url::parse(GOOGLE_SEARCH_URL).unwrap();
    {
        let mut q = url.query_pairs_mut();
        q.append_pair(
            "q",
            &format_scraper_query(params.query, params.parsed, &GOOGLE_QUERY_SYNTAX),
        );
        q.append_pair("num", &num_results.to_string());
        q.append_pair("hl", "en");
        q.append_pair("gl", "us");
        q.append_pair("udm", "14");
        q.append_pair("pws", "0");
        if let Some(r) = params.recency {
            q.append_pair("tbs", recency_to_tbs(r));
        }
    }
    url.to_string()
}

#[derive(PartialEq)]
enum BlockReason {
    Javascript,
    Traffic,
}

static H3_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<h3\b").unwrap());
static TRAFFIC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)unusual traffic|detected unusual traffic|g-recaptcha").unwrap()
});

fn block_reason(page: &LoadedHtmlPage) -> Option<BlockReason> {
    if page.html.contains("/httpservice/retry/enablejs") && !H3_RE.is_match(&page.html) {
        return Some(BlockReason::Javascript);
    }
    if page.status == 403
        || page.status == 429
        || page.url.contains("/sorry/")
        || TRAFFIC_RE.is_match(&page.html)
    {
        return Some(BlockReason::Traffic);
    }
    None
}

fn provider_error(message: impl Into<String>, status: u16) -> SearchError {
    SearchProviderError::new("google", message, Some(status)).into()
}

async fn call_google_html(
    params: &SearchParams<'_>,
    num_results: u32,
) -> Result<String, SearchError> {
    let url = build_search_url(params, num_results);
    let fetched = tokio::time::timeout(
        params.timeout,
        browser_fetch(
            &url,
            BrowserFetchOptions {
                referer: Some(GOOGLE_HOME_URL),
                ..Default::default()
            },
            &params.cx.cancel,
        ),
    )
    .await;
    let page = match fetched {
        Err(_) => return Err(provider_error("Google browser search timed out.", 504)),
        Ok(Err(SearchError::Other(message))) => {
            return Err(provider_error(
                format!("Google browser search failed: {message}"),
                503,
            ));
        }
        Ok(r) => r?,
    };
    let blocked = block_reason(&page);
    if blocked == Some(BlockReason::Traffic) {
        return Err(provider_error(
            "Google blocked the browser search with an automated-traffic challenge. Try another web search provider or retry later.",
            429,
        ));
    }
    if !(200..300).contains(&page.status) {
        return Err(provider_error(
            format!("Google HTML error ({})", page.status),
            page.status,
        ));
    }
    if blocked == Some(BlockReason::Javascript) {
        return Err(provider_error(
            "Google returned its JavaScript challenge instead of rendered search results.",
            429,
        ));
    }
    Ok(page.html)
}

async fn search_google(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let html = call_google_html(params, num_results).await?;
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
        provider: "google".into(),
        sources,
        ..Default::default()
    })
}

/// Google Search via its HTML page; no API key required.
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "google"
    }
    fn label(&self) -> &'static str {
        "Google"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_google(params).boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_results() {
        let html = r#"<html><body>
<div class="MjjYud"><div class="tF2Cxc">
  <a href="/url?q=https://example.com/a&amp;sa=U"><h3>Example   A</h3></a>
  <div class="VwiC3b">Snippet text Read more</div>
</div></div>
<div class="MjjYud"><a href="https://www.google.com/preferences"><h3>Settings</h3></a></div>
<div><div><a href="https://example.org/b"><h3>B</h3></a><span class="IsZvec">Other</span></div></div>
</body></html>"#;
        assert_eq!(
            parse_html_results(html),
            vec![
                ParsedResult {
                    title: "Example A".into(),
                    url: "https://example.com/a".into(),
                    snippet: Some("Snippet text".into()),
                },
                ParsedResult {
                    title: "B".into(),
                    url: "https://example.org/b".into(),
                    snippet: Some("Other".into()),
                },
            ]
        );
    }
}
