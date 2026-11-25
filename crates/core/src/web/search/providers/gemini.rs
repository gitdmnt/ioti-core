//! Google Gemini web search (omp `providers/gemini.ts`): Google Search grounding through Cloud Code
//! Assist (`google-gemini-cli`, `google-antigravity` OAuth) or the Gemini Developer API
//! (`google-generative-ai` API key, including Cloudflare AI Gateway endpoints).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use futures::future::{BoxFuture, join_all};
use futures::{FutureExt, StreamExt};
use regex::Regex;
use router::Model;
use router::auth::CredentialSource;
use serde_json::{Value, json};

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{CLIENT, cancellable, sleep};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_query};
use crate::web::search::types::{
    SearchCitation, SearchError, SearchProviderError, SearchResponse, SearchSource, SearchUsage,
};

const MAX_RETRIES: u32 = 3;
const BASE_DELAY_MS: u64 = 1000;
const RATE_LIMIT_BUDGET_MS: u64 = 5 * 60 * 1000;
const USER_AGENT: &str = concat!("omp/", env!("CARGO_PKG_VERSION"));

pub struct Provider;

fn gemini_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("gemini", message, status).into()
}

struct DeveloperEndpoint {
    url: String,
    is_cloudflare_gateway: bool,
}

fn resolve_developer_endpoint(base_url: &str) -> Result<DeveloperEndpoint, SearchError> {
    let url = base_url.trim().trim_end_matches('/').to_string();
    let parsed = url::Url::parse(&url).map_err(|_| {
        gemini_error(
            format!("Gemini model base URL must be a valid absolute URL: {base_url}"),
            Some(400),
        )
    })?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(gemini_error(
            "Gemini model base URL must use HTTP or HTTPS",
            Some(400),
        ));
    }
    let is_cloudflare_gateway = parsed.host_str() == Some("gateway.ai.cloudflare.com");
    Ok(DeveloperEndpoint {
        url,
        is_cloudflare_gateway,
    })
}

/// Token of a Cloudflare login credential: structured JSON (`{"token": ...}`) or a plain token.
fn parse_cloudflare_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('{') {
        return Some(trimmed.to_string());
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let obj = parsed.as_object()?;
    for id in ["accountId", "gatewayId"] {
        if obj.get(id).is_some_and(|v| !v.is_string()) {
            return None;
        }
    }
    obj.get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

fn request_tools() -> Value {
    json!([{ "googleSearch": {} }])
}

fn generation_config(params: &SearchParams<'_>) -> Option<Value> {
    if params.max_output_tokens.is_none() && params.temperature.is_none() {
        return None;
    }
    let mut config = serde_json::Map::new();
    if let Some(m) = params.max_output_tokens {
        config.insert("maxOutputTokens".into(), json!(m));
    }
    if let Some(t) = params.temperature {
        config.insert("temperature".into(), json!(t));
    }
    Some(Value::Object(config))
}

#[derive(Default)]
struct GeminiSearchResult {
    answer: String,
    sources: Vec<SearchSource>,
    citations: Vec<SearchCitation>,
    search_queries: Vec<String>,
    model: String,
    usage: Option<SearchUsage>,
}

/// Parse the `alt=sse` stream: Cloud Code wraps each chunk in `{ response }`, the Developer API does not.
async fn parse_search_stream(
    response: reqwest::Response,
    fallback_model: &str,
) -> Result<GeminiSearchResult, SearchError> {
    let mut result = GeminiSearchResult {
        model: fallback_model.to_string(),
        ..Default::default()
    };
    let mut answer_parts: Vec<String> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        buffer.extend_from_slice(&chunk?);
        while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes[..pos]);
            let Some(json_str) = line.strip_prefix("data:") else {
                continue;
            };
            let json_str = json_str.trim();
            if json_str.is_empty() {
                continue;
            }
            let Ok(chunk) = serde_json::from_str::<Value>(json_str) else {
                continue;
            };
            let data = chunk.get("response").unwrap_or(&chunk);
            let candidate = data
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|c| c.first());

            if let Some(parts) = candidate
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        answer_parts.push(text.to_string());
                    }
                }
            }

            if let Some(meta) = candidate.and_then(|c| c.get("groundingMetadata")) {
                let chunks = meta.get("groundingChunks").and_then(Value::as_array);
                let web_of = |c: &Value| -> Option<(String, String)> {
                    let web = c.get("web")?;
                    let uri = web
                        .get("uri")
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty())?;
                    let title = web.get("title").and_then(Value::as_str).unwrap_or(uri);
                    Some((uri.to_string(), title.to_string()))
                };
                for (url, title) in chunks.into_iter().flatten().filter_map(web_of) {
                    if seen_urls.insert(url.clone()) {
                        result.sources.push(SearchSource {
                            title,
                            url,
                            ..Default::default()
                        });
                    }
                }
                if let (Some(supports), Some(chunks)) = (
                    meta.get("groundingSupports").and_then(Value::as_array),
                    chunks,
                ) {
                    for support in supports {
                        let cited_text = support
                            .get("segment")
                            .and_then(|s| s.get("text"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let indices = support
                            .get("groundingChunkIndices")
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        for idx in indices.iter().filter_map(Value::as_u64) {
                            if let Some((url, title)) = chunks.get(idx as usize).and_then(web_of) {
                                result.citations.push(SearchCitation {
                                    url,
                                    title,
                                    cited_text: cited_text.clone(),
                                });
                            }
                        }
                    }
                }
                for q in meta
                    .get("webSearchQueries")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !result.search_queries.iter().any(|s| s == q) {
                        result.search_queries.push(q.to_string());
                    }
                }
            }

            if let Some(usage) = data.get("usageMetadata").filter(|u| u.is_object()) {
                let n = |k: &str| Some(usage.get(k).and_then(Value::as_u64).unwrap_or(0));
                result.usage = Some(SearchUsage {
                    input_tokens: n("promptTokenCount"),
                    output_tokens: n("candidatesTokenCount"),
                    total_tokens: n("totalTokenCount"),
                    search_requests: None,
                });
            }
            if let Some(v) = data
                .get("modelVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                result.model = v.to_string();
            }
        }
    }
    result.answer = answer_parts.concat();
    Ok(result)
}

