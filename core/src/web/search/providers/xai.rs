//! xAI web and X search (omp `providers/xai.ts`): the Responses API with the hosted `web_search`
//! and `x_search` tools. `request_xai_responses` is shared with the X reader (`scrapers/twitter.rs`).

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use router::auth::CredentialSource;
use serde_json::{Value, json};

use super::utils::classify_provider_http_error;
use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    Recency, SearchCitation, SearchError, SearchProviderError, SearchResponse, SearchSource,
    SearchUsage,
};
use crate::web::search::utils::clamp_num_results;
use crate::web::services::x::{is_x_host, x_handle};

/// Reasoning effort for xAI search and X reads: both are latency-sensitive, so stay low
/// regardless of the selected model's configured thinking level.
pub const XAI_SEARCH_REASONING_EFFORT: &str = "low";
/// Hosted search turns per request: one tool round plus a follow-up when a call misfires.
pub const XAI_SEARCH_MAX_TURNS: u32 = 2;
/// Bundled xAI API endpoint for the `xai` and `xai-oauth` providers.
pub const XAI_DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 30;
/// Messages at least this long are treated as substantive content, not relay narration.
const SUBSTANTIVE_MIN_CHARS: usize = 300;

/// Query syntax re-emitted for the Grok search agent. `site:`/`-site:` are stripped because hosts
/// map natively onto the web_search domain filters and the web_search/x_search tool split;
/// `before:`/`after:` stay in the query text as hints for web_search, which has no date parameters.
const XAI_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: true,
    site: false,
    in_url: true,
    in_title: true,
    in_text: false,
    filetype: true,
    date_range: true,
};

/// xAI web_search accepts at most 5 allowed or excluded domains per request.
const MAX_DOMAIN_FILTERS: usize = 5;
/// Most handles `x_search` accepts per allow or exclude list.
const MAX_X_HANDLES: usize = 20;

/// X's author operator: `from:jack`, `from:@jack`.
static FROM_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^from:@?([A-Za-z0-9_]{1,15})$").unwrap());
static MARKDOWN_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").unwrap());

pub struct Provider;

/// Bare hosts of `site:` values, deduped, capped at 5; paths are enforced by the central filter.
fn domain_filter_list(sites: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for site in sites {
        let host = site.split('/').next().unwrap_or(site).to_string();
        if !hosts.contains(&host) {
            hosts.push(host);
        }
        if hosts.len() == MAX_DOMAIN_FILTERS {
            break;
        }
    }
    hosts
}

/// Whether a `site:` value (`x.com/jack`) is on an X host; web_search barely indexes X posts.
fn is_x_site(site: &str) -> bool {
    is_x_host(site.split('/').next().unwrap_or(site))
}

/// Account handle an X `site:` value scopes to (`x.com/jack/status/1` → `jack`).
fn x_site_handle(site: &str) -> Option<&str> {
    let mut parts = site.split('/');
    let host = parts.next().unwrap_or("");
    if is_x_host(host) {
        x_handle(parts.next())
    } else {
        None
    }
}

fn push_unique(list: &mut Vec<String>, v: &str) {
    if !list.iter().any(|x| x == v) {
        list.push(v.to_string());
    }
}

/// Author filters a query states: `from:` terms and account-scoped `site:x.com/<handle>` values
/// allow handles, their negations exclude them. `x_search` rejects both lists together, so an
/// allow list drops the excludes.
fn x_handle_filter(parsed: &StructuredQuery) -> (Vec<String>, Vec<String>) {
    let mut allowed = Vec::new();
    let mut excluded = Vec::new();
    for term in &parsed.terms {
        if term.phrase {
            continue;
        }
        if let Some(c) = FROM_PATTERN.captures(&term.text) {
            let list = if term.negated {
                &mut excluded
            } else {
                &mut allowed
            };
            push_unique(list, &c[1]);
        }
    }
    for site in &parsed.sites {
        if let Some(h) = x_site_handle(site) {
            push_unique(&mut allowed, h);
        }
    }
    for site in &parsed.excluded_sites {
        if let Some(h) = x_site_handle(site) {
            push_unique(&mut excluded, h);
        }
    }
    let excluded = if allowed.is_empty() {
        excluded.into_iter().take(MAX_X_HANDLES).collect()
    } else {
        Vec::new()
    };
    allowed.truncate(MAX_X_HANDLES);
    (allowed, excluded)
}

