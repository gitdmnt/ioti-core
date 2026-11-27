//! Shared HTTP plumbing for web search and fetch: page loading with user-agent rotation and bot-wall
//! detection, capped body reads, charset decoding, and the `RenderResult` helpers every scraper uses.
//! Ported from omp `web/response-body.ts` and `web/scrapers/types.ts`.

use std::sync::LazyLock;
use std::time::Duration;

use futures::StreamExt;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Response};
use scraper::{Html, Selector};
use tokio_util::sync::CancellationToken;

/// The caller cancelled (the user's Esc / thread cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aborted;

impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Operation aborted")
    }
}

impl std::error::Error for Aborted {}

/// Network read bound for a fetched body; the only size limit on rendered URL content.
pub const MAX_BYTES: usize = 50 * 1024 * 1024;

/// Shared client: follows redirects, no default user agent (callers and `load_page` set one).
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .expect("reqwest client")
});

/// The client of every web request: the shared one, or inside `guard::public_only` one that reaches public
/// addresses only.
pub fn client() -> &'static reqwest::Client {
    if super::guard::active() {
        &super::guard::CLIENT
    } else {
        &CLIENT
    }
}

/// Runs `fut`, returning `Err(Aborted)` as soon as `cancel` fires.
pub async fn cancellable<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = T>,
) -> Result<T, Aborted> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Aborted),
        v = fut => Ok(v),
    }
}

/// Sleeps `d` unless cancelled first.
pub async fn sleep(cancel: &CancellationToken, d: Duration) -> Result<(), Aborted> {
    cancellable(cancel, tokio::time::sleep(d)).await
}

// =============================================================================
// Body decoding (response-body.ts)
// =============================================================================

static CHARSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)charset\s*=\s*"?([\w-]+)"?"#).unwrap());
static META_CHARSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+charset\s*=\s*["']?([\w-]+)"#).unwrap());
static HTML_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)html").unwrap());

/// Decode a response body honoring the declared charset (Content-Type header, then, for HTML or
/// untyped bodies, a cheap `<meta charset>` sniff), falling back to UTF-8. A leading BOM is dropped.
pub fn decode_body(bytes: &[u8], content_type_header: &str) -> String {
    let mut label = CHARSET_RE
        .captures(content_type_header)
        .map(|c| c[1].to_string());
    // A JSON or text payload may quote a `<meta charset>` tag as data; only an HTML document's
    // own markup declares its encoding that way.
    if label.is_none()
        && (content_type_header.trim().is_empty() || HTML_RE.is_match(content_type_header))
    {
        // Every decodable charset is ASCII-compatible in the prefix, so a latin1 view suffices.
        let head: String = bytes[..bytes.len().min(2048)]
            .iter()
            .map(|&b| b as char)
            .collect();
        label = META_CHARSET_RE.captures(&head).map(|c| c[1].to_string());
    }
    if let Some(label) = label
        && !label.eq_ignore_ascii_case("utf-8")
        && !label.eq_ignore_ascii_case("utf8")
        && let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes())
    {
        let (text, _, _) = enc.decode(bytes);
        return text.into_owned();
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// A body read up to a cap.
pub struct CappedBody {
    pub bytes: Vec<u8>,
    /// The body was cut mid-stream at the cap.
    pub truncated: bool,
}

/// Read a response body up to `max_bytes`, stopping once the cap is crossed.
pub async fn read_body_capped(
    response: Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Result<CappedBody, reqwest::Error>, Aborted> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    loop {
        let chunk = match cancellable(cancel, stream.next()).await? {
            None => break,
            Some(Err(e)) => return Ok(Err(e)),
            Some(Ok(c)) => c,
        };
        let accepted = chunk.len().min(max_bytes - bytes.len());
        bytes.extend_from_slice(&chunk[..accepted]);
        if accepted < chunk.len() {
            return Ok(Ok(CappedBody {
                bytes,
                truncated: true,
            }));
        }
    }
    Ok(Ok(CappedBody {
        bytes,
        truncated: false,
    }))
}

// =============================================================================
// RenderResult (scrapers/types.ts)
// =============================================================================

/// One rendered URL.
#[derive(Clone, Debug, Default)]
pub struct RenderResult {
    pub url: String,
    pub final_url: String,
    pub content_type: String,
    pub method: String,
    pub content: String,
    pub fetched_at: String,
    /// The response body was cut mid-stream at `MAX_BYTES`.
    pub truncated: bool,
    pub notes: Vec<String>,
}

/// Collapse blank-line runs and trim. Never shortens content.
pub fn finalize_output(content: &str) -> String {
    static BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    BLANKS.replace_all(content, "\n\n").trim().to_string()
}

/// Options for `build_result`; `url`, `method`, `fetched_at` are required.
#[derive(Default)]
pub struct ResultOpts<'a> {
    pub url: &'a str,
    pub final_url: Option<&'a str>,
    pub method: &'a str,
    pub fetched_at: &'a str,
    pub notes: Vec<String>,
    pub content_type: Option<&'a str>,
    /// Pass the source `LoadPageResult::truncated` when the markdown embeds a fetched body verbatim.
    pub truncated: bool,
}

