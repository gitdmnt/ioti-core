//! Mojeek web search (omp `providers/mojeek.ts`), an independent index. omp solves Mojeek's ALTCHA
//! interstitial in a headless browser; without one the robot wall is reported directly.

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use scraper::Html;

use super::browser_page::{BrowserFetchOptions, LoadedHtmlPage, browser_fetch};
use super::google::{sel, text_of};
use super::utils::{classify_provider_http_error, normalize_search_text};
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_scraper_query};
use crate::web::search::types::{SearchError, SearchProviderError, SearchResponse, SearchSource};
use crate::web::search::utils::clamp_num_results;

const MOJEEK_ORIGIN: &str = "https://www.mojeek.de";
const MOJEEK_HOME_URL: &str = "https://www.mojeek.de/?arc=none&lang=en&lb=en&theme=dark";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;

#[derive(Debug, PartialEq)]
struct ParsedResult {
    title: String,
    url: String,
    snippet: Option<String>,
}

/// Mojeek links targets directly; drop non-http schemes and intra-Mojeek navigation rows.
fn normalize_result_url(href: &str) -> Option<String> {
    let url = url::Url::parse(MOJEEK_HOME_URL).ok()?.join(href).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str().unwrap_or("");
    let own = ["mojeek.com", "mojeek.co.uk", "mojeek.fr", "mojeek.de"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")));
    (!own).then(|| url.to_string())
}

/// `ul.results-standard > li` rows with `h2 > a.title` and snippet `p.s`; rows without a title
/// anchor (infoboxes, spelling suggestions) are skipped.
fn parse_html_results(html: &str) -> Vec<ParsedResult> {
    let document = Html::parse_document(html);
    let h2_sel = sel("h2 a.title");
    let a_sel = sel("a.title");
    let s_sel = sel("p.s");
    let mut results = Vec::new();
    for item in document.select(&sel("ul.results-standard > li")) {
        let Some(anchor) = item
            .select(&h2_sel)
            .next()
            .or_else(|| item.select(&a_sel).next())
        else {
            continue;
        };
        let Some(href) = anchor.value().attr("href").filter(|h| !h.is_empty()) else {
            continue;
        };
        let Some(url) = normalize_result_url(href) else {
            continue;
        };
        let Some(title) = normalize_search_text(&text_of(anchor)) else {
            continue;
        };
        let snippet = item
            .select(&s_sel)
            .next()
            .and_then(|s| normalize_search_text(&text_of(s)));
        results.push(ParsedResult {
            title,
            url,
            snippet,
        });
    }
    results
}

/// Re-emitted syntax: `site:`, phrases and `-` exclusions. Mojeek's own date syntax differs from
/// `after:`/`before:`, so dates and `in*:` are left to the pipeline's post-filter.
const MOJEEK_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: false,
    site: true,
    in_url: false,
    in_title: false,
    in_text: false,
    filetype: false,
    date_range: false,
};

fn build_search_url(params: &SearchParams<'_>, num_results: u32) -> String {
    let mut url = url::Url::parse(&format!("{MOJEEK_ORIGIN}/search")).unwrap();
    {
        let mut q = url.query_pairs_mut();
        q.append_pair(
            "q",
            &format_scraper_query(params.query, params.parsed, &MOJEEK_QUERY_SYNTAX),
        );
        q.append_pair("t", &num_results.to_string());
        q.append_pair("arc", "none");
        q.append_pair("lang", "en");
        q.append_pair("lb", "en");
        q.append_pair("theme", "dark");
        // `since` accepts day/week/month/year verbatim (crawl/modification time).
        if let Some(r) = params.recency {
            q.append_pair("since", r.as_str());
        }
    }
    url.to_string()
}

static AUTOMATED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)sending automated queries").unwrap());

/// ALTCHA captcha page (HTTP 200) or the "automated queries" refusal (HTTP 403).
fn is_robot_page(page: &LoadedHtmlPage) -> bool {
    (page.html.contains("altcha-widget")
        || page.html.contains("captcha-wrap")
        || AUTOMATED_RE.is_match(&page.html))
        && !page.html.contains("results-standard")
}

fn provider_error(message: impl Into<String>, status: u16) -> SearchError {
    SearchProviderError::new("mojeek", message, Some(status)).into()
}

async fn call_mojeek_html(
    params: &SearchParams<'_>,
    num_results: u32,
) -> Result<String, SearchError> {
    let url = build_search_url(params, num_results);
    let fetched = tokio::time::timeout(
        params.timeout,
        browser_fetch(
            &url,
            BrowserFetchOptions {
                randomize_headers: false,
                referer: Some(MOJEEK_HOME_URL),
                ..Default::default()
            },
            &params.cx.cancel,
        ),
    )
    .await;
    let page = match fetched {
        Err(_) => return Err(provider_error("Mojeek search timed out.", 504)),
        Ok(Err(SearchError::Other(message))) => {
            return Err(provider_error(
                format!("Mojeek search failed: {message}"),
                503,
            ));
        }
        Ok(r) => r?,
    };
    if is_robot_page(&page) {
        return Err(provider_error(
            "Mojeek blocked the request with its automated-queries wall. Mojeek rate-limits scripted searches from datacenter/shared-egress IPs; retry later or configure another provider such as Brave, Tavily, Exa, or Kagi.",
            429,
        ));
    }
    if !(200..300).contains(&page.status) {
        if let Some(e) = classify_provider_http_error("mojeek", page.status, &page.html) {
            return Err(e.into());
        }
        return Err(provider_error(
            format!("Mojeek HTML error ({})", page.status),
            page.status,
        ));
    }
    Ok(page.html)
}

async fn search_mojeek(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let html = call_mojeek_html(params, num_results).await?;
    let mut seen = HashSet::new();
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
        provider: "mojeek".into(),
        sources,
        ..Default::default()
    })
}

/// Mojeek (independent index, no API key required).
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "mojeek"
    }
    fn label(&self) -> &'static str {
        "Mojeek"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_mojeek(params).boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_results() {
        let html = r#"<ul class="results-standard">
<li><a class="ob" href="https://example.com/a">example.com</a><h2><a class="title" href="https://example.com/a">Example  A</a></h2><p class="s">Desc A</p></li>
<li class="clu-result"><a class="title" href="https://example.org/b">B</a></li>
<li><h2><a class="title" href="/search?q=more">More</a></h2></li>
<li><p>Did you mean</p></li>
</ul>"#;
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
                    snippet: None,
                },
            ]
        );
    }
}