/// UTC start date (`YYYY-MM-DD`) of a `recency` window ending now.
fn recency_start(recency: Recency) -> String {
    let now = chrono::Utc::now();
    let start = match recency {
        Recency::Day => now - chrono::Duration::days(1),
        Recency::Week => now - chrono::Duration::days(7),
        Recency::Month => now
            .checked_sub_months(chrono::Months::new(1))
            .unwrap_or(now),
        Recency::Year => now
            .checked_sub_months(chrono::Months::new(12))
            .unwrap_or(now),
    };
    start.format("%Y-%m-%d").to_string()
}

/// Hosted tools for one query: `web_search` plus `x_search`, letting Grok pick per query.
/// X-only queries drop web_search; `site:` without X hosts, or `-site:x.com`, drops x_search.
/// `x_search` takes author handles natively, and `after:`/`before:` (else `recency`) as its range.
fn search_tools(parsed: &StructuredQuery, recency: Option<Recency>) -> Vec<Value> {
    let (allowed, excluded) = x_handle_filter(parsed);
    let web_sites: Vec<String> = parsed
        .sites
        .iter()
        .filter(|s| !is_x_site(s))
        .cloned()
        .collect();
    let unscoped = parsed.sites.is_empty();
    let mut tools = Vec::new();
    if !web_sites.is_empty() || (unscoped && allowed.is_empty()) {
        let mut web_search = json!({ "type": "web_search" });
        // allowed_domains and excluded_domains are mutually exclusive per request; prefer the
        // allow list, the central filter enforces exclusions.
        if !web_sites.is_empty() {
            web_search["filters"] = json!({ "allowed_domains": domain_filter_list(&web_sites) });
        } else if !parsed.excluded_sites.is_empty() {
            web_search["filters"] =
                json!({ "excluded_domains": domain_filter_list(&parsed.excluded_sites) });
        }
        tools.push(web_search);
    }
    let x_excluded = parsed
        .excluded_sites
        .iter()
        .any(|s| is_x_site(s) && x_site_handle(s).is_none());
    if web_sites.len() < parsed.sites.len() || !allowed.is_empty() || (unscoped && !x_excluded) {
        let mut x_search = json!({ "type": "x_search" });
        if !allowed.is_empty() {
            x_search["allowed_x_handles"] = json!(allowed);
        } else if !excluded.is_empty() {
            x_search["excluded_x_handles"] = json!(excluded);
        }
        // Explicit before:/after: bounds take precedence over recency.
        if let Some(after) = &parsed.after {
            x_search["from_date"] = json!(after);
        } else if let Some(r) = recency
            && parsed.before.is_none()
        {
            x_search["from_date"] = json!(recency_start(r));
        }
        if let Some(before) = &parsed.before {
            x_search["to_date"] = json!(before);
        }
        tools.push(x_search);
    }
    tools
}

fn build_request_body(params: &SearchParams<'_>, model: &Model) -> Value {
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(parsed, &XAI_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let mut body = json!({
        "model": model.id,
        "input": [
            { "role": "system", "content": params.system_prompt },
            { "role": "user", "content": query },
        ],
        "tools": search_tools(parsed, params.recency),
        // Under the default `auto`, Grok often answers keyword queries from its weights without
        // calling a hosted tool; that answer has no sources, so the pipeline discards it.
        "tool_choice": "required",
        "max_turns": XAI_SEARCH_MAX_TURNS,
        "reasoning": { "effort": XAI_SEARCH_REASONING_EFFORT },
    });
    if let Some(m) = params.max_output_tokens {
        body["max_output_tokens"] = json!(m);
    }
    if let Some(t) = params.temperature {
        body["temperature"] = json!(t);
    }
    body
}

/// Whether `jwt` carries a decodable JSON-object payload (an xAI OAuth access token).
fn is_xai_access_token(jwt: &str) -> bool {
    let Some(payload) = jwt.split('.').nth(1).filter(|p| !p.is_empty()) else {
        return false;
    };
    let payload = payload.trim_end_matches('=');
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v.is_object())
}

/// `XAI_BASE_URL` redirects traffic that targets the bundled default endpoint; a custom base URL
/// always wins. The override never receives official xAI OAuth access tokens.
fn resolve_xai_base_url(provider: &str, base_url: &str, bearer: Option<&str>) -> String {
    if !base_url.is_empty() && base_url.trim_end_matches('/') != XAI_DEFAULT_BASE_URL {
        return base_url.to_string();
    }
    if provider == "xai-oauth" && bearer.is_none_or(is_xai_access_token) {
        return base_url.to_string();
    }
    router::env_var("XAI_BASE_URL")
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| base_url.to_string())
}

