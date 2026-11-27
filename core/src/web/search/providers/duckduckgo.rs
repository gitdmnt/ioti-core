//! DuckDuckGo's no-JS HTML search frontend (omp `providers/duckduckgo.ts`). POST `q=…` to
//! receive a static results page parseable without a browser. The Instant Answer API only
//! answers Wikipedia/Wolfram-style topics, so it is not used.

use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use reqwest::Method;
use router::Model;

use super::browser_page::{BrowserFetchOptions, browser_fetch};
use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, format_scraper_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const DUCKDUCKGO_HTML_URL: &str = "https://html.duckduckgo.com/html/";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;

/// Recency → DDG `df` form param.
fn recency_to_df(recency: Recency) -> &'static str {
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
    /// ISO timestamp lifted from the result row, when DDG emits one.
    published_date: Option<String>,
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

re!(TAG_RE, r"<[^>]*>");
re!(DEC_ENTITY_RE, r"&#(\d+);");
re!(HEX_ENTITY_RE, r"(?i)&#x([0-9a-f]+);");
re!(NBSP_RE, r"(?i)&nbsp;");
re!(AMP_RE, r"(?i)&amp;");
re!(LT_RE, r"(?i)&lt;");
re!(GT_RE, r"(?i)&gt;");
re!(QUOT_RE, r"(?i)&quot;");
re!(APOS_RE, r"(?i)&#39;|&apos;");
re!(WS_RE, r"\s+");

/// Decode an HTML fragment from DDG markup: strip inline tags, unescape the entities DDG emits,
/// normalize whitespace.
fn decode_html_text(value: &str) -> String {
    let s = TAG_RE.replace_all(value, " ");
    let code_char = |n: Option<u32>| {
        n.and_then(char::from_u32)
            .map(String::from)
            .unwrap_or_default()
    };
    let s = DEC_ENTITY_RE.replace_all(&s, |c: &regex::Captures| code_char(c[1].parse().ok()));
    let s = HEX_ENTITY_RE.replace_all(&s, |c: &regex::Captures| {
        code_char(u32::from_str_radix(&c[1], 16).ok())
    });
    let s = NBSP_RE.replace_all(&s, " ");
    let s = AMP_RE.replace_all(&s, "&");
    let s = LT_RE.replace_all(&s, "<");
    let s = GT_RE.replace_all(&s, ">");
    let s = QUOT_RE.replace_all(&s, "\"");
    let s = APOS_RE.replace_all(&s, "'");
    WS_RE.replace_all(&s, " ").trim().to_string()
}

re!(
    AD_RE,
    r"(?i)^(?:https?:)?//(?:www\.)?duckduckgo\.com/y\.js(?:[?#]|$)"
);
re!(UDDG_RE, r"[?&]uddg=([^&]+)");

/// Resolve a DDG result href to its target: unwraps `//duckduckgo.com/l/?uddg=` redirects,
/// completes protocol-relative links, drops ad click redirects.
fn unwrap_result_url(href: &str) -> Option<String> {
    if href.is_empty() {
        return None;
    }
    let decoded = AMP_RE.replace_all(href, "&");
    if AD_RE.is_match(&decoded) {
        return None;
    }
    if let Some(c) = UDDG_RE.captures(&decoded) {
        return urlencoding::decode(&c[1]).ok().map(|s| s.into_owned());
    }
    if let Some(rest) = decoded.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    if decoded.starts_with("http://") || decoded.starts_with("https://") {
        return Some(decoded.into_owned());
    }
    None
}

re!(
    EXTRAS_URL_RE,
    r#"(?i)<div\b[^>]*\bclass="[^"]*\bresult__extras__url\b[^"]*"[^>]*>([\s\S]*?)</div>"#
);
re!(SPAN_RE, r"(?i)<span\b[^>]*>([\s\S]*?)</span>");
re!(DATE_RE, r"^\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}|$)");

