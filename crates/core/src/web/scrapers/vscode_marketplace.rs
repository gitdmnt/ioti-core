//! VS Code Marketplace extensions via the extension query API (omp `web/scrapers/vscode-marketplace.ts`).

use std::collections::HashMap;

use futures::future::BoxFuture;
use reqwest::Method;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn item_name(parsed: &url::Url) -> Option<String> {
    if !parsed.path().starts_with("/items") {
        return None;
    }
    let (_, raw) = parsed.query_pairs().find(|(k, _)| k == "itemName")?;
    if raw.is_empty() {
        return None;
    }
    let decoded = urlencoding::decode(&raw).ok()?.into_owned();
    decoded.contains('.').then_some(decoded)
}

fn stat_map(stats: Option<&Value>) -> HashMap<String, f64> {
    let mut map = HashMap::new();
    for stat in stats.and_then(Value::as_array).into_iter().flatten() {
        let name = stat
            .get("statisticName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let (Some(name), Some(value)) = (name, stat.get("value").and_then(Value::as_f64)) {
            map.insert(name.trim().to_lowercase(), value);
        }
    }
    map
}

fn format_rating(average: Option<f64>, count: Option<f64>) -> Option<String> {
    match (average, count) {
        (Some(avg), count) => {
            let s = format!("{avg:.2}");
            let s = match s.split_once('.') {
                Some((int, frac)) if frac.chars().all(|c| c == '0') => int.to_string(),
                _ => s,
            };
            Some(match count {
                Some(c) => format!("{s} ({} ratings)", format_number(c)),
                None => s,
            })
        }
        (None, Some(c)) => Some(format!("{} ratings", format_number(c))),
        (None, None) => None,
    }
}

fn repo_link(properties: Option<&Value>) -> Option<String> {
    let props = properties.and_then(Value::as_array)?;
    let pairs: Vec<(String, &str)> = props
        .iter()
        .filter_map(|p| {
            let key = p.get("key").and_then(Value::as_str)?.trim().to_lowercase();
            let value = p.get("value").and_then(Value::as_str)?.trim();
            (!key.is_empty() && !value.is_empty() && value.starts_with("http"))
                .then_some((key, value))
        })
        .collect();
    pairs
        .iter()
        .find(|(k, _)| k.contains("links.source") || k.contains("repository"))
        .or_else(|| {
            pairs
                .iter()
                .find(|(k, _)| k == "source" || k.ends_with(".source"))
        })
        .map(|(_, v)| v.to_string())
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "marketplace.visualstudio.com" && host != "www.marketplace.visualstudio.com" {
        return Ok(None);
    }
    let Some(item_name) = item_name(&parsed) else {
        return Ok(None);
    };
    let (publisher_from_url, extension_from_url) =
        item_name.split_once('.').unwrap_or((&item_name, ""));

    let fetched_at = now_iso();
    let api_url = "https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery";
    let payload = json!({
        "filters": [{ "criteria": [{ "filterType": 7, "value": &item_name }] }],
        "flags": 950,
    });
    let opts = LoadPageOptions {
        method: Method::POST,
        body: Some(payload.to_string()),
        ..LoadPageOptions::timeout(timeout)
    }
    .header("Content-Type", "application/json")
    .header("Accept", "application/json;api-version=7.2-preview.1");
    let result = load_page(api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(ext) = data
        .pointer("/results/0/extensions/0")
        .filter(|e| !e.is_null())
    else {
        return Ok(None);
    };
    let s = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_string);

    let extension_name = s(ext, "/extensionName").unwrap_or_else(|| extension_from_url.to_string());
    let display_name = s(ext, "/displayName").unwrap_or_else(|| extension_name.clone());
    let description = s(ext, "/shortDescription").or_else(|| s(ext, "/description"));
    let publisher_name =
        s(ext, "/publisher/publisherName").unwrap_or_else(|| publisher_from_url.to_string());
    let publisher_display = s(ext, "/publisher/displayName");
    let publisher_label = match &publisher_display {
        Some(d) if !d.is_empty() && !publisher_name.is_empty() && *d != publisher_name => {
            format!("{d} ({publisher_name})")
        }
        Some(d) => d.clone(),
        None => publisher_name.clone(),
    };

    let version = s(ext, "/versions/0/version");
    let stats = stat_map(ext.get("statistics"));
    let installs = stats
        .get("install")
        .or_else(|| stats.get("installs"))
        .copied();
    let rating = format_rating(
        stats.get("averagerating").copied(),
        stats.get("ratingcount").copied(),
    );
    let repo = repo_link(ext.pointer("/versions/0/properties"))
        .or_else(|| repo_link(ext.get("properties")));
    let identifier = if !publisher_name.is_empty() && !extension_name.is_empty() {
        format!("{publisher_name}.{extension_name}")
    } else {
        item_name.clone()
    };

    let mut md = format!("# {display_name}\n\n");
    if let Some(d) = description.filter(|d| !d.is_empty()) {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Identifier:** {identifier}\n");
    if !publisher_label.is_empty() {
        md += &format!("**Publisher:** {publisher_label}\n");
    }
    if let Some(v) = version.filter(|v| !v.is_empty()) {
        md += &format!("**Version:** {v}\n");
    }
    if let Some(i) = installs {
        md += &format!("**Installs:** {}\n", format_number(i));
    }
    if let Some(r) = rating {
        md += &format!("**Rating:** {r}\n");
    }
    let join = |k: &str| {
        ext.get(k)
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
    };
    if let Some(c) = join("categories") {
        md += &format!("**Categories:** {c}\n");
    }
    if let Some(t) = join("tags") {
        md += &format!("**Tags:** {t}\n");
    }
    if let Some(r) = repo {
        md += &format!("**Repository:** {r}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "vscode-marketplace",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via VS Code Marketplace API".into()],
            ..Default::default()
        },
    )))
}