fn is_grounding_redirect_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.host_str() == Some("vertexaisearch.cloud.google.com")
            && u.path().contains("/grounding-api-redirect")
    })
}

/// Client without redirect following, for reading grounding redirect targets.
static NO_REDIRECT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
});

async fn resolve_grounding_redirect(proxy_url: String) -> String {
    let head = NO_REDIRECT.head(&proxy_url).send();
    let Ok(Ok(response)) = tokio::time::timeout(Duration::from_secs(5), head).await else {
        return proxy_url;
    };
    let Some(location) = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
    else {
        return proxy_url;
    };
    match url::Url::parse(&proxy_url).and_then(|base| base.join(location)) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u.to_string(),
        _ => proxy_url,
    }
}

/// Reject empty grounded replies and resolve Vertex grounding redirect URLs to their targets.
async fn finalize_result(
    mut result: GeminiSearchResult,
    cx: &WebCx,
) -> Result<GeminiSearchResult, SearchError> {
    if result.answer.is_empty() && result.sources.is_empty() {
        return Err(gemini_error(
            "Gemini API returned an empty grounded response",
            Some(502),
        ));
    }
    let mut redirect_urls: Vec<String> = Vec::new();
    for url in result
        .sources
        .iter()
        .map(|s| &s.url)
        .chain(result.citations.iter().map(|c| &c.url))
    {
        if is_grounding_redirect_url(url) && !redirect_urls.contains(url) {
            redirect_urls.push(url.clone());
        }
    }
    if redirect_urls.is_empty() {
        return Ok(result);
    }
    if cx.cancel.is_cancelled() {
        return Err(SearchError::Aborted);
    }
    let resolved = cancellable(
        &cx.cancel,
        join_all(
            redirect_urls
                .iter()
                .cloned()
                .map(resolve_grounding_redirect),
        ),
    )
    .await?;
    let map: HashMap<String, String> = redirect_urls.into_iter().zip(resolved).collect();
    for source in &mut result.sources {
        if let Some(u) = map.get(&source.url) {
            source.url = u.clone();
        }
    }
    for citation in &mut result.citations {
        if let Some(u) = map.get(&citation.url) {
            citation.url = u.clone();
        }
    }
    let mut seen = HashSet::new();
    result.sources.retain(|s| seen.insert(s.url.clone()));
    Ok(result)
}

