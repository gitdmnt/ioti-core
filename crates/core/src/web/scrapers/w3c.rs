//! W3C Technical Reports via the W3C API (omp `scrapers/w3c.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, html_to_basic_markdown,
    load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn get_string<'v>(record: Option<&'v Value>, key: &str) -> Option<&'v str> {
    record?.get(key)?.as_str()
}

fn get_record<'v>(record: Option<&'v Value>, key: &str) -> Option<&'v Value> {
    record?.get(key).filter(|v| v.is_object())
}

fn extract_shortname(pathname: &str) -> Option<String> {
    static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}$").unwrap());
    static VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z]+-(.+)-\d{8}$").unwrap());
    let segments: Vec<&str> = pathname
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() < 2 || segments[0] != "TR" {
        return None;
    }
    let decode = |s: &str| urlencoding::decode(s).ok().map(|d| d.into_owned());
    if segments.len() == 2 {
        if YEAR.is_match(segments[1]) {
            return None;
        }
        return decode(segments[1]);
    }
    if YEAR.is_match(segments[1])
        && let Some(m) = VERSION.captures(segments[2])
    {
        return decode(&m[1]);
    }
    None
}

/// `(code, label)` for a W3C maturity status.
fn normalize_status(status: Option<&str>) -> (Option<&'static str>, Option<String>) {
    let Some(status) = status.filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let lower = status.to_lowercase();
    let code = if lower.contains("working draft") {
        Some("WD")
    } else if lower.contains("candidate recommendation") {
        Some("CR")
    } else if lower.contains("proposed recommendation") {
        Some("PR")
    } else if lower.contains("recommendation") {
        Some("REC")
    } else {
        None
    };
    (code, Some(status.to_string()))
}

fn extract_editors(payload: &Value) -> Vec<String> {
    get_record(Some(payload), "_links")
        .and_then(|l| l.get("editors"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| e.get("title").and_then(Value::as_str))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "www.w3.org" && host != "w3.org" {
        return Ok(None);
    }
    let Some(shortname) = extract_shortname(parsed.path()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let encoded = urlencoding::encode(&shortname);
    let spec_url = format!("https://api.w3.org/specifications/{encoded}");
    let latest_url = format!("https://api.w3.org/specifications/{encoded}/versions/latest");
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let (spec_result, latest_result) = tokio::join!(
        load_page(&spec_url, &opts, &cx.cancel),
        load_page(&latest_url, &opts, &cx.cancel)
    );
    let (spec_result, latest_result) = (spec_result?, latest_result?);
    if !spec_result.ok || !latest_result.ok {
        return Ok(None);
    }
    let truthy = |v: &Value| !matches!(v, Value::Null | Value::Bool(false));
    let (Some(spec), Some(latest)) = (
        try_parse_json::<Value>(&spec_result.content).filter(truthy),
        try_parse_json::<Value>(&latest_result.content).filter(truthy),
    ) else {
        return Ok(None);
    };

    let title = get_string(Some(&spec), "title");
    let shortname_value = get_string(Some(&spec), "shortname").unwrap_or(&shortname);
    let description =
        get_string(Some(&spec), "description").or_else(|| get_string(Some(&spec), "abstract"));
    let abstract_ = description
        .filter(|d| !d.is_empty())
        .map(html_to_basic_markdown);
    let latest_version_url = get_string(Some(&latest), "uri")
        .or_else(|| get_string(Some(&latest), "shortlink"))
        .or_else(|| get_string(Some(&spec), "shortlink"));
    let (code, label) = normalize_status(get_string(Some(&latest), "status"));
    let history_url = get_string(
        get_record(get_record(Some(&spec), "_links"), "version-history"),
        "href",
    );
    let editors_url = get_string(
        get_record(get_record(Some(&latest), "_links"), "editors"),
        "href",
    )
    .filter(|s| !s.is_empty());

    let mut editors: Vec<String> = Vec::new();
    if let Some(editors_url) = editors_url {
        let r = load_page(
            editors_url,
            &LoadPageOptions::timeout(timeout.min(10.0)),
            &cx.cancel,
        )
        .await?;
        if r.ok
            && let Some(p) = try_parse_json::<Value>(&r.content).filter(|v| v.is_object())
        {
            editors = extract_editors(&p);
        }
    }

    let mut md = format!("# {}\n\n", title.unwrap_or(shortname_value));
    if let Some(a) = abstract_.filter(|a| !a.is_empty()) {
        md += &format!("## Abstract\n\n{a}\n\n");
    }
    md += "## Metadata\n\n";
    md += &format!("**Shortname:** {shortname_value}\n");
    if let Some(code) = code {
        md += &format!("**Status:** {code}");
        if let Some(l) = &label {
            md += &format!(" ({l})");
        }
        md += "\n";
    } else if let Some(l) = &label {
        md += &format!("**Status:** {l}\n");
    }
    if !editors.is_empty() {
        md += &format!("**Editors:** {}\n", editors.join(", "));
    }
    if let Some(l) = latest_version_url.filter(|s| !s.is_empty()) {
        md += &format!("**Latest Version:** {l}\n");
    }
    if let Some(h) = history_url.filter(|s| !s.is_empty()) {
        md += &format!("**History:** {h}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(latest_version_url.unwrap_or(url)),
            method: "w3c-api",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via W3C API".into()],
            ..Default::default()
        },
    )))
}