/// Publication timestamp from the row's `result__extras__url` container only, so a date-shaped
/// value inside the snippet is never attributed as publication metadata.
fn extract_published_date(block: &str) -> Option<String> {
    let extras = EXTRAS_URL_RE.captures(block)?;
    SPAN_RE
        .captures_iter(&extras[1])
        .map(|m| decode_html_text(&m[1]))
        .find(|text| DATE_RE.is_match(text))
}

re!(
    BOUNDARY_RE,
    r#"<div\b[^>]*\bclass="[^"]*\b(?:result|nav-link)\b"#
);
re!(
    BLOCK_START_RE,
    r#"^<div\b[^>]*\bclass="[^"]*\bresult\b[^"]*"[^>]*>"#
);
re!(
    TITLE_RE,
    r#"<a\b[^>]*\bclass="[^"]*\bresult__a\b[^"]*"[^>]*\bhref="([^"]+)"[^>]*>([\s\S]*?)</a>"#
);
re!(
    SNIPPET_RE,
    r#"<(?:a|div|span)\b[^>]*\bclass="[^"]*\bresult__snippet\b[^"]*"[^>]*>([\s\S]*?)</(?:a|div|span)>"#
);

/// Result blocks in document order: each `<div class="result …">` runs until the next result or
/// `nav-link` div. Ads, rows without a title link, and the pagination row are skipped.
fn parse_html_results(html: &str) -> Vec<ParsedResult> {
    let boundaries: Vec<usize> = BOUNDARY_RE.find_iter(html).map(|m| m.start()).collect();
    let mut results = Vec::new();
    let mut cursor = 0;
    for &start in &boundaries {
        if start < cursor {
            continue;
        }
        let Some(open) = BLOCK_START_RE.find(&html[start..]) else {
            continue;
        };
        let body_start = start + open.end();
        let body_end = boundaries
            .iter()
            .copied()
            .find(|&b| b >= body_start)
            .unwrap_or(html.len());
        cursor = body_end;
        let block = &html[body_start..body_end];
        let Some(title) = TITLE_RE.captures(block) else {
            continue;
        };
        let Some(url) = unwrap_result_url(&title[1]) else {
            continue;
        };
        let title_text = decode_html_text(&title[2]);
        if title_text.is_empty() {
            continue;
        }
        let snippet = SNIPPET_RE
            .captures(block)
            .map(|s| decode_html_text(&s[1]))
            .filter(|s| !s.is_empty());
        results.push(ParsedResult {
            title: title_text,
            url,
            snippet,
            published_date: extract_published_date(block),
        });
    }
    results
}