static QUOTA_RESET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:reset after|resets?\s+in|"quotaResetDelay":\s*")\s*(?:(\d+)h)?(?:(\d+)m)?(\d+(?:\.\d+)?)(ms|s)\b"#).unwrap()
});
static PLEASE_RETRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Please retry in ([0-9.]+)(ms|s)").unwrap());
static RETRY_DELAY_FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)"retryDelay":\s*"([0-9.]+)(ms|s)""#).unwrap());

/// Server-suggested retry delay (pi-utils `extractRetryHint`): headers, then the longest body hint.
fn retry_hint_ms(headers: &reqwest::header::HeaderMap, body: &str) -> Option<u64> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(ms) = header("retry-after-ms").and_then(|v| v.trim().parse::<f64>().ok())
        && ms >= 0.0
    {
        return Some(ms as u64);
    }
    if let Some(v) = header("retry-after") {
        if let Ok(s) = v.trim().parse::<f64>() {
            return Some((s * 1000.0).max(0.0) as u64);
        }
        if let Ok(d) = chrono::DateTime::parse_from_rfc2822(v.trim()) {
            let delta = d.timestamp_millis() - chrono::Utc::now().timestamp_millis();
            return Some(delta.max(0) as u64);
        }
    }
    if let Some(s) = header("x-ratelimit-reset-after").and_then(|v| v.trim().parse::<f64>().ok())
        && s > 0.0
    {
        return Some((s * 1000.0) as u64);
    }
    let mut longest: Option<f64> = None;
    let mut consider = |ms: f64| {
        if ms > 0.0 && longest.is_none_or(|l| ms > l) {
            longest = Some(ms);
        }
    };
    if let Some(c) = QUOTA_RESET.captures(body) {
        let h: f64 = c.get(1).map_or(0.0, |m| m.as_str().parse().unwrap_or(0.0));
        let m: f64 = c.get(2).map_or(0.0, |m| m.as_str().parse().unwrap_or(0.0));
        if let Ok(s) = c[3].parse::<f64>() {
            let sub = if c[4].eq_ignore_ascii_case("ms") {
                s
            } else {
                s * 1000.0
            };
            consider((h * 60.0 + m) * 60_000.0 + sub);
        }
    }
    for re in [&*PLEASE_RETRY, &*RETRY_DELAY_FIELD] {
        if let Some(c) = re.captures(body)
            && let Ok(v) = c[1].parse::<f64>()
        {
            consider(if c[2].eq_ignore_ascii_case("ms") {
                v
            } else {
                v * 1000.0
            });
        }
    }
    longest.map(|ms| ms as u64)
}

enum Outcome {
    Ok(reqwest::Response),
    Failed(u16, String),
}

/// pi-utils `fetchWithRetry`: retries network errors and 5xx/408/429 with exponential backoff or
/// the server's hint; a hint beyond the rate-limit budget returns the failure immediately.
async fn post_with_retry(
    build: impl Fn() -> reqwest::RequestBuilder,
    cx: &WebCx,
) -> Result<Outcome, SearchError> {
    let max_attempts = MAX_RETRIES + 1;
    for attempt in 0.. {
        let default_delay = (BASE_DELAY_MS << attempt).min(RATE_LIMIT_BUDGET_MS);
        let response = match cancellable(&cx.cancel, build().send()).await? {
            Ok(r) => r,
            Err(e) => {
                if attempt + 1 >= max_attempts {
                    return Err(SearchError::Other(format!("Network error: {e}")));
                }
                sleep(&cx.cancel, Duration::from_millis(default_delay)).await?;
                continue;
            }
        };
        let status = response.status().as_u16();
        if response.status().is_success() {
            return Ok(Outcome::Ok(response));
        }
        let retryable = status >= 500 || status == 408 || status == 429;
        let headers = response.headers().clone();
        let body = cancellable(&cx.cancel, response.text())
            .await?
            .unwrap_or_default();
        if !retryable || attempt + 1 >= max_attempts {
            return Ok(Outcome::Failed(status, body));
        }
        let hint = retry_hint_ms(&headers, &body);
        if hint.is_some_and(|h| h > RATE_LIMIT_BUDGET_MS) {
            return Ok(Outcome::Failed(status, body));
        }
        let delay = hint.unwrap_or(default_delay).min(RATE_LIMIT_BUDGET_MS);
        sleep(&cx.cancel, Duration::from_millis(delay)).await?;
    }
    unreachable!()
}

