//! OpenAI API web search (omp `web/search/providers/openai.ts`): API-billed Responses `web_search` tool
//! on the selected model.

use std::collections::{BTreeSet, HashMap};

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_query};
use crate::web::search::types::{
    SearchCitation, SearchError, SearchProviderError, SearchResponse, SearchSource, SearchUsage,
};
use crate::web::search::utils::clamp_num_results;

const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 100;

fn err(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("openai", message, status).into()
}

fn build_request_body(params: &SearchParams<'_>, model_id: &str) -> Value {
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(parsed, &GOOGLE_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let mut tool = json!({"type": "web_search"});
    if !parsed.sites.is_empty() {
        let mut seen = BTreeSet::new();
        let allowed: Vec<&str> = (parsed.sites.iter())
            .map(|s| s.split('/').next().unwrap_or(""))
            .filter(|h| !h.is_empty() && seen.insert(*h))
            .collect();
        if !allowed.is_empty() {
            tool["filters"] = json!({"allowed_domains": allowed});
        }
    }
    let mut body = json!({
        "model": model_id,
        "instructions": params.system_prompt,
        "input": query,
        "tools": [tool],
        "tool_choice": {"type": "web_search"},
        "include": ["web_search_call.action.sources"],
        "store": false,
    });
    if let Some(n) = params.max_output_tokens {
        body["max_output_tokens"] = json!(n);
    }
    body
}

/// Structured fields from an OpenAI error body; the free-form `message` is dropped because OpenAI
/// echoes (masked) API keys in 401 messages.
fn error_detail(body: &str) -> String {
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return String::new();
    };
    let Some(error) = parsed.get("error").filter(|e| e.is_object()) else {
        return String::new();
    };
    let fields: Vec<String> = ["type", "code", "param"]
        .iter()
        .filter_map(|f| {
            let v = error.get(*f)?.as_str()?.trim();
            (!v.is_empty()).then(|| format!("{f}={v}"))
        })
        .collect();
    if fields.is_empty() {
        String::new()
    } else {
        format!(": {}", fields.join(", "))
    }
}

fn http_error(status: u16, body: &str) -> SearchError {
    let base = match status {
        400 => "OpenAI Responses API rejected the request (400)".to_string(),
        401 => "OpenAI API key was rejected (401)".to_string(),
        402 => "OpenAI API billing limit reached (402)".to_string(),
        403 => "OpenAI API request forbidden (403)".to_string(),
        429 => "OpenAI API rate limit reached (429)".to_string(),
        _ => format!("OpenAI Responses API request failed ({status})"),
    };
    err(format!("{base}{}", error_detail(body)), Some(status))
}

#[derive(Default)]
struct Collector {
    sources: Vec<SearchSource>,
    citations: Vec<SearchCitation>,
    source_idx: HashMap<String, usize>,
    citation_idx: HashMap<String, usize>,
}

impl Collector {
    fn add(&mut self, url: Option<&Value>, title: Option<&Value>, cited: Option<String>) {
        let Some(url) = url
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
        else {
            return;
        };
        let title = title
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(url)
            .to_string();
        let cited = cited
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        match self.source_idx.get(url) {
            None => {
                self.source_idx.insert(url.to_string(), self.sources.len());
                self.sources.push(SearchSource {
                    title: title.clone(),
                    url: url.to_string(),
                    snippet: cited.clone(),
                    ..Default::default()
                });
            }
            Some(&i) => {
                let s = &mut self.sources[i];
                if s.title == url && title != url {
                    s.title.clone_from(&title);
                }
                if cited.is_some() && s.snippet.is_none() {
                    s.snippet.clone_from(&cited);
                }
            }
        }
        match self.citation_idx.get(url) {
            None => {
                self.citation_idx
                    .insert(url.to_string(), self.citations.len());
                self.citations.push(SearchCitation {
                    title,
                    url: url.to_string(),
                    cited_text: cited,
                });
            }
            Some(&i) => {
                let c = &mut self.citations[i];
                if c.title == url && title != url {
                    c.title = title;
                }
                if cited.is_some() && c.cited_text.is_none() {
                    c.cited_text = cited;
                }
            }
        }
    }
}

/// JS `String.prototype.slice` over UTF-16 code units.
fn slice_utf16(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    let start = start.min(end);
    String::from_utf16_lossy(&units[start..end])
}

