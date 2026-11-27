//! Startpage web search (omp `providers/startpage.ts`). Startpage proxies Google behind fully
//! server-rendered pages. Its bot defense keys on skipping the homepage handshake: the search form
//! carries a session token (`sc`); posting without it redirects to the CAPTCHA shell. So: GET the
//! homepage, lift the form's hidden inputs, POST them back with the query.

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use reqwest::Method;
use router::Model;
use scraper::Html;

use super::browser_page::{BrowserFetchOptions, LoadedHtmlPage, browser_fetch};
use super::google::{sel, text_of};
use super::utils::{classify_provider_http_error, normalize_search_text};
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_scraper_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::clamp_num_results;

const STARTPAGE_HOME_URL: &str = "https://www.startpage.com/";
const STARTPAGE_SEARCH_URL: &str = "https://www.startpage.com/sp/search";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;

/// Recency → Startpage `with_date` param.
fn recency_to_with_date(recency: Recency) -> &'static str {
    match recency {
        Recency::Day => "d",
        Recency::Week => "w",
        Recency::Month => "m",
        Recency::Year => "y",
    }
}

#[derive(Debug, PartialEq)]
struct ParsedResult {
    title: String,
    url: String,
    snippet: Option<String>,
}

static CHALLENGE_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:errors|captcha)/").unwrap());

/// Startpage's CAPTCHA/error shell instead of results. A bare "captcha" substring is not used:
/// snippets for captcha-related queries would false-positive.
fn is_challenge_response(page: &LoadedHtmlPage) -> bool {
    if CHALLENGE_URL_RE.is_match(&page.url) || page.url.contains("/sp/captcha") {
        return true;
    }
    page.html.contains("component---src-pages-captcha") || page.html.contains("/sp/captcha")
}