fn random_base36(len: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    (0..len)
        .map(|_| DIGITS[(rand::random::<u32>() % 36) as usize] as char)
        .collect()
}

fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Cloud Code Assist `streamGenerateContent` with Google Search grounding.
async fn call_cloud_code_search(
    params: &SearchParams<'_>,
    model: &Model,
    query: &str,
) -> Result<GeminiSearchResult, SearchError> {
    let cx = params.cx;
    let p = model.provider.as_str();
    let missing = || {
        SearchError::Other(format!(
            "No Gemini OAuth credentials found for selected provider \"{p}\"."
        ))
    };
    let auth = cancellable(&cx.cancel, cx.env.auth.resolve(model))
        .await?
        .map_err(|_| missing())?;
    let (Some(token), Some(project_id)) = (
        auth.bearer.clone().filter(|t| !t.is_empty()),
        auth.project_id.clone().filter(|p| !p.is_empty()),
    ) else {
        return Err(missing());
    };
    let is_antigravity = p == "google-antigravity";
    let default_base = if is_antigravity {
        "https://daily-cloudcode-pa.googleapis.com"
    } else {
        "https://cloudcode-pa.googleapis.com"
    };
    let base = auth
        .base_url
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| model.base_url.clone());
    let endpoint = if base.is_empty() {
        default_base
    } else {
        base.trim_end_matches('/')
    };

    // ResolvedAuth carries the Gemini CLI / Antigravity client headers.
    let mut headers: BTreeMap<String, String> = model.headers.clone();
    headers.insert("Authorization".into(), format!("Bearer {token}"));
    headers.insert("Content-Type".into(), "application/json".into());
    if !is_antigravity {
        headers.insert("Accept".into(), "text/event-stream".into());
    }
    headers.extend(auth.headers.clone());

    let mut request = json!({
        "contents": [{ "role": "user", "parts": [{ "text": query }] }],
        "tools": request_tools(),
    });
    if !params.system_prompt.is_empty() {
        let mut instruction = json!({ "parts": [{ "text": params.system_prompt }] });
        if is_antigravity {
            instruction["role"] = json!("user");
        }
        request["systemInstruction"] = instruction;
    }
    if let Some(config) = generation_config(params) {
        request["generationConfig"] = config;
    }
    let mut body = json!({ "project": project_id, "model": model.id, "request": request });
    if is_antigravity {
        body["userAgent"] = json!("antigravity");
        body["requestId"] = json!(format!("agent-{}", uuid_v4()));
    } else {
        body["userAgent"] = json!(USER_AGENT);
        body["requestId"] = json!(format!(
            "omp-{}-{}",
            chrono::Utc::now().timestamp_millis(),
            random_base36(9)
        ));
    }

    let url = format!("{endpoint}/v1internal:streamGenerateContent?alt=sse");
    let run = async {
        let build = || {
            let mut req = CLIENT.post(&url);
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            req.json(&body)
        };
        match post_with_retry(build, cx).await? {
            Outcome::Ok(response) => parse_search_stream(response, &model.id).await,
            Outcome::Failed(status, raw) => {
                let error_text = raw.replace(&token, "[redacted]");
                if let Some(c) = classify_provider_http_error("gemini", status, &error_text) {
                    return Err(c.into());
                }
                Err(gemini_error(
                    format!("Gemini Cloud Code API error ({status}): {error_text}"),
                    Some(status),
                ))
            }
        }
    };
    let result = tokio::time::timeout(params.timeout, run)
        .await
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;
    finalize_result(result, cx).await
}