re!(FORM_RE, r"(?i)<form\b[^>]*>([\s\S]*?)</form>");
re!(INPUT_RE, r"(?i)<input\b[^>]*>");
re!(NAME_RE, r#"(?i)\bname\s*=\s*(?:"([^"\n]*)"|'([^'\n]*)')"#);
re!(VALUE_RE, r#"(?i)\bvalue\s*=\s*(?:"([^"\n]*)"|'([^'\n]*)')"#);

fn quoted_attr(re: &Regex, tag: &str) -> Option<String> {
    let c = re.captures(tag)?;
    Some(c.get(1).or_else(|| c.get(2))?.as_str().to_string())
}

/// Hidden fields of DDG's next-page form (the one carrying `s` and `vqd`). Inputs are parsed one
/// by one since attribute order varies.
fn parse_continuation_form(html: &str) -> Option<Vec<(String, String)>> {
    for form_match in FORM_RE.captures_iter(html) {
        let mut form = Vec::new();
        for input in INPUT_RE.find_iter(&form_match[1]) {
            let tag = input.as_str();
            if let (Some(name), Some(value)) =
                (quoted_attr(&NAME_RE, tag), quoted_attr(&VALUE_RE, tag))
                && !name.is_empty()
            {
                form.push((decode_html_text(&name), decode_html_text(&value)));
            }
        }
        let has = |k: &str| form.iter().any(|(n, _)| n == k);
        if has("s") && has("vqd") {
            return Some(form);
        }
    }
    None
}

/// The bot-challenge modal; DDG mixes 200/202 statuses on it, so the body is the signal.
fn is_anomaly_response(html: &str) -> bool {
    html.contains("anomaly-modal") || html.contains("anomaly.js")
}

/// Syntax the DDG HTML frontend parses. Date bounds are off: DDG ignores them, so they are
/// stripped and left to the pipeline's post-filter.
const DDG_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: true,
    site: true,
    in_url: true,
    in_title: true,
    in_text: true,
    filetype: true,
    date_range: false,
};

/// DuckDuckGo's documented `kl` values (provider-specific, not mechanically derivable).
const DDG_KL_CODES: &[&str] = &[
    "xa-ar", "xa-en", "ar-es", "au-en", "at-de", "be-fr", "be-nl", "br-pt", "bg-bg", "ca-en",
    "ca-fr", "ct-ca", "cl-es", "cn-zh", "co-es", "hr-hr", "cz-cs", "dk-da", "ee-et", "fi-fi",
    "fr-fr", "de-de", "gr-el", "hk-tzh", "hu-hu", "in-en", "id-id", "id-en", "ie-en", "il-he",
    "it-it", "jp-jp", "kr-kr", "lv-lv", "lt-lt", "xl-es", "my-ms", "my-en", "mx-es", "nl-nl",
    "nz-en", "no-no", "pe-es", "ph-en", "ph-tl", "pl-pl", "pt-pt", "ro-ro", "ru-ru", "sg-en",
    "sk-sk", "sl-sl", "za-en", "es-es", "se-sv", "ch-de", "ch-fr", "ch-it", "tw-tzh", "th-th",
    "tr-tr", "ua-uk", "uk-en", "us-en", "ue-es", "ve-es", "vn-vi", "wt-wt",
];

/// BCP 47 locales whose DDG code is not a simple component swap.
const DDG_LOCALE_ALIASES: &[(&str, &str)] = &[
    ("ca-es", "ct-ca"),
    ("en-gb", "uk-en"),
    ("es-419", "xl-es"),
    ("es-us", "ue-es"),
    ("ja-jp", "jp-jp"),
    ("ko-kr", "kr-kr"),
    ("zh-hk", "hk-tzh"),
    ("zh-tw", "tw-tzh"),
];

re!(LOCALE_RE, r"^([a-z]{2})-([a-z]{2})$");

/// Map a `lang:` locale (`language-region`) onto DDG's `region-language` `kl` allowlist.
pub fn locale_to_kl(lang: Option<&str>) -> Option<String> {
    let locale = lang
        .filter(|l| !l.is_empty())?
        .to_lowercase()
        .replace('_', "-");
    if let Some((_, alias)) = DDG_LOCALE_ALIASES.iter().find(|(k, _)| *k == locale) {
        return Some(alias.to_string());
    }
    let c = LOCALE_RE.captures(&locale)?;
    let candidate = format!("{}-{}", &c[2], &c[1]);
    DDG_KL_CODES
        .contains(&candidate.as_str())
        .then_some(candidate)
}

fn create_form(params: &SearchParams<'_>) -> Vec<(String, String)> {
    let mut form = vec![
        (
            "q".to_string(),
            format_scraper_query(params.query, params.parsed, &DDG_QUERY_SYNTAX),
        ),
        (
            "kl".to_string(),
            locale_to_kl(params.parsed.lang.as_deref()).unwrap_or_else(|| "us-en".into()),
        ),
    ];
    if let Some(r) = params.recency {
        form.push(("df".into(), recency_to_df(r).into()));
    }
    // Empty `b` matches a real browser form submission.
    form.push(("b".into(), String::new()));
    form
}

fn encode_form(form: &[(String, String)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish()
}

async fn call_html(
    params: &SearchParams<'_>,
    form: &[(String, String)],
) -> Result<String, SearchError> {
    let page = browser_fetch(
        DUCKDUCKGO_HTML_URL,
        BrowserFetchOptions {
            referer: Some("https://html.duckduckgo.com/"),
            method: Method::POST,
            body: Some(encode_form(form)),
            headers: &[("Content-Type", "application/x-www-form-urlencoded")],
            ..Default::default()
        },
        &params.cx.cancel,
    )
    .await?;
    let body = page.html;
    if !(200..300).contains(&page.status) {
        if let Some(e) = classify_provider_http_error("duckduckgo", page.status, &body) {
            return Err(e.into());
        }
        return Err(SearchProviderError::new(
            "duckduckgo",
            format!("DuckDuckGo HTML error ({})", page.status),
            Some(page.status),
        )
        .into());
    }
    if is_anomaly_response(&body) {
        return Err(SearchProviderError::new(
            "duckduckgo",
            "DuckDuckGo blocked the request with a bot-detection challenge. DuckDuckGo throttles automated HTML searches from datacenter/shared-egress IPs; configure a credentialed provider such as Brave, Tavily, Exa, or Kagi for reliable web search.",
            Some(429),
        )
        .into());
    }
    Ok(body)
}

async fn search_duckduckgo(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    ) as usize;
    let mut sources: Vec<SearchSource> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut form = Some(create_form(params));
    while let Some(current) = form.take() {
        if sources.len() >= num_results {
            break;
        }
        let html = call_html(params, &current).await?;
        let before = sources.len();
        for result in parse_html_results(&html) {
            if !seen.insert(result.url.clone()) {
                continue;
            }
            sources.push(SearchSource {
                age_seconds: result
                    .published_date
                    .as_deref()
                    .and_then(date_to_age_seconds),
                title: result.title,
                url: result.url,
                snippet: result.snippet,
                published_date: result.published_date,
                author: None,
            });
            if sources.len() >= num_results {
                break;
            }
        }
        if sources.len() == before {
            break;
        }
        form = parse_continuation_form(&html);
    }
    Ok(SearchResponse {
        provider: "duckduckgo".into(),
        sources,
        ..Default::default()
    })
}

/// DuckDuckGo (no API key required).
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "duckduckgo"
    }
    fn label(&self) -> &'static str {
        "DuckDuckGo"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            tokio::time::timeout(params.timeout, search_duckduckgo(params))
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
    fn parses_results_and_continuation() {
        let html = r#"
<div class="result results_links web-result">
  <h2><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&amp;rut=x">Example <b>A</b></a></h2>
  <div class="result__extras__url"><a>example.com</a><span>&nbsp; &nbsp; 2026-07-30T20:19:00.0000000</span></div>
  <a class="result__snippet" href="x">First &amp; best</a>
</div>
<div class="result result--ad"><a class="result__a" href="https://duckduckgo.com/y.js?ad=1">Ad</a></div>
<div class="result"><a class="result__a" href="https://example.org/b">B</a></div>
<div class="nav-link"><form action="/html/" method="post"><input type="hidden" value="30" name="s"><input name="vqd" value="4-1" type="hidden"><input type="submit" value="Next"></form></div>
"#;
        let results = parse_html_results(html);
        assert_eq!(
            results,
            vec![
                ParsedResult {
                    title: "Example A".into(),
                    url: "https://example.com/a".into(),
                    snippet: Some("First & best".into()),
                    published_date: Some("2026-07-30T20:19:00.0000000".into()),
                },
                ParsedResult {
                    title: "B".into(),
                    url: "https://example.org/b".into(),
                    snippet: None,
                    published_date: None,
                },
            ]
        );
        let form = parse_continuation_form(html).unwrap();
        assert_eq!(
            form,
            vec![("s".into(), "30".into()), ("vqd".into(), "4-1".into())]
        );
        assert_eq!(locale_to_kl(Some("de_DE")).as_deref(), Some("de-de"));
        assert_eq!(locale_to_kl(Some("en-GB")).as_deref(), Some("uk-en"));
    }
}