fn read_response(
    payload: &Value,
    model_id: &str,
    limit: usize,
) -> Result<SearchResponse, SearchError> {
    if !payload.is_object() {
        return Err(err(
            "OpenAI Responses API returned an invalid response",
            Some(502),
        ));
    }
    let output: Vec<&Value> = payload
        .get("output")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|v| v.is_object()).collect())
        .unwrap_or_default();
    let ty = |v: &Value| v.get("type").and_then(Value::as_str).map(str::to_string);
    let search_calls: Vec<&Value> = output
        .iter()
        .copied()
        .filter(|i| {
            ty(i).as_deref() == Some("web_search_call")
                && i.get("status").and_then(Value::as_str) != Some("failed")
        })
        .collect();
    if search_calls.is_empty() {
        return Err(err(
            "OpenAI returned a completion without running web search (no web_search_call); refusing to treat a non-search answer as a search result",
            Some(502),
        ));
    }

    let mut col = Collector::default();
    let mut search_queries: Vec<String> = Vec::new();
    let mut consulted: Vec<(Option<&Value>, Option<&Value>)> = Vec::new();
    for item in &search_calls {
        let Some(action) = item.get("action").filter(|a| a.is_object()) else {
            continue;
        };
        if let Some(q) = action
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            search_queries.push(q.to_string());
        }
        let Some(srcs) = action.get("sources").and_then(Value::as_array) else {
            continue;
        };
        for s in srcs.iter().filter(|s| s.is_object()) {
            consulted.push((s.get("url"), s.get("title")));
        }
    }

    let mut answer_parts: Vec<String> = Vec::new();
    for item in &output {
        if ty(item).as_deref() != Some("message") {
            continue;
        }
        let Some(content) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in content.iter().filter(|p| p.is_object()) {
            let text = part.get("text").and_then(Value::as_str).unwrap_or("");
            if ty(part).as_deref() == Some("output_text") && !text.trim().is_empty() {
                answer_parts.push(text.trim().to_string());
            }
            let Some(anns) = part.get("annotations").and_then(Value::as_array) else {
                continue;
            };
            for a in anns {
                if ty(a).as_deref() != Some("url_citation") {
                    continue;
                }
                let start = a.get("start_index").and_then(Value::as_f64);
                let end = a.get("end_index").and_then(Value::as_f64);
                let cited = match (start, end) {
                    (Some(s), Some(e)) if s >= 0.0 && e > s => {
                        Some(slice_utf16(text, s as usize, e as usize))
                    }
                    _ => None,
                };
                col.add(a.get("url"), a.get("title"), cited);
            }
        }
        if let Some(anns) = item.get("annotations").and_then(Value::as_array) {
            for a in anns {
                if ty(a).as_deref() == Some("url_citation") {
                    col.add(a.get("url"), a.get("title"), None);
                }
            }
        }
    }
    for (url, title) in consulted {
        col.add(url, title, None);
    }

    let answer = if answer_parts.is_empty() {
        payload
            .get("output_text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    } else {
        Some(answer_parts.join("\n\n"))
    };
    if answer.is_none() && col.sources.is_empty() {
        return Err(err(
            "OpenAI web search returned no answer or sources",
            Some(502),
        ));
    }

    // Annotated answer URLs are collected first, so the cap keeps them ahead of consulted sources.
    let Collector {
        mut sources,
        mut citations,
        ..
    } = col;
    sources.truncate(limit);
    citations.truncate(limit);
    let usage_rec = payload.get("usage");
    let num = |k: &str| usage_rec.and_then(|u| u.get(k)).and_then(Value::as_u64);
    let search_requests = search_calls
        .iter()
        .filter(|i| i.pointer("/action/type").and_then(Value::as_str) == Some("search"))
        .count() as u64;
    let usage = SearchUsage {
        input_tokens: num("input_tokens"),
        output_tokens: num("output_tokens"),
        total_tokens: num("total_tokens"),
        search_requests: (search_requests > 0).then_some(search_requests),
    };
    let mut seen = BTreeSet::new();
    search_queries.retain(|q| seen.insert(q.clone()));

    Ok(SearchResponse {
        provider: "openai".into(),
        answer,
        sources,
        citations,
        search_queries,
        usage: (usage != SearchUsage::default()).then_some(usage),
        model: Some(
            payload
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(model_id)
                .to_string(),
        ),
        request_id: payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string),
        auth_mode: Some("api_key".into()),
        ..Default::default()
    })
}

async fn search_openai_responses(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let model = params
        .model
        .ok_or_else(|| SearchError::Other("OpenAI web search requires a model".into()))?;
    let auth = params.cx.env.auth.resolve(model).await.map_err(|_| {
        err(
            format!(
                "OpenAI API credentials not found for selected provider \"{}\".",
                model.provider
            ),
            None,
        )
    })?;
    if auth.bearer.is_some() {
        return Err(err(
            format!(
                "OpenAI API web search requires API-key credentials; OAuth credentials for \"{}\" are not supported.",
                model.provider
            ),
            None,
        ));
    }

    let limit = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    ) as usize;
    let compat = params.cx.env.catalog.compat(model);
    let model_id = compat.request_model_id.as_deref().unwrap_or(&model.id);
    let body = build_request_body(params, model_id);
    let endpoint = router::wire_endpoint(model, &compat, &auth).map_err(SearchError::Other)?;
    let base = auth.base_url.as_deref().unwrap_or(&model.base_url);
    let url = format!("{}/responses", base.trim_end_matches('/'));

    let mut req = client().post(url);
    for (k, v) in &endpoint.headers {
        req = req.header(k, v);
    }
    // The endpoint headers carry `Authorization: Bearer <key>` and `content-type`.
    let req = req.body(body.to_string());
    let fut = async {
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            return Err(http_error(status, &resp.text().await.unwrap_or_default()));
        }
        let payload: Value = resp
            .json()
            .await
            .map_err(|_| err("OpenAI Responses API returned invalid JSON", Some(502)))?;
        read_response(&payload, &model.id, limit)
    };
    cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn label(&self) -> &'static str {
        "OpenAI API"
    }

    /// Needs a non-OAuth credential for the model's provider.
    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        let status = cx.env.auth.status();
        let is_oauth = |p: &str| {
            status
                .iter()
                .any(|s| s.provider == p && s.source == router::auth::CredentialSource::Oauth)
        };
        // `resolve` prefers OAuth, so a provider with an OAuth login is rejected at search time.
        let available = match model {
            Some(m) => cx.env.auth.has_credentials(m) && !is_oauth(&m.provider),
            None => status.iter().any(|s| s.provider == "openai") && !is_oauth("openai"),
        };
        async move { available }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_openai_responses(params).boxed()
    }
}
