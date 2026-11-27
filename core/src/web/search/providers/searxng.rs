//! SearXNG metasearch (omp `providers/searxng.ts`): calls an instance's JSON search API.
//!
//! Connection: `SEARXNG_ENDPOINT` / `SEARXNG_TOKEN` / `SEARXNG_BASIC_USERNAME` /
//! `SEARXNG_BASIC_PASSWORD`, else the `searxng.endpoint` / `searxng.token` /
//! `searxng.basicUsername` / `searxng.basicPassword` settings. Optional settings:
//! `searxng.categories`, `searxng.engines` (names or shortcuts, resolved via `/config`),
//! `searxng.language`, `searxng.safesearch` (0/1/2).
//!
//! Single-bang selectors (`!ddg foo`) pass through for the server to resolve; external bangs
//! (`!!g`) are stripped because SearXNG answers them with a redirect even for JSON requests.

use std::collections::HashMap;
use std::sync::LazyLock;

use base64::Engine;
use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_scraper_query};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds};

const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 20;

/// SearXNG `time_range` supports only day/month/year, so week maps to month.
fn recency_to_time_range(recency: Recency) -> &'static str {
    match recency {
        Recency::Day => "day",
        Recency::Week | Recency::Month => "month",
        Recency::Year => "year",
    }
}

#[derive(Default, Deserialize)]
struct SearxResult {
    title: Option<String>,
    url: Option<String>,
    content: Option<String>,
    snippet: Option<String>,
    #[serde(rename = "publishedDate")]
    published_date_camel: Option<String>,
    published_date: Option<String>,
}

#[derive(Default, Deserialize)]
struct SearxResponse {
    results: Option<Vec<SearxResult>>,
    suggestions: Option<Vec<String>>,
    unresponsive_engines: Option<Vec<(String, String)>>,
    answers: Option<Vec<Value>>,
}

enum Auth {
    Basic(String),
    Bearer(String),
}

/// Connection value: env fallback, then the omp setting.
fn find_setting(cx: &WebCx, env: &str, key: &str) -> Option<String> {
    router::env_var(env)
        .filter(|v| !v.is_empty())
        .or_else(|| cx.env.setting::<String>(key))
}

fn has_control_characters(value: &str) -> bool {
    value
        .chars()
        .any(|c| matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}'))
}

/// Basic auth (RFC 7617, UTF-8) takes precedence over a bearer token.
fn find_auth(cx: &WebCx) -> Result<Option<Auth>, SearchError> {
    let username = find_setting(cx, "SEARXNG_BASIC_USERNAME", "searxng.basicUsername");
    let password = find_setting(cx, "SEARXNG_BASIC_PASSWORD", "searxng.basicPassword");
    if username.is_some() || password.is_some() {
        let (Some(username), Some(password)) = (username, password) else {
            return Err(SearchError::Other("SearXNG Basic auth requires both searxng.basicUsername and searxng.basicPassword, or SEARXNG_BASIC_USERNAME and SEARXNG_BASIC_PASSWORD.".into()));
        };
        if username.contains(':') {
            return Err(SearchError::Other("SearXNG Basic auth username cannot contain ':' because RFC 7617 uses it as the separator.".into()));
        }
        if has_control_characters(&username) || has_control_characters(&password) {
            return Err(SearchError::Other(
                "SearXNG Basic auth credentials must not contain RFC 7617 control characters."
                    .into(),
            ));
        }
        return Ok(Some(Auth::Basic(
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}")),
        )));
    }
    Ok(find_setting(cx, "SEARXNG_TOKEN", "searxng.token").map(Auth::Bearer))
}

fn request(url: &str, auth: Option<&Auth>) -> reqwest::RequestBuilder {
    let builder = client().get(url).header("Accept", "application/json");
    match auth {
        Some(Auth::Basic(v)) => builder.header("Authorization", format!("Basic {v}")),
        Some(Auth::Bearer(v)) => builder.header("Authorization", format!("Bearer {v}")),
        None => builder,
    }
}

/// Per-endpoint name/shortcut → canonical engine name maps. Only successes are cached, so a
/// transient failure retries on the next search.
static ENGINE_NAME_MAPS: LazyLock<Mutex<HashMap<String, HashMap<String, String>>>> =
    LazyLock::new(Default::default);

#[derive(Deserialize)]
struct SearxConfig {
    engines: Option<Vec<SearxEngine>>,
}