/// Where `provider`'s credential comes from, in `AuthStore::resolve` precedence.
fn credential_origin(cx: &WebCx, provider: &str) -> Option<CredentialSource> {
    let status = cx.env.auth.status();
    [
        CredentialSource::Oauth,
        CredentialSource::ApiKey,
        CredentialSource::Env,
    ]
    .into_iter()
    .find(|src| {
        status
            .iter()
            .any(|s| s.provider == provider && s.source == *src)
    })
}

fn xai_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("xai", message, status).into()
}

async fn call_xai_responses(
    key: &str,
    base_url: &str,
    headers: &BTreeMap<String, String>,
    body: &Value,
) -> Result<Value, SearchError> {
    let mut req = client().post(format!("{}/responses", base_url.trim_end_matches('/')));
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let response = req
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {key}"))
        .json(body)
        .send()
        .await?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        if let Some(c) = classify_provider_http_error("xai", status, &error_text) {
            return Err(c.into());
        }
        return Err(xai_error(
            format!("xAI Responses API error ({status}): {error_text}"),
            Some(status),
        ));
    }
    let text = response.text().await?;
    serde_json::from_str(&text).map_err(|e| {
        xai_error(
            format!("xAI Responses API returned invalid JSON: {e}"),
            Some(status),
        )
    })
}

/// POST one Responses request with `model`'s provider credentials. Shared by xAI search and the
/// X reader. Returns the reply and the auth mode (`"oauth"` or `"api_key"`).
///
/// Errors when the model is not an xAI model, when official xAI OAuth credentials would reach a
/// custom endpoint, on HTTP errors, and on invalid JSON.
pub async fn request_xai_responses(
    model: &Model,
    cx: &WebCx,
    timeout: Duration,
    body: &Value,
) -> Result<(Value, &'static str), SearchError> {
    let provider = model.provider.as_str();
    if provider != "xai" && provider != "xai-oauth" {
        return Err(xai_error(
            format!(
                "Selected model {}/{} is not an xAI model",
                model.provider, model.id
            ),
            Some(400),
        ));
    }
    let base_url = if model.base_url.is_empty() {
        XAI_DEFAULT_BASE_URL
    } else {
        model.base_url.as_str()
    };
    let custom_endpoint = base_url.trim_end_matches('/') != XAI_DEFAULT_BASE_URL;
    let origin = credential_origin(cx, provider);
    let oauth_origin = matches!(
        origin,
        Some(CredentialSource::Oauth | CredentialSource::Env)
    );
    let official_oauth_credential = provider == "xai-oauth" && oauth_origin;
    if custom_endpoint && official_oauth_credential {
        return Err(xai_error(
            format!(
                "Refusing to send official xAI OAuth credentials to custom endpoint {}. Configure an API key for provider \"xai-oauth\".",
                model.base_url
            ),
            None,
        ));
    }
    let missing = || {
        SearchError::Other(format!(
            "xAI credentials not found for selected provider \"{provider}\"."
        ))
    };
    let auth = cancellable(&cx.cancel, cx.env.auth.resolve(model))
        .await?
        .map_err(|_| missing())?;
    let key = auth
        .bearer
        .clone()
        .or_else(|| auth.api_key.clone())
        .filter(|k| !k.is_empty())
        .ok_or_else(missing)?;
    // XAI_BASE_URL never receives official OAuth credentials.
    let transport_url = if official_oauth_credential {
        base_url.to_string()
    } else {
        resolve_xai_base_url(provider, base_url, Some(&key))
    };
    let mut headers = model.headers.clone();
    headers.extend(auth.headers);
    let fut = call_xai_responses(&key, &transport_url, &headers, body);
    let response = cancellable(&cx.cancel, tokio::time::timeout(timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;
    let auth_mode = if official_oauth_credential {
        "oauth"
    } else {
        "api_key"
    };
    Ok((response, auth_mode))
}

fn str_of<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str)
}

fn arr_of<'v>(v: &'v Value, key: &str) -> &'v [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

#[derive(Default)]
struct Collected {
    sources: Vec<SearchSource>,
    citations: Vec<SearchCitation>,
    seen: Vec<String>,
}