/// Build a `RenderResult` from markdown content (runs `finalize_output`).
pub fn build_result(md: &str, opts: ResultOpts<'_>) -> RenderResult {
    RenderResult {
        url: opts.url.to_string(),
        final_url: opts.final_url.unwrap_or(opts.url).to_string(),
        content_type: opts.content_type.unwrap_or("text/markdown").to_string(),
        method: opts.method.to_string(),
        content: finalize_output(md),
        fetched_at: opts.fetched_at.to_string(),
        truncated: opts.truncated,
        notes: opts.notes,
    }
}

/// Current time as an ISO-8601 UTC string (JS `new Date().toISOString()`).
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `YYYY-MM-DD` of an ISO string / RFC 2822 date / unix-ms number; empty on invalid input.
pub fn format_iso_date(value: &str) -> String {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}").unwrap());
    if let Some(m) = PREFIX.find(value) {
        return m.as_str().to_string();
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc2822(value) {
        return d.format("%Y-%m-%d").to_string();
    }
    if let Ok(ms) = value.trim().parse::<i64>() {
        return format_iso_date_ms(ms);
    }
    String::new()
}

/// `YYYY-MM-DD` of a unix-ms timestamp; empty when out of range.
pub fn format_iso_date_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Decode common HTML entities (the fixed set omp's scrapers decode).
pub fn decode_html_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&#x2F;", "/")
        .replace("&nbsp;", " ")
}

/// Format seconds as `H:MM:SS` or `M:SS`.
pub fn format_media_duration(total_seconds: f64) -> String {
    let total = total_seconds.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Compact number: 1234 → "1.2K", 1_500_000 → "1.5M" (omp `formatNumber`).
pub fn format_number(n: f64) -> String {
    let abs = n.abs();
    let (v, suffix) = if abs >= 1e9 {
        (n / 1e9, "B")
    } else if abs >= 1e6 {
        (n / 1e6, "M")
    } else if abs >= 1e3 {
        (n / 1e3, "K")
    } else {
        return format!("{}", n.round() as i64);
    };
    let s = format!("{v:.1}");
    format!("{}{suffix}", s.strip_suffix(".0").unwrap_or(&s))
}

/// Localized text from a string or a `{locale: text}` object, preferring `default_locale`, en-US, en.
pub fn localized_text(value: &serde_json::Value, default_locale: Option<&str>) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(map) => {
            let get = |k: &str| map.get(k).and_then(|v| v.as_str()).map(str::to_string);
            default_locale
                .and_then(get)
                .or_else(|| get("en-US"))
                .or_else(|| get("en_US"))
                .or_else(|| get("en"))
                .or_else(|| map.values().find_map(|v| v.as_str().map(str::to_string)))
        }
        _ => None,
    }
}

/// Whether content starts like an HTML document.
pub fn looks_like_html(content: &str) -> bool {
    let head: String = content
        .trim_start()
        .chars()
        .take(16)
        .collect::<String>()
        .to_lowercase();
    head.starts_with("<!doctype")
        || head.starts_with("<html")
        || head.starts_with("<head")
        || head.starts_with("<body")
}

/// Plain HTML → markdown (omp's Turndown+GFM path), `<script>`/`<style>` stripped first.
pub fn html_to_basic_markdown(html: &str) -> String {
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<script[\s\S]*?</script>").unwrap());
    static STYLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<style[\s\S]*?</style>").unwrap());
    let cleaned = SCRIPT.replace_all(html, "");
    let cleaned = STYLE.replace_all(&cleaned, "");
    html_to_markdown_rs::convert(&cleaned, None)
        .map(|r| r.content.unwrap_or_default())
        .unwrap_or_default()
        .trim()
        .to_string()
}

// =============================================================================
// loadPage
// =============================================================================

const USER_AGENTS: [&str; 3] = [
    "curl/8.0",
    "Mozilla/5.0 (compatible; TextBot/1.0)",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
];