#[derive(Deserialize)]
struct SearxEngine {
    name: Option<String>,
    shortcut: Option<String>,
}

async fn fetch_engine_name_map(
    base: &str,
    auth: Option<&Auth>,
    params: &SearchParams<'_>,
) -> Option<HashMap<String, String>> {
    let fetch = async {
        let response = request(&format!("{base}/config"), auth).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let config: SearxConfig = response.json().await.ok()?;
        let mut map = HashMap::new();
        for engine in config.engines.unwrap_or_default() {
            let Some(name) = engine.name.filter(|n| !n.is_empty()) else {
                continue;
            };
            map.insert(name.to_lowercase(), name.clone());
            if let Some(shortcut) = engine.shortcut.filter(|s| !s.is_empty()) {
                map.insert(shortcut.to_lowercase(), name);
            }
        }
        (!map.is_empty()).then_some(map)
    };
    tokio::time::timeout(params.timeout, cancellable(&params.cx.cancel, fetch))
        .await
        .ok()?
        .ok()?
}

/// Resolve configured engine entries (names or shortcuts like `ddg`) to the canonical names
/// `engines=` requires. Unknown entries pass through verbatim.
async fn resolve_engine_names(
    raw: &str,
    endpoint: &str,
    auth: Option<&Auth>,
    params: &SearchParams<'_>,
) -> Option<String> {
    let entries: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    if entries.is_empty() {
        return None;
    }
    let base = endpoint.trim_end_matches('/').to_string();
    let mut cache = ENGINE_NAME_MAPS.lock().await;
    if !cache.contains_key(&base)
        && let Some(map) = fetch_engine_name_map(&base, auth, params).await
    {
        cache.insert(base.clone(), map);
    }
    let Some(map) = cache.get(&base) else {
        return Some(entries.join(","));
    };
    Some(
        entries
            .iter()
            .map(|e| map.get(&e.to_lowercase()).map_or(*e, String::as_str))
            .collect::<Vec<_>>()
            .join(","),
    )
}

