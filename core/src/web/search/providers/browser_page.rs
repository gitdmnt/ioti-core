//! Browser-profiled HTML fetch (omp `providers/browser-page.ts`).
//!
//! omp escalates rejected responses to a stealth headless browser; the harness has no browser, so
//! callers receive the fetched page and apply their own block detection to it.

use reqwest::Method;

use super::browser_headers::build_browser_navigation_headers;
use crate::web::http::{cancellable, client, decode_body};
use crate::web::search::types::SearchError;
use tokio_util::sync::CancellationToken;

/// HTML plus the response status and final URL after redirects.
#[derive(Clone, Debug)]
pub struct LoadedHtmlPage {
    pub html: String,
    pub status: u16,
    pub url: String,
}

/// Controls a browser-profiled fetch.
pub struct BrowserFetchOptions<'a> {
    /// `false` keeps the stable Mac Chrome fingerprint.
    pub randomize_headers: bool,
    /// Sends `Referer` with `Sec-Fetch-Site: same-origin`.
    pub referer: Option<&'a str>,
    pub method: Method,
    pub body: Option<String>,
    /// Extra headers, applied last.
    pub headers: &'a [(&'a str, &'a str)],
}

impl Default for BrowserFetchOptions<'_> {
    fn default() -> Self {
        Self {
            randomize_headers: true,
            referer: None,
            method: Method::GET,
            body: None,
            headers: &[],
        }
    }
}

/// Fetch `url` with a fresh browser fingerprint. Transport failures are `SearchError::Other`.
pub async fn browser_fetch(
    url: &str,
    options: BrowserFetchOptions<'_>,
    cancel: &CancellationToken,
) -> Result<LoadedHtmlPage, SearchError> {
    let mut headers: Vec<(String, String)> =
        build_browser_navigation_headers(options.randomize_headers);
    let mut set = |name: &str, value: &str| match headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        Some((_, v)) => *v = value.to_string(),
        None => headers.push((name.to_string(), value.to_string())),
    };
    if let Some(referer) = options.referer {
        set("Referer", referer);
        set("Sec-Fetch-Site", "same-origin");
    }
    for (k, v) in options.headers {
        set(k, v);
    }
    let mut request = client().request(options.method, url);
    for (k, v) in &headers {
        request = request.header(k.as_str(), v.as_str());
    }
    if let Some(body) = options.body {
        request = request.body(body);
    }
    let response = cancellable(cancel, request.send()).await??;
    let status = response.status().as_u16();
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = cancellable(cancel, response.bytes()).await??;
    Ok(LoadedHtmlPage {
        html: decode_body(&bytes, &content_type),
        status,
        url: final_url,
    })
}