/// Hidden inputs of the homepage's `/sp/search` form; `None` without the form or its `sc` token.
fn parse_search_form_inputs(html: &str) -> Option<Vec<(String, String)>> {
    let document = Html::parse_document(html);
    let form = document
        .select(&sel(r#"form[action="/sp/search"]"#))
        .next()?;
    let mut inputs: Vec<(String, String)> = Vec::new();
    for input in form.select(&sel(r#"input[type="hidden"]"#)) {
        let Some(name) = input.value().attr("name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let value = input.value().attr("value").unwrap_or("").to_string();
        match inputs.iter_mut().find(|(n, _)| n == name) {
            Some((_, v)) => *v = value,
            None => inputs.push((name.to_string(), value)),
        }
    }
    inputs
        .iter()
        .any(|(n, v)| n == "sc" && !v.is_empty())
        .then_some(inputs)
}

/// Accept http(s) targets that point away from Startpage.
fn sanitize_result_url(href: Option<&str>) -> Option<String> {
    let href = href.filter(|h| !h.is_empty())?;
    let url = url::Url::parse(STARTPAGE_HOME_URL).ok()?.join(href).ok()?;
    let host = url.host_str().unwrap_or("");
    if !matches!(url.scheme(), "http" | "https")
        || host == "startpage.com"
        || host.ends_with(".startpage.com")
    {
        return None;
    }
    Some(url.to_string())
}

/// Organic hits: `div.result` with `a.result-link` (heading `h2.wgl-title`) and optional
/// `p.description`. The adblock honeypot uses class `a-bg-result`, which the selector ignores.
fn parse_html_results(html: &str) -> Vec<ParsedResult> {
    let document = Html::parse_document(html);
    let link_sel = sel("a.result-link");
    let heading_sel = sel("h2, h3");
    let desc_sel = sel("p.description");
    let mut results = Vec::new();
    for block in document.select(&sel("div.result")) {
        let Some(anchor) = block.select(&link_sel).next() else {
            continue;
        };
        let Some(url) = sanitize_result_url(anchor.value().attr("href")) else {
            continue;
        };
        let title_el = anchor.select(&heading_sel).next().unwrap_or(anchor);
        let Some(title) = normalize_search_text(&text_of(title_el)) else {
            continue;
        };
        let snippet = block
            .select(&desc_sel)
            .next()
            .and_then(|d| normalize_search_text(&text_of(d)));
        results.push(ParsedResult {
            title,
            url,
            snippet,
        });
    }
    results
}

/// Best-effort homepage handshake; any failure (other than cancellation) yields `None` and the
/// caller falls back to a tokenless GET.
async fn fetch_form_inputs(
    params: &SearchParams<'_>,
) -> Result<Option<Vec<(String, String)>>, SearchError> {
    let page = match browser_fetch(
        STARTPAGE_HOME_URL,
        BrowserFetchOptions::default(),
        &params.cx.cancel,
    )
    .await
    {
        Ok(page) => page,
        Err(SearchError::Aborted) => return Err(SearchError::Aborted),
        Err(_) => return Ok(None),
    };
    if !(200..300).contains(&page.status) || is_challenge_response(&page) {
        return Ok(None);
    }
    Ok(parse_search_form_inputs(&page.html))
}

async fn call_startpage_html(params: &SearchParams<'_>) -> Result<String, SearchError> {
    let with_date = params.recency.map(recency_to_with_date);
    let query = format_scraper_query(params.query, params.parsed, &GOOGLE_QUERY_SYNTAX);
    let page = if let Some(mut form) = fetch_form_inputs(params).await? {
        let mut set = |k: &str, v: &str| match form.iter_mut().find(|(n, _)| n == k) {
            Some((_, value)) => *value = v.to_string(),
            None => form.push((k.to_string(), v.to_string())),
        };
        set("query", &query);
        if let Some(d) = with_date {
            set("with_date", d);
        }
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&form)
            .finish();
        browser_fetch(
            STARTPAGE_SEARCH_URL,
            BrowserFetchOptions {
                referer: Some(STARTPAGE_HOME_URL),
                method: Method::POST,
                body: Some(body),
                headers: &[("Content-Type", "application/x-www-form-urlencoded")],
                ..Default::default()
            },
            &params.cx.cancel,
        )
        .await?
    } else {
        let mut url = url::Url::parse(STARTPAGE_SEARCH_URL).unwrap();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("query", &query);
            if let Some(d) = with_date {
                q.append_pair("with_date", d);
            }
        }
        browser_fetch(
            url.as_str(),
            BrowserFetchOptions {
                referer: Some(STARTPAGE_HOME_URL),
                ..Default::default()
            },
            &params.cx.cancel,
        )
        .await?
    };
    if is_challenge_response(&page) {
        return Err(SearchProviderError::new(
            "startpage",
            "Startpage blocked the request with a CAPTCHA challenge. Startpage rate-limits automated searches from datacenter/shared-egress IPs; try another provider such as DuckDuckGo or Mojeek, or retry later.",
            Some(429),
        )
        .into());
    }
    if !(200..300).contains(&page.status) {
        if let Some(e) = classify_provider_http_error("startpage", page.status, &page.html) {
            return Err(e.into());
        }
        return Err(SearchProviderError::new(
            "startpage",
            format!("Startpage HTML error ({})", page.status),
            Some(page.status),
        )
        .into());
    }
    Ok(page.html)
}

async fn search_startpage(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let html = call_startpage_html(params).await?;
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
        provider: "startpage".into(),
        sources,
        ..Default::default()
    })
}

/// Startpage (no API key required).
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "startpage"
    }
    fn label(&self) -> &'static str {
        "Startpage"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            tokio::time::timeout(params.timeout, search_startpage(params))
                .await
                .unwrap_or_else(|_| Err(SearchError::Other("The operation timed out.".into())))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_form_and_results() {
        let home = r#"<form action="/sp/search" method="post">
<input type="hidden" name="lui" value="english"><input type="hidden" name="sc" value="tok123">
<input type="text" name="query"></form>"#;
        assert_eq!(
            parse_search_form_inputs(home),
            Some(vec![
                ("lui".into(), "english".into()),
                ("sc".into(), "tok123".into())
            ])
        );
        assert_eq!(
            parse_search_form_inputs("<form action=\"/sp/search\"></form>"),
            None
        );

        let html = r#"<div class="a-bg-result"><a class="result-link" href="https://honeypot.example">Trap</a></div>
<div class="result"><a class="result-link" href="https://example.com/a"><h2 class="wgl-title">Example  A</h2></a>
<p class="description">Desc A</p></div>
<div class="result"><a class="result-link" href="https://www.startpage.com/do/x">Internal</a></div>
<div class="result"><a class="result-link" href="https://example.org/b">B</a></div>"#;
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