impl Collected {
    fn add(&mut self, url: &str, title: Option<&str>, cited_text: Option<&str>) {
        let url = url.trim();
        if url.is_empty() || self.seen.iter().any(|s| s == url) {
            return;
        }
        self.seen.push(url.to_string());
        let title = title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(url)
            .to_string();
        let snippet = cited_text
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        self.sources.push(SearchSource {
            title: title.clone(),
            url: url.to_string(),
            snippet: snippet.clone(),
            ..Default::default()
        });
        self.citations.push(SearchCitation {
            title,
            url: url.to_string(),
            cited_text: snippet,
        });
    }

    fn annotations(&mut self, annotations: Option<&Value>, content_text: Option<&str>) {
        let Some(list) = annotations.and_then(Value::as_array) else {
            return;
        };
        for a in list.iter().filter(|a| a.is_object()) {
            if str_of(a, "type") != Some("url_citation") {
                continue;
            }
            let Some(url) = str_of(a, "url") else {
                continue;
            };
            // Bare numbers are citation markers (`[[1]](url)`), not titles.
            let title = str_of(a, "title").filter(|t| !t.is_empty() && !DIGITS.is_match(t.trim()));
            let around = extract_snippet_around(
                content_text,
                a.get("start_index").and_then(Value::as_f64),
                a.get("end_index").and_then(Value::as_f64),
            );
            let cited = str_of(a, "cited_text")
                .or_else(|| str_of(a, "text"))
                .or(around.as_deref());
            self.add(url, title, cited);
        }
    }

    fn web_search_call(&mut self, item: &Value) {
        if str_of(item, "type") != Some("web_search_call") {
            return;
        }
        let action_sources = item
            .get("action")
            .map(|a| arr_of(a, "sources"))
            .unwrap_or(&[]);
        for group in [
            action_sources,
            arr_of(item, "sources"),
            arr_of(item, "results"),
        ] {
            for source in group.iter().filter(|s| s.is_object()) {
                let url = match source.get("url") {
                    Some(Value::String(u)) => Some(u.as_str()),
                    Some(Value::Null) | None => str_of(source, "source_website_url"),
                    Some(_) => None,
                };
                let Some(url) = url else { continue };
                let title = match source.get("title") {
                    Some(Value::Null) | None => str_of(source, "caption"),
                    Some(t) => t.as_str(),
                };
                self.add(url, title, None);
            }
        }
    }
}

/// UTF-16 based slice, matching JS string indexing.
fn extract_snippet_around(
    text: Option<&str>,
    start: Option<f64>,
    end: Option<f64>,
) -> Option<String> {
    let (text, start, end) = (text.filter(|t| !t.is_empty())?, start?, end?);
    let units: Vec<u16> = text.encode_utf16().collect();
    let before = (start - 100.0).max(0.0) as usize;
    let after = ((end + 100.0).max(0.0) as usize).min(units.len());
    let slice = String::from_utf16_lossy(units.get(before.min(after)..after).unwrap_or(&[]));
    let snippet = MARKDOWN_LINK.replace_all(&slice, "$1").trim().to_string();
    if snippet.is_empty() {
        return None;
    }
    let su: Vec<u16> = snippet.encode_utf16().collect();
    Some(if su.len() > 300 {
        format!("{}...", String::from_utf16_lossy(&su[..297]))
    } else {
        snippet
    })
}