/// Statuses sites answer a refused user agent with (999 is LinkedIn's).
const BLOCKED_STATUSES: [u16; 4] = [403, 429, 503, 999];
/// A challenge interstitial carries no content; a larger page is no wall.
const CHALLENGE_PAGE_MAX_CHARS: usize = 64 * 1024;
const RETRY_AFTER_MAX_MS: u64 = 10_000;

#[derive(Clone, Debug)]
pub struct LoadPageOptions {
    /// Seconds.
    pub timeout: f64,
    pub headers: Vec<(String, String)>,
    pub method: Method,
    pub body: Option<String>,
    pub max_bytes: usize,
    /// Skip reading the body for this (lowercased, param-free) content type; the caller re-fetches it as binary.
    pub skip_body_for_content_type: Option<fn(&str) -> bool>,
}

impl Default for LoadPageOptions {
    fn default() -> Self {
        Self {
            timeout: 20.0,
            headers: Vec::new(),
            method: Method::GET,
            body: None,
            max_bytes: MAX_BYTES,
            skip_body_for_content_type: None,
        }
    }
}

impl LoadPageOptions {
    pub fn timeout(timeout: f64) -> Self {
        Self {
            timeout,
            ..Self::default()
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct LoadPageResult {
    pub content: String,
    /// Lowercased mime without parameters.
    pub content_type: String,
    pub final_url: String,
    pub ok: bool,
    pub status: Option<u16>,
    /// The body was cut mid-stream at `max_bytes`.
    pub truncated: bool,
    /// Last transport error when `ok` is false.
    pub error: Option<String>,
    /// The body read was skipped via `skip_body_for_content_type`.
    pub body_skipped: bool,
    /// Bot protection that answered with its challenge or block page; such a result is never `ok`.
    pub blocked_by: Option<String>,
}

fn parse_retry_after_ms(value: Option<&str>) -> u64 {
    let Some(value) = value else { return 1_000 };
    if let Ok(seconds) = value.trim().parse::<f64>() {
        return ((seconds.max(0.0) * 1000.0) as u64).min(RETRY_AFTER_MAX_MS);
    }
    if let Ok(date) = chrono::DateTime::parse_from_rfc2822(value) {
        let ms = (date.timestamp_millis() - chrono::Utc::now().timestamp_millis()).max(0) as u64;
        return ms.min(RETRY_AFTER_MAX_MS);
    }
    1_000
}

/// True when a page small enough to be an interstitial holds an `<input name="js_challenge">`
/// outside `<template>` (html5ever keeps template contents out of the document tree).
fn has_challenge_form(html: &str) -> bool {
    static INPUT: LazyLock<Selector> = LazyLock::new(|| Selector::parse("input[name]").unwrap());
    if html.len() > CHALLENGE_PAGE_MAX_CHARS || !html.contains("js_challenge") {
        return false;
    }
    let doc = Html::parse_document(html);
    doc.select(&INPUT)
        .any(|i| i.value().attr("name") == Some("js_challenge"))
}

/// Names the bot protection whose challenge or block page an HTML response is.
fn bot_wall_of(
    status: u16,
    headers: &HeaderMap,
    content_type: &str,
    content: &str,
) -> Option<&'static str> {
    if !content_type.contains("html") {
        return None;
    }
    if headers.get("cf-mitigated").and_then(|v| v.to_str().ok()) == Some("challenge") {
        return Some("Cloudflare");
    }
    if has_challenge_form(content) {
        return Some("JavaScript challenge");
    }
    if (200..300).contains(&status) {
        return None;
    }
    if content.contains("_cf_chl_opt") {
        return Some("Cloudflare");
    }
    if content.contains("captcha-delivery.com") {
        return Some("DataDome");
    }
    if content.contains("px-captcha") {
        return Some("PerimeterX");
    }
    if content.contains("blocked by network security") {
        return Some("network security block");
    }
    None
}

/// Lowercased mime of a Content-Type header, parameters dropped.
pub fn mime_of(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// Fetch a page with timeout, size limit, user-agent rotation on refusals, one 429 retry and
/// bot-wall detection. Errors only on cancellation; transport failures come back as `ok: false`, as does a
/// URL the guard refuses (`guard::check_str`, inside `guard::public_only`).
pub async fn load_page(
    url: &str,
    opts: &LoadPageOptions,
    cancel: &CancellationToken,
) -> Result<LoadPageResult, Aborted> {
    if super::guard::active()
        && let Err(e) = super::guard::check_str(url)
    {
        return Ok(LoadPageResult {
            final_url: url.to_string(),
            error: Some(e.to_string()),
            ..Default::default()
        });
    }
    let mut last_error: Option<String> = None;
    let mut last_blocked: Option<LoadPageResult> = None;
    let mut retried_429 = false;
    let rotates = !opts
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
    let mut attempt = 0usize;
    while attempt < USER_AGENTS.len() {
        if cancel.is_cancelled() {
            return Err(Aborted);
        }
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static(USER_AGENTS[attempt]));
        headers.insert(
            "accept",
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        );
        headers.insert(
            "accept-language",
            HeaderValue::from_static("en-US,en;q=0.5"),
        );
        // Cloudflare Markdown-for-Agents returns corrupted bytes when compression is negotiated.
        headers.insert("accept-encoding", HeaderValue::from_static("identity"));
        for (k, v) in &opts.headers {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, value);
            }
        }
        let mut req = client()
            .request(opts.method.clone(), url)
            .headers(headers)
            .timeout(Duration::from_secs_f64(opts.timeout.max(0.001)));
        if let Some(body) = &opts.body {
            req = req.body(body.clone());
        }
        let last_agent = !rotates || attempt == USER_AGENTS.len() - 1;
        let response = match cancellable(cancel, req.send()).await? {
            Ok(r) => r,
            Err(e) => {
                last_error = Some(e.to_string());
                if attempt == USER_AGENTS.len() - 1 {
                    return Ok(last_blocked.unwrap_or(LoadPageResult {
                        final_url: url.to_string(),
                        error: last_error,
                        ..Default::default()
                    }));
                }
                attempt += 1;
                continue;
            }
        };
        let status = response.status().as_u16();
        let resp_ok = response.status().is_success();
        let raw_content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let content_type = mime_of(&raw_content_type);
        let final_url = response.url().to_string();
        let resp_headers = response.headers().clone();

        if !last_agent && BLOCKED_STATUSES.contains(&status) {
            let header_wall = if last_blocked.is_some() {
                None
            } else {
                bot_wall_of(status, &resp_headers, &content_type, "")
            };
            if let Some(wall) = header_wall {
                last_blocked = Some(LoadPageResult {
                    content_type: content_type.clone(),
                    final_url: final_url.clone(),
                    status: Some(status),
                    blocked_by: Some(wall.to_string()),
                    ..Default::default()
                });
            }
            attempt += 1;
            continue;
        }

        if status == 429 && !retried_429 {
            retried_429 = true;
            let delay = parse_retry_after_ms(
                resp_headers
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            );
            drop(response);
            sleep(cancel, Duration::from_millis(delay)).await?;
            continue; // same user agent
        }

        if resp_ok
            && opts
                .skip_body_for_content_type
                .is_some_and(|f| f(&content_type))
        {
            return Ok(LoadPageResult {
                content_type,
                final_url,
                ok: true,
                status: Some(status),
                body_skipped: true,
                ..Default::default()
            });
        }

        let body = match read_body_capped(response, opts.max_bytes, cancel).await? {
            Ok(b) => b,
            Err(e) => {
                last_error = Some(e.to_string());
                if attempt == USER_AGENTS.len() - 1 {
                    return Ok(last_blocked.unwrap_or(LoadPageResult {
                        final_url: url.to_string(),
                        error: last_error,
                        ..Default::default()
                    }));
                }
                attempt += 1;
                continue;
            }
        };
        let content = decode_body(&body.bytes, &raw_content_type);
        let blocked_by = bot_wall_of(status, &resp_headers, &content_type, &content);
        let result = LoadPageResult {
            content,
            content_type,
            final_url,
            ok: resp_ok && blocked_by.is_none(),
            status: Some(status),
            truncated: body.truncated,
            error: None,
            body_skipped: false,
            blocked_by: blocked_by.map(str::to_string),
        };
        if blocked_by.is_some() && !last_agent {
            // A 2xx challenge outranks a refusal's wall: remote readers can still get past it.
            if last_blocked.is_none() || resp_ok {
                last_blocked = Some(result);
            }
            attempt += 1;
            continue;
        }
        if !resp_ok
            && let Some(saved) = &last_blocked
            && (blocked_by.is_none() || saved.status.unwrap_or(0) < 300)
        {
            if !last_agent {
                attempt += 1;
                continue;
            }
            return Ok(last_blocked.unwrap());
        }
        return Ok(result);
    }
    Ok(LoadPageResult {
        final_url: url.to_string(),
        error: last_error,
        ..Default::default()
    })
}

/// `serde_json::from_str` that yields `None` on invalid JSON (omp `tryParseJson`).
pub fn try_parse_json<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_str(text).ok()
}
