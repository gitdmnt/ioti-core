//! OpenRouter grounding (omp `web/search/providers/openrouter.ts`): chat completions with the `web` plugin.

use std::collections::HashSet;

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::providers::utils::classify_provider_http_error;
use crate::web::search::types::{
    SearchCitation, SearchError, SearchProviderError, SearchResponse, SearchSource, SearchUsage,
};

const DEFAULT_NUM_RESULTS: u32 = 5;

fn err(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchProviderError::new("openrouter", message, status).into()
}

fn opt_str(v: &Value, k: &str) -> bool {
    v.get(k).is_none_or(Value::is_string)
}

fn opt_num(v: &Value, k: &str) -> bool {
    v.get(k).is_none_or(Value::is_number)
}

fn is_content_part(v: &Value) -> bool {
    v.is_object() && opt_str(v, "type") && opt_str(v, "text")
}

fn is_annotation(v: &Value) -> bool {
    v.is_object()
        && opt_str(v, "type")
        && v.get("url_citation").is_none_or(|c| {
            c.is_object() && opt_str(c, "url") && opt_str(c, "title") && opt_str(c, "content")
        })
}

fn is_message(v: &Value) -> bool {
    if !v.is_object() {
        return false;
    }
    let content_ok = match v.get("content") {
        None | Some(Value::String(_)) => true,
        Some(Value::Array(parts)) => parts.iter().all(is_content_part),
        Some(_) => false,
    };
    content_ok
        && v.get("annotations")
            .is_none_or(|a| a.as_array().is_some_and(|a| a.iter().all(is_annotation)))
}

/// Shape check of the chat-completion payload (omp `isOpenRouterResponse`).
fn is_response(v: &Value) -> bool {
    v.is_object()
        && opt_str(v, "id")
        && opt_str(v, "model")
        && v.get("choices").is_none_or(|c| {
            c.as_array().is_some_and(|c| {
                c.iter()
                    .all(|ch| ch.is_object() && ch.get("message").is_none_or(is_message))
            })
        })
        && v.get("usage").is_none_or(|u| {
            u.is_object()
                && opt_num(u, "prompt_tokens")
                && opt_num(u, "completion_tokens")
                && opt_num(u, "total_tokens")
        })
}

fn parse_content(content: Option<&Value>) -> Option<String> {
    let answer = match content? {
        Value::String(s) => s.trim().to_string(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str).map(str::trim))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
        _ => return None,
    };
    (!answer.is_empty()).then_some(answer)
}

fn parse_usage(usage: Option<&Value>) -> Option<SearchUsage> {
    let usage = usage?;
    let num = |k: &str| usage.get(k).and_then(Value::as_u64);
    let parsed = SearchUsage {
        input_tokens: num("prompt_tokens"),
        output_tokens: num("completion_tokens"),
        total_tokens: num("total_tokens"),
        search_requests: None,
    };
    (parsed != SearchUsage::default()).then_some(parsed)
}

fn parse_response(response: &Value, model_id: &str) -> SearchResponse {
    let message = response.pointer("/choices/0/message");
    let mut sources = Vec::new();
    let mut citations = Vec::new();
    let mut seen = HashSet::new();
    let empty = Vec::new();
    for annotation in message
        .and_then(|m| m.get("annotations"))
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let Some(c) = annotation.get("url_citation") else {
            continue;
        };
        let field = |k: &str| {
            c.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let Some(url) = field("url") else { continue };
        if !seen.insert(url.to_string()) {
            continue;
        }
        let title = field("title").unwrap_or(url).to_string();
        let cited = field("content").map(str::to_string);
        sources.push(SearchSource {
            title: title.clone(),
            url: url.to_string(),
            snippet: cited.clone(),
            ..Default::default()
        });
        citations.push(SearchCitation {
            title,
            url: url.to_string(),
            cited_text: cited,
        });
    }
    SearchResponse {
        provider: "openrouter".into(),
        answer: parse_content(message.and_then(|m| m.get("content"))),
        sources,
        citations,
        usage: parse_usage(response.get("usage")),
        model: Some(
            response
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(model_id)
                .to_string(),
        ),
        request_id: response
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string),
        ..Default::default()
    }
}

async fn search_openrouter_grounded(
    params: &SearchParams<'_>,
) -> Result<SearchResponse, SearchError> {
    let model = params
        .model
        .ok_or_else(|| SearchError::Other("OpenRouter web search requires a model".into()))?;
    let num_results = params.num_search_results.unwrap_or(DEFAULT_NUM_RESULTS);
    let auth = params.cx.env.auth.resolve(model).await.map_err(|_| {
        err(
            format!(
                "OpenRouter credentials not found for selected provider \"{}\".",
                model.provider
            ),
            None,
        )
    })?;
    let compat = params.cx.env.catalog.compat(model);
    let endpoint = router::wire_endpoint(model, &compat, &auth).map_err(SearchError::Other)?;
    let base = auth.base_url.as_deref().unwrap_or(&model.base_url);
    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    let body = json!({
        "model": model.id,
        "plugins": [{"id": "web", "max_results": num_results}],
        "messages": [{"role": "user", "content": params.query}],
    });

    let mut req = client().post(url);
    // Model headers, credential headers, `Authorization: Bearer`, `content-type`.
    for (k, v) in &endpoint.headers {
        req = req.header(k, v);
    }
    let req = req.body(body.to_string());
    let fut = async {
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            if let Some(e) = classify_provider_http_error("openrouter", status, &text) {
                return Err(e.into());
            }
            return Err(err(
                format!("OpenRouter web search error ({status}): {text}"),
                Some(status),
            ));
        }
        let invalid = |m: String| {
            err(
                format!("OpenRouter returned an invalid response: {m}"),
                Some(502),
            )
        };
        let payload: Value = resp.json().await.map_err(|e| invalid(e.to_string()))?;
        if !is_response(&payload) {
            return Err(invalid(
                "response did not match the expected chat-completion shape".into(),
            ));
        }
        Ok(parse_response(&payload, &model.id))
    };
    let response = cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;

    if response.answer.is_none() && response.sources.is_empty() {
        return Err(err(
            "OpenRouter web search returned no answer or citations",
            Some(502),
        ));
    }
    Ok(response)
}

pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn label(&self) -> &'static str {
        "OpenRouter"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        let available = match model {
            Some(m) => cx.env.auth.has_credentials(m),
            None => cx
                .env
                .auth
                .status()
                .iter()
                .any(|s| s.provider == "openrouter"),
        };
        async move { available }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_openrouter_grounded(params).boxed()
    }
}
