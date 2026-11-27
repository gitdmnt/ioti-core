//! Kagi API client (omp `web/kagi.ts`): the V1 Search API (`POST /api/v1/search`), the
//! public-preview successor to the sunset V0 endpoint. Responses are categorized result buckets.

use std::time::Duration;

use chrono::{Datelike, Months, Utc};
use serde_json::{Map, Value, json};

use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::types::{
    DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS, Recency, SearchError, SearchProviderError,
};

const KAGI_SEARCH_URL: &str = "https://kagi.com/api/v1/search";

/// Kagi API failure (`KagiApiError`): message plus the HTTP or envelope status.
fn api_error(message: impl Into<String>, status: Option<u16>) -> SearchError {
    SearchError::Provider(SearchProviderError::new("kagi", message, status))
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn extract_kagi_error_message(payload: &Value) -> Option<String> {
    let record = payload.as_object()?;
    for key in ["message", "detail"] {
        if let Some(s) = non_empty(record.get(key)) {
            return Some(s);
        }
    }
    for key in ["error", "errors"] {
        match record.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Some(s.trim().to_string()),
            Some(Value::Array(entries)) => {
                for e in entries.iter().filter_map(Value::as_object) {
                    for k in ["message", "msg", "code"] {
                        match e.get(k) {
                            Some(Value::String(s)) if !s.trim().is_empty() => {
                                return Some(s.trim().to_string());
                            }
                            Some(Value::Number(n)) => return Some(n.to_string()),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn create_kagi_api_error(status: u16, detail: Option<&str>) -> SearchError {
    match detail {
        Some(d) if !d.is_empty() => {
            api_error(format!("Kagi API error ({status}): {d}"), Some(status))
        }
        _ => api_error(format!("Kagi API error ({status})"), Some(status)),
    }
}

fn parse_kagi_error_response(status: u16, text: &str) -> SearchError {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return create_kagi_api_error(status, None);
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(payload) => {
            let msg = extract_kagi_error_message(&payload).unwrap_or_else(|| trimmed.to_string());
            create_kagi_api_error(status, Some(&msg))
        }
        Err(_) => create_kagi_api_error(status, Some(trimmed)),
    }
}

fn parse_kagi_success_response(status: u16, text: &str) -> Result<Map<String, Value>, SearchError> {
    let payload: Value = serde_json::from_str(text).map_err(|_| {
        api_error(
            "Kagi API returned an invalid response: invalid JSON",
            Some(status),
        )
    })?;
    let Value::Object(record) = &payload else {
        return Err(api_error(
            "Kagi API returned an invalid response: expected an object envelope",
            Some(status),
        ));
    };
    if let Some(msg) = extract_kagi_error_message(&payload)
        && (record.contains_key("error") || record.contains_key("errors"))
    {
        let errors = record
            .get("error")
            .and_then(Value::as_array)
            .or_else(|| record.get("errors").and_then(Value::as_array));
        let code = errors
            .and_then(|e| e.first())
            .and_then(|f| f.get("code"))
            .and_then(Value::as_f64)
            .map_or(status, |c| c as u16);
        return Err(create_kagi_api_error(code, Some(&msg)));
    }
    if let Some(data) = record.get("data")
        && !data.is_object()
    {
        return Err(api_error(
            "Kagi API returned an invalid response: expected data to be an object",
            Some(status),
        ));
    }
    Ok(record.clone())
}

/// One Kagi result.
#[derive(Clone, Debug, Default)]
pub struct KagiSearchSource {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
    pub published_date: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct KagiSearchResult {
    pub request_id: String,
    pub sources: Vec<KagiSearchSource>,
    pub related_questions: Vec<String>,
    pub answer: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct KagiSearchOptions {
    pub limit: Option<u32>,
    pub recency: Option<Recency>,
    /// Hard timeout; defaults to the web search default.
    pub timeout: Option<Duration>,
}

/// `YYYY-MM-DD` one `recency` unit before now, in UTC (month arithmetic clamps to month end).
fn recency_to_date(recency: Recency) -> String {
    let now = Utc::now().date_naive();
    let d = match recency {
        Recency::Day => now - chrono::Duration::days(1),
        Recency::Week => now - chrono::Duration::days(7),
        Recency::Month => now.checked_sub_months(Months::new(1)).unwrap_or(now),
        Recency::Year => now.checked_sub_months(Months::new(12)).unwrap_or(now),
    };
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn first_non_empty(item: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| non_empty(item.get(*k)))
}

/// Push every valid item in a result bucket as a source, with an optional title tag.
fn collect_sources(sources: &mut Vec<KagiSearchSource>, items: Option<&Value>, tag: Option<&str>) {
    let Some(items) = items.and_then(Value::as_array) else {
        return;
    };
    for item in items.iter().filter_map(Value::as_object) {
        let Some(url) = first_non_empty(item, &["url", "href", "link"]) else {
            continue;
        };
        let title = first_non_empty(item, &["title", "name"]).unwrap_or_else(|| url.clone());
        sources.push(KagiSearchSource {
            title: match tag {
                Some(t) => format!("{t} {title}"),
                None => title,
            },
            url,
            snippet: first_non_empty(item, &["snippet", "description", "summary"]),
            published_date: first_non_empty(item, &["time"]),
        });
    }
}

/// Related/adjacent question from an item's props, else its title.
fn question_of(value: &Value) -> Option<String> {
    let item = value.as_object()?;
    let props = item.get("props").and_then(Value::as_object);
    props
        .and_then(|p| first_non_empty(p, &["question", "query"]))
        .or_else(|| first_non_empty(item, &["title"]))
}

pub async fn search_with_kagi(
    query: &str,
    options: &KagiSearchOptions,
    cx: &WebCx,
) -> Result<KagiSearchResult, SearchError> {
    let api_key = cx.env.credential("kagi").await.ok_or_else(|| {
        SearchError::Other(
            "Kagi credentials not found. Set KAGI_API_KEY or login with 'omp /login kagi'.".into(),
        )
    })?;
    let mut body = json!({ "query": query, "workflow": "search" });
    if let Some(limit) = options.limit {
        body["limit"] = json!(limit);
    }
    if let Some(r) = options.recency {
        body["filters"] = json!({ "after": recency_to_date(r) });
    }
    let timeout = options
        .timeout
        .unwrap_or(Duration::from_secs(DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS));
    let request = async {
        let res = client()
            .post(KAGI_SEARCH_URL)
            .bearer_auth(&api_key)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await?;
        let status = res.status().as_u16();
        let ok = res.status().is_success();
        let text = res.text().await?;
        if !ok {
            return Err(parse_kagi_error_response(status, &text));
        }
        parse_kagi_success_response(status, &text)
    };
    let payload = cancellable(&cx.cancel, tokio::time::timeout(timeout, request))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))??;

    let data = payload.get("data");
    let bucket = |k: &str| data.and_then(|d| d.get(k));
    let mut sources = Vec::new();
    collect_sources(&mut sources, bucket("search"), None);
    collect_sources(&mut sources, bucket("video"), Some("[Video]"));
    collect_sources(&mut sources, bucket("news"), Some("[News]"));
    collect_sources(&mut sources, bucket("infobox"), Some("[Info]"));

    let mut related_questions = Vec::new();
    for key in ["adjacent_question", "related_search"] {
        if let Some(items) = bucket(key).and_then(Value::as_array) {
            related_questions.extend(items.iter().filter_map(question_of));
        }
    }

    let answer = bucket("direct_answer")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .and_then(|d| first_non_empty(d, &["snippet", "title"]));

    let meta = payload.get("meta");
    let request_id = meta
        .and_then(|m| m.get("trace").and_then(Value::as_str))
        .or_else(|| meta.and_then(|m| m.get("id").and_then(Value::as_str)))
        .unwrap_or_default()
        .to_string();

    Ok(KagiSearchResult {
        request_id,
        sources,
        related_questions,
        answer,
    })
}