fn strip_external_bangs(query: &str) -> String {
    query
        .split(|c: char| c.is_whitespace())
        .filter(|part| !part.starts_with("!!"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn non_blank(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Display text from legacy string answers and structured answer plugins (legacy, translations,
/// weather).
fn extract_answer_text(answer: &Value) -> Option<String> {
    if let Some(s) = answer.as_str() {
        return non_blank(s);
    }
    let record = answer.as_object()?;
    if let Some(s) = record.get("answer").and_then(Value::as_str) {
        return non_blank(s);
    }
    if let Some(items) = record.get("translations").and_then(Value::as_array) {
        let translations: Vec<String> = items
            .iter()
            .filter_map(|i| i.as_object()?.get("text")?.as_str().and_then(non_blank))
            .take(3)
            .collect();
        if !translations.is_empty() {
            return Some(translations.join("\n"));
        }
    }
    if let Some(current) = record.get("current").and_then(Value::as_object) {
        if let Some(summary) = current
            .get("summary")
            .and_then(Value::as_str)
            .and_then(non_blank)
        {
            return Some(summary);
        }
        let location = current
            .get("location")
            .and_then(Value::as_object)
            .and_then(|l| l.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let temperature = current
            .get("temperature")
            .and_then(Value::as_object)
            .and_then(|t| {
                let val = match t.get("val")? {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => return None,
                };
                let unit = t.get("unit").and_then(Value::as_str).unwrap_or("");
                Some(format!("{val}{unit}"))
            });
        let condition = current
            .get("condition")
            .and_then(Value::as_str)
            .map(str::to_string);
        let parts: Vec<String> = [location, temperature, condition]
            .into_iter()
            .flatten()
            .filter(|p| !p.trim().is_empty())
            .collect();
        if !parts.is_empty() {
            return Some(parts.join(": "));
        }
    }
    None
}

fn format_answers(answers: &[Value]) -> Option<String> {
    let texts: Vec<String> = answers
        .iter()
        .filter_map(extract_answer_text)
        .take(3)
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

async fn search_searxng(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let cx = params.cx;
    let requested = params.num_search_results.or(params.limit);
    let num_results = clamp_num_results(requested, DEFAULT_NUM_RESULTS, MAX_NUM_RESULTS) as usize;
    let endpoint = find_setting(cx, "SEARXNG_ENDPOINT", "searxng.endpoint").ok_or_else(|| {
        SearchError::Other("SearXNG endpoint not configured. Set searxng.endpoint in settings or SEARXNG_ENDPOINT in environment.".into())
    })?;
    let auth = find_auth(cx)?;
    let categories = cx.env.setting::<String>("searxng.categories");
    let mut language = cx.env.setting::<String>("searxng.language");
    let safesearch = match cx.env.setting::<f64>("searxng.safesearch") {
        None => None,
        Some(v) if v == 0.0 || v == 1.0 || v == 2.0 => Some(v as u8),
        Some(_) => {
            return Err(SearchError::Other(
                "searxng.safesearch must be 0 (off), 1 (moderate), or 2 (strict).".into(),
            ));
        }
    };
    let configured_engines = cx
        .env
        .setting::<String>("searxng.engines")
        .filter(|e| !e.is_empty());

    // `q` is forwarded to downstream engines: canonicalize operators and demote scraper-hostile
    // ones. `lang:` overrides the configured language.
    let query = format_scraper_query(params.query, params.parsed, &GOOGLE_QUERY_SYNTAX);
    if let Some(lang) = &params.parsed.lang {
        language = Some(lang.clone());
    }
    let engines = match configured_engines {
        Some(raw) => resolve_engine_names(&raw, &endpoint, auth.as_ref(), params).await,
        None => None,
    };

    let base = endpoint.trim_end_matches('/');
    let mut url = url::Url::parse(&format!("{base}/search"))
        .map_err(|e| SearchError::Other(format!("Invalid URL: {e}")))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("q", &strip_external_bangs(&query));
        q.append_pair("format", "json");
        if requested.is_some_and(|n| n != 0) {
            q.append_pair("pageno", "1");
        }
        if let Some(r) = params.recency {
            q.append_pair("time_range", recency_to_time_range(r));
        }
        if let Some(c) = categories.as_deref().filter(|c| !c.is_empty()) {
            q.append_pair("categories", c);
        }
        if let Some(e) = engines.as_deref().filter(|e| !e.is_empty()) {
            q.append_pair("engines", e);
        }
        if let Some(s) = safesearch {
            q.append_pair("safesearch", &s.to_string());
        }
        if let Some(l) = language.as_deref().filter(|l| !l.is_empty()) {
            q.append_pair("language", l);
        }
    }

    let response = cancellable(&cx.cancel, request(url.as_str(), auth.as_ref()).send()).await??;
    let status = response.status();
    if !status.is_success() {
        let status = status.as_u16();
        let error_text = cancellable(&cx.cancel, response.text()).await??;
        return Err(classify_provider_http_error("searxng", status, &error_text)
            .unwrap_or_else(|| {
                SearchProviderError::new(
                    "searxng",
                    format!("SearXNG API error ({status}): {error_text}"),
                    Some(status),
                )
            })
            .into());
    }
    let body: SearxResponse = cancellable(&cx.cancel, response.json()).await??;

    let sources: Vec<SearchSource> = body
        .results
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| {
            let url = r.url.filter(|u| !u.is_empty())?;
            let published_date = r.published_date_camel.or(r.published_date);
            Some(SearchSource {
                title: r.title.unwrap_or_else(|| url.clone()),
                snippet: r.content.or(r.snippet).and_then(|s| non_blank(&s)),
                age_seconds: published_date.as_deref().and_then(date_to_age_seconds),
                published_date,
                url,
                author: None,
            })
        })
        .take(num_results)
        .collect();
    if sources.is_empty()
        && let Some(failed) = body.unresponsive_engines.filter(|u| !u.is_empty())
    {
        let upstream = failed
            .iter()
            .map(|(engine, reason)| format!("{engine}: {reason}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(SearchProviderError::new(
            "searxng",
            format!("SearXNG returned no usable results; upstream engines failed: {upstream}"),
            Some(503),
        )
        .into());
    }
    Ok(SearchResponse {
        provider: "searxng".into(),
        answer: format_answers(body.answers.as_deref().unwrap_or_default()),
        sources,
        related_questions: body.suggestions.unwrap_or_default(),
        ..Default::default()
    })
}

/// SearXNG instance search.
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "searxng"
    }
    fn label(&self) -> &'static str {
        "SearXNG"
    }
    fn is_available<'a>(&'a self, cx: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { find_setting(cx, "SEARXNG_ENDPOINT", "searxng.endpoint").is_some() }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            tokio::time::timeout(params.timeout, search_searxng(params))
                .await
                .unwrap_or_else(|_| Err(SearchError::Other("The operation timed out.".into())))
        }
        .boxed()
    }
}
