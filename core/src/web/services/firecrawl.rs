//! Firecrawl API client (omp `web/firecrawl.ts`): endpoint resolution honouring the
//! `FIRECRAWL_BASE_URL` / `FIRECRAWL_API_URL` self-hosting overrides, and the `/scrape` reader
//! backend used by fetch. The search provider builds `/search` on the same resolver.

use std::time::Duration;

use reqwest::Response;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::web::http::{cancellable, client, sleep};
use crate::web::search::types::{
    DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS, SearchError, SearchProviderError,
};
use crate::web::{WebCx, WebEnv};

const FIRECRAWL_DEFAULT_BASE_URL: &str = "https://api.firecrawl.dev/v2";
/// Cap on honoured `Retry-After` hints; longer hints fail fast to the next backend.
const RETRY_MAX_DELAY_MS: u64 = 2_000;

/// Firecrawl endpoint URL (`/search` or `/scrape`). A configured base keeps an explicit `/v1` or
/// `/v2` suffix and otherwise defaults to `/v2`.
pub fn resolve_firecrawl_url(endpoint: &str) -> Result<String, SearchError> {
    let configured =
        router::env_var("FIRECRAWL_BASE_URL").or_else(|| router::env_var("FIRECRAWL_API_URL"));
    let Some(configured) = configured.filter(|c| !c.trim().is_empty()) else {
        return Ok(format!("{FIRECRAWL_DEFAULT_BASE_URL}{endpoint}"));
    };
    let invalid =
        || SearchError::Other("Invalid Firecrawl base URL: expected an HTTP or HTTPS URL".into());
    let mut url = url::Url::parse(configured.trim()).map_err(|_| invalid())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(invalid());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SearchError::Other(
            "Invalid Firecrawl base URL: URL credentials are not allowed".into(),
        ));
    }
    url.set_query(None);
    url.set_fragment(None);
    let mut base = url.path().trim_end_matches('/').to_string();
    let lower = base.to_ascii_lowercase();
    if !(lower.ends_with("/v1") || lower.ends_with("/v2")) {
        base.push_str("/v2");
    }
    url.set_path(&format!("{base}{endpoint}"));
    Ok(url.to_string())
}

/// `FirecrawlApiError`: message plus optional HTTP status.
fn api_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchError::Provider(SearchProviderError::new("firecrawl", message, status))
}

pub async fn find_firecrawl_api_key(env: &WebEnv) -> Option<String> {
    env.credential("firecrawl").await
}

fn parse_firecrawl_error_response(status: u16, text: &str) -> SearchError {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return api_error(format!("Firecrawl API error ({status})"), Some(status));
    }
    let detail = serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|p| {
            p.get("error")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trimmed.to_string());
    api_error(
        format!("Firecrawl API error ({status}): {detail}"),
        Some(status),
    )
}

fn is_retryable_status(status: u16) -> bool {
    status >= 500 || status == 408 || status == 429
}

/// `Retry-After-Ms` / `Retry-After` (seconds or HTTP date) hint, milliseconds.
fn retry_hint_ms(headers: &HeaderMap) -> Option<u64> {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok())
        && ms >= 0.0
    {
        return Some(ms as u64);
    }
    let ra = get("retry-after")?;
    if let Ok(secs) = ra.parse::<f64>() {
        return (secs >= 0.0).then_some((secs * 1000.0) as u64);
    }
    let at = chrono::DateTime::parse_from_rfc2822(ra).ok()?;
    Some((at.timestamp_millis() - chrono::Utc::now().timestamp_millis()).max(0) as u64)
}

fn backoff_ms(attempt: u32) -> u64 {
    (500u64 << attempt).min(RETRY_MAX_DELAY_MS)
}

/// `fetchWithRetry` with `maxAttempts: 2`, `maxDelayMs: 2000`: one quick retry on 408/429/5xx or a
/// network error; a longer `Retry-After` hint returns the response as-is.
async fn post_with_retry(
    url: &str,
    api_key: &str,
    body: &Value,
    cx: &WebCx,
) -> Result<Response, SearchError> {
    const MAX_ATTEMPTS: u32 = 2;
    let mut attempt = 0;
    loop {
        let sent = cancellable(
            &cx.cancel,
            client()
                .post(url)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .bearer_auth(api_key)
                .json(body)
                .send(),
        )
        .await?;
        let response = match sent {
            Ok(r) => r,
            Err(e) => {
                if attempt + 1 >= MAX_ATTEMPTS {
                    return Err(e.into());
                }
                sleep(&cx.cancel, Duration::from_millis(backoff_ms(attempt))).await?;
                attempt += 1;
                continue;
            }
        };
        let status = response.status().as_u16();
        if !is_retryable_status(status) || attempt + 1 >= MAX_ATTEMPTS {
            return Ok(response);
        }
        let hint = retry_hint_ms(response.headers());
        if hint.is_some_and(|h| h > RETRY_MAX_DELAY_MS) {
            return Ok(response);
        }
        let delay = hint.unwrap_or(backoff_ms(attempt)).min(RETRY_MAX_DELAY_MS);
        drop(response);
        sleep(&cx.cancel, Duration::from_millis(delay)).await?;
        attempt += 1;
    }
}

/// Scrape one URL through Firecrawl and return its markdown, or `None` when the response carries no
/// markdown or the target answered with an error status. Firecrawl fetches the page itself, so it
/// also reaches JS-gated pages. `timeout` defaults to the web search hard timeout.
pub async fn scrape_with_firecrawl(
    url: &str,
    timeout: Option<Duration>,
    cx: &WebCx,
) -> Result<Option<String>, SearchError> {
    let api_key = find_firecrawl_api_key(&cx.env).await.ok_or_else(|| {
        api_error(
            "Firecrawl credentials not found. Set FIRECRAWL_API_KEY.",
            None,
        )
    })?;
    let endpoint = resolve_firecrawl_url("/scrape")?;
    let body = json!({ "url": url, "formats": ["markdown"] });
    let timeout = timeout.unwrap_or(Duration::from_secs(DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS));
    let request = async {
        let response = post_with_retry(&endpoint, &api_key, &body, cx).await?;
        let status = response.status();
        let text = cancellable(&cx.cancel, response.text()).await??;
        if !status.is_success() {
            return Err(parse_firecrawl_error_response(status.as_u16(), &text));
        }
        let payload: Value = serde_json::from_str(&text)?;
        if payload.get("success") == Some(&Value::Bool(false)) {
            let msg = payload
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Firecrawl scrape failed");
            return Err(api_error(msg, None));
        }
        let data = payload.get("data");
        let code = data
            .and_then(|d| d.get("metadata"))
            .and_then(|m| m.get("statusCode"))
            .and_then(Value::as_f64);
        if code.is_some_and(|c| c >= 400.0) {
            return Ok(None);
        }
        Ok(data
            .and_then(|d| d.get("markdown"))
            .and_then(Value::as_str)
            .map(str::to_string))
    };
    tokio::time::timeout(timeout, request)
        .await
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}