/// Gemini Developer API (`generativelanguage.googleapis.com` or a Cloudflare AI Gateway).
async fn call_developer_search(
    params: &SearchParams<'_>,
    model: &Model,
    query: &str,
) -> Result<GeminiSearchResult, SearchError> {
    let cx = params.cx;
    let endpoint = resolve_developer_endpoint(&model.base_url)?;
    let p = model.provider.as_str();
    let auth = cancellable(&cx.cancel, cx.env.auth.resolve(model))
        .await?
        .map_err(|_| {
            SearchError::Other(format!(
                "No Gemini credentials found for selected provider \"{p}\"."
            ))
        })?;
    let stored = auth
        .api_key
        .clone()
        .or_else(|| auth.bearer.clone())
        .unwrap_or_default();
    let api_key = if endpoint.is_cloudflare_gateway {
        parse_cloudflare_token(&stored)
    } else {
        Some(stored).filter(|k| !k.is_empty())
    };
    let Some(api_key) = api_key else {
        return Err(gemini_error(
            "Selected Gemini credential is empty",
            Some(401),
        ));
    };

    let mut headers: BTreeMap<String, String> = model.headers.clone();
    headers.extend(auth.headers.clone());
    if endpoint.is_cloudflare_gateway {
        headers.insert("cf-aig-authorization".into(), format!("Bearer {api_key}"));
    } else {
        headers.insert("x-goog-api-key".into(), api_key.clone());
    }
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("Accept".into(), "text/event-stream".into());

    let mut body = json!({
        "contents": [{ "role": "user", "parts": [{ "text": query }] }],
        "tools": request_tools(),
    });
    if !params.system_prompt.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": params.system_prompt }] });
    }
    if let Some(config) = generation_config(params) {
        body["generationConfig"] = config;
    }

    let url = format!(
        "{}/models/{}:streamGenerateContent?alt=sse",
        endpoint.url, model.id
    );
    let run = async {
        let build = || {
            let mut req = CLIENT.post(&url);
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            req.json(&body)
        };
        match post_with_retry(build, cx).await? {
            Outcome::Ok(response) => parse_search_stream(response, &model.id).await,
            Outcome::Failed(status, raw) => {
                let error_text = raw.replace(&api_key, "[redacted]");
                if let Some(c) = classify_provider_http_error("gemini", status, &error_text) {
                    return Err(c.into());
                }
                Err(gemini_error(
                    format!("Gemini Developer API error ({status}): {error_text}"),
                    Some(status),
                ))
            }
        }
    };
    let result = tokio::time::timeout(params.timeout, run)
        .await
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;
    finalize_result(result, cx).await
}

async fn search_gemini(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let Some(model) = params.model else {
        return Err(gemini_error(
            "Gemini search requires a Gemini model",
            Some(400),
        ));
    };
    // Google Search understands the classic operator set natively: normalize directive aliases to
    // canonical Google forms; leave directive-free queries byte-identical.
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(parsed, &GOOGLE_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let result = match model.api.as_str() {
        "google-gemini-cli" => call_cloud_code_search(params, model, &query).await?,
        "google-generative-ai" => call_developer_search(params, model, &query).await?,
        _ => {
            return Err(gemini_error(
                format!(
                    "Selected model {}/{} does not use a Gemini grounding transport",
                    model.provider, model.id
                ),
                Some(400),
            ));
        }
    };

    let mut sources = result.sources;
    if let Some(n) = params
        .num_search_results
        .or(params.limit)
        .filter(|n| *n > 0)
    {
        sources.truncate(n as usize);
    }
    Ok(SearchResponse {
        provider: "gemini".into(),
        answer: (!result.answer.is_empty()).then_some(result.answer),
        sources,
        citations: result.citations,
        search_queries: result.search_queries,
        usage: result.usage,
        model: Some(result.model),
        ..Default::default()
    })
}

fn has_source(cx: &WebCx, provider: &str, oauth_only: bool) -> bool {
    cx.env
        .auth
        .status()
        .iter()
        .any(|s| s.provider == provider && (!oauth_only || s.source == CredentialSource::Oauth))
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn label(&self) -> &'static str {
        "Gemini"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        let available = match model {
            Some(m) if m.api == "google-gemini-cli" => has_source(cx, &m.provider, true),
            Some(m) if m.api == "google-generative-ai" => has_source(cx, &m.provider, false),
            Some(_) => false,
            None => {
                has_source(cx, "google-antigravity", true)
                    || has_source(cx, "google-gemini-cli", true)
                    || has_source(cx, "google", false)
            }
        };
        async move { available }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_gemini(params).boxed()
    }
}