fn has_url_citation(annotations: Option<&Value>) -> bool {
    annotations
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|a| {
            str_of(a, "type") == Some("url_citation")
                && str_of(a, "url").is_some_and(|u| !u.trim().is_empty())
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Commentary,
    FinalAnswer,
}

/// Final answer text of a Responses reply, without relay narration or commentary-phase messages.
pub fn parse_xai_answer(response: &Value) -> Option<String> {
    struct Entry {
        texts: Vec<String>,
        has_citations: bool,
        phase: Option<Phase>,
    }
    let mut messages: Vec<Entry> = Vec::new();
    for item in arr_of(response, "output") {
        if !item.is_object() {
            continue;
        }
        let ty = item.get("type").filter(|t| !t.is_null());
        if ty.is_some_and(|t| t.as_str() != Some("message")) {
            continue;
        }
        let content = item.get("content").and_then(Value::as_array);
        if content.is_none() && ty.is_none() {
            continue;
        }
        // Normalize the phase so "" or unknown strings fall into the unphased heuristic.
        let phase = match str_of(item, "phase") {
            Some("commentary") => Some(Phase::Commentary),
            Some("final_answer") => Some(Phase::FinalAnswer),
            _ => None,
        };
        let mut entry = Entry {
            texts: Vec::new(),
            has_citations: false,
            phase,
        };
        for part in content.into_iter().flatten().filter(|p| p.is_object()) {
            let text = match part.get("output_text") {
                Some(Value::Null) | None => str_of(part, "text"),
                Some(v) => v.as_str(),
            };
            if let Some(t) = text.map(str::trim).filter(|t| !t.is_empty()) {
                entry.texts.push(t.to_string());
            }
            if has_url_citation(part.get("annotations")) {
                entry.has_citations = true;
            }
        }
        if has_url_citation(item.get("annotations")) {
            entry.has_citations = true;
        }
        messages.push(entry);
    }
    let has_final_content = messages
        .iter()
        .any(|m| m.phase == Some(Phase::FinalAnswer) && !m.texts.is_empty());
    if !has_final_content {
        // A tagged-but-empty final is authoritative: no answer, and the aggregate mixes narration in.
        if messages.iter().any(|m| m.phase == Some(Phase::FinalAnswer)) {
            return None;
        }
        let Some(last) = messages.last() else {
            return str_of(response, "output_text")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
        };
        if last.texts.is_empty() && last.phase != Some(Phase::Commentary) {
            return None;
        }
    }
    let n = messages.len();
    let answer = messages
        .iter()
        .enumerate()
        .filter(|(i, e)| {
            if has_final_content {
                e.phase == Some(Phase::FinalAnswer)
            } else {
                e.phase.is_none()
                    && (*i == n - 1
                        || e.has_citations
                        || e.texts.concat().encode_utf16().count() >= SUBSTANTIVE_MIN_CHARS)
            }
        })
        .flat_map(|(_, e)| e.texts.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    (!answer.is_empty()).then_some(answer)
}

fn parse_usage(usage: Option<&Value>) -> Option<SearchUsage> {
    let usage = usage.filter(|u| u.is_object())?;
    let num = |a: &str, b: &str| {
        match usage.get(a) {
            Some(Value::Null) | None => usage.get(b),
            v => v,
        }
        .and_then(Value::as_f64)
        .map(|n| n as u64)
    };
    let parsed = SearchUsage {
        input_tokens: num("input_tokens", "inputTokens"),
        output_tokens: num("output_tokens", "outputTokens"),
        total_tokens: num("total_tokens", "totalTokens"),
        search_requests: None,
    };
    (parsed != SearchUsage::default()).then_some(parsed)
}

fn parse_response(response: &Value, result_cap: usize, auth_mode: &str) -> SearchResponse {
    let mut c = Collected::default();
    c.annotations(response.get("annotations"), None);
    let output = arr_of(response, "output");
    for item in output.iter().filter(|i| i.is_object()) {
        c.annotations(item.get("annotations"), None);
        for part in arr_of(item, "content").iter().filter(|p| p.is_object()) {
            let text = match part.get("output_text") {
                Some(Value::Null) | None => str_of(part, "text"),
                Some(v) => v.as_str(),
            };
            c.annotations(part.get("annotations"), text);
        }
    }
    for item in output.iter().filter(|i| i.is_object()) {
        c.web_search_call(item);
    }
    for url in arr_of(response, "citations")
        .iter()
        .filter_map(Value::as_str)
    {
        c.add(url, None, None);
    }
    c.sources.truncate(result_cap);
    c.citations.truncate(result_cap);
    SearchResponse {
        provider: "xai".into(),
        answer: parse_xai_answer(response),
        sources: c.sources,
        citations: c.citations,
        usage: parse_usage(response.get("usage")),
        model: str_of(response, "model").map(str::to_string),
        request_id: str_of(response, "id").map(str::to_string),
        auth_mode: Some(auth_mode.to_string()),
        ..Default::default()
    }
}

async fn search_xai(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let Some(model) = params.model else {
        return Err(xai_error("xAI search requires an xAI model", Some(400)));
    };
    let result_cap = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    let body = build_request_body(params, model);
    let (response, auth_mode) =
        request_xai_responses(model, params.cx, params.timeout, &body).await?;
    let parsed = parse_response(&response, result_cap as usize, auth_mode);
    if parsed.answer.is_none() && parsed.sources.is_empty() {
        return Err(xai_error(
            "xAI web_search returned no answer or sources",
            Some(502),
        ));
    }
    Ok(parsed)
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "xai"
    }

    fn label(&self) -> &'static str {
        "xAI"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        let provider = model.map_or("xai", |m| m.provider.as_str());
        let available = credential_origin(cx, provider).is_some();
        async move { available }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_xai(params).boxed()
    }
}
