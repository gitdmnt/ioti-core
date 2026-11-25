//! Flathub app pages via the Appstream API (omp `web/scrapers/flathub.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date_ms,
    format_number, html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn extract_app_id(pathname: &str) -> Option<String> {
    static DETAILS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/apps/details/([^/]+)/?$").unwrap());
    static APP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/apps/([^/]+)/?$").unwrap());
    let m = DETAILS
        .captures(pathname)
        .or_else(|| APP.captures(pathname))?;
    urlencoding::decode(&m[1]).ok().map(|s| s.into_owned())
}

fn parse_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|n| n.is_finite()),
        Value::String(s) => {
            let cleaned: String = s
                .chars()
                .filter(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if cleaned.is_empty() {
                return None;
            }
            cleaned.parse().ok()
        }
        _ => None,
    }
}

fn normalize_string_list(value: &Value) -> Vec<String> {
    static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[,;\n]+").unwrap());
    match value {
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .collect(),
        Value::String(s) => SEP
            .split(s)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn extract_installs(app: &Value) -> Option<f64> {
    if let Some(n) = app.get("installs").and_then(parse_number) {
        return Some(n);
    }
    app.get("metadata")?
        .as_object()?
        .iter()
        .filter(|(k, _)| k.to_lowercase().contains("install"))
        .find_map(|(_, v)| parse_number(v))
}

fn extract_permissions(app: &Value) -> Vec<String> {
    let mut permissions = app
        .get("permissions")
        .map(normalize_string_list)
        .unwrap_or_default();
    if let Some(meta) = app.get("metadata").and_then(Value::as_object) {
        for (key, value) in meta {
            if !key.to_lowercase().contains("permission") {
                continue;
            }
            let list = normalize_string_list(value);
            if !list.is_empty() {
                permissions.extend(list);
                continue;
            }
            match value {
                Value::String(s) => permissions.push(format!("{key}: {s}")),
                Value::Number(_) | Value::Bool(_) => permissions.push(format!("{key}: {value}")),
                _ => {}
            }
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for p in permissions {
        if !unique.contains(&p) {
            unique.push(p);
        }
    }
    unique
}

/// JS `Number(v)`: missing → NaN, null/blank → 0.
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) if s.trim().is_empty() => 0.0,
        Some(Value::String(s)) => s.trim().parse().unwrap_or(f64::NAN),
        Some(_) => f64::NAN,
    }
}

fn screenshot_area(size: &Value) -> f64 {
    let (w, h) = (js_number(size.get("width")), js_number(size.get("height")));
    if !w.is_finite() || !h.is_finite() {
        return 0.0;
    }
    w * h
}

fn best_screenshot_url(sizes: Option<&Value>) -> Option<&str> {
    let sizes = sizes?.as_array().filter(|a| !a.is_empty())?;
    let mut best = &sizes[0];
    let mut best_area = screenshot_area(best);
    for size in sizes {
        let area = screenshot_area(size);
        if area > best_area {
            best = size;
            best_area = area;
        }
    }
    best.get("src")
        .and_then(Value::as_str)
        .or_else(|| sizes[0].get("src").and_then(Value::as_str))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n+").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "flathub.org" && host != "www.flathub.org" {
        return Ok(None);
    }
    let Some(app_id) = extract_app_id(parsed.path()) else {
        return Ok(None);
    };

    let api_url = format!(
        "https://flathub.org/api/v2/appstream/{}",
        urlencoding::encode(&app_id)
    );
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(app) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };

    let fetched_at = now_iso();
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let truthy = |v: &Value, k: &str| s(v, k).filter(|s| !s.is_empty());
    let id = s(&app, "id");
    let name = s(&app, "name")
        .or_else(|| id.clone())
        .unwrap_or_else(|| app_id.clone());

    let mut md = format!("# {name}\n\n");
    if let Some(sum) = truthy(&app, "summary") {
        md += &format!("{sum}\n\n");
    }
    md += "## Metadata\n\n";
    md += &format!("**App ID:** {}\n", id.as_deref().unwrap_or(&app_id));
    if let Some(dev) = truthy(&app, "developer_name") {
        md += &format!("**Developer:** {dev}\n");
    }
    if let Some(installs) = extract_installs(&app) {
        md += &format!("**Installs:** {}\n", format_number(installs));
    }

    if let Some(cats) = app
        .get("categories")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Categories\n\n";
        for c in cats {
            let c = c
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| c.to_string());
            md += &format!("- {c}\n");
        }
    }

    if let Some(desc) = truthy(&app, "description") {
        let description = html_to_basic_markdown(&desc);
        if !description.is_empty() {
            md += &format!("\n## Description\n\n{description}\n");
        }
    }

    let permissions = extract_permissions(&app);
    if !permissions.is_empty() {
        md += "\n## Permissions\n\n";
        for p in &permissions {
            md += &format!("- {p}\n");
        }
    }

    if let Some(shots) = app
        .get("screenshots")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Screenshots\n\n";
        for shot in shots.iter().take(5) {
            let Some(shot_url) = best_screenshot_url(shot.get("sizes")) else {
                continue;
            };
            let caption = truthy(shot, "caption")
                .map(|c| format!(" - {c}"))
                .unwrap_or_default();
            md += &format!("- {shot_url}{caption}\n");
        }
    }

    if let Some(releases) = app
        .get("releases")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Releases\n\n";
        for release in releases.iter().take(5) {
            let version = s(release, "version").unwrap_or_else(|| "unknown".into());
            let mut line = format!("- **{version}**");
            let date = truthy(release, "timestamp")
                .and_then(|t| {
                    let n = js_number(Some(&Value::String(t))) * 1000.0;
                    n.is_finite().then(|| format_iso_date_ms(n as i64))
                })
                .unwrap_or_default();
            if !date.is_empty() {
                line += &format!(" ({date})");
            }
            if let Some(t) = truthy(release, "type") {
                line += &format!(" · {t}");
            }
            if let Some(u) = truthy(release, "url") {
                line += &format!(" · {u}");
            }
            md += &format!("{line}\n");
            if let Some(d) = truthy(release, "description") {
                let release_desc = NEWLINES
                    .replace_all(&html_to_basic_markdown(&d), " ")
                    .trim()
                    .to_string();
                if !release_desc.is_empty() {
                    md += &format!("  - {release_desc}\n");
                }
            }
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(&result.final_url),
            method: "flathub-appstream",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Flathub Appstream API".into()],
            ..Default::default()
        },
    )))
}
