//! Firefox add-on pages via the AMO v5 API (omp `web/scrapers/firefox-addons.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number,
    html_to_basic_markdown, load_page, localized_text, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// Push each non-empty string once, preserving order.
fn push_unique(out: &mut Vec<String>, items: Option<&Value>) {
    for item in items.and_then(Value::as_array).into_iter().flatten() {
        if let Some(s) = item.as_str().filter(|s| !s.is_empty())
            && !out.iter().any(|o| o == s)
        {
            out.push(s.to_string());
        }
    }
}

fn normalize_categories(categories: Option<&Value>) -> Vec<String> {
    match categories {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::Object(map)) => {
            let mut out = Vec::new();
            for list in map.values() {
                push_unique(&mut out, Some(list));
            }
            out
        }
        _ => Vec::new(),
    }
}

fn collect_permissions(file: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(file) = file {
        for k in [
            "permissions",
            "host_permissions",
            "optional_permissions",
            "optional_host_permissions",
        ] {
            push_unique(&mut out, file.get(k));
        }
    }
    out
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("addons.mozilla.org") {
        return Ok(None);
    }
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let Some(idx) = segments.iter().position(|s| *s == "addon") else {
        return Ok(None);
    };
    let slug = match segments.get(idx + 1) {
        Some(s) => match urlencoding::decode(s) {
            Ok(s) => s.into_owned(),
            Err(_) => return Ok(None),
        },
        None => String::new(),
    };
    if slug.is_empty() {
        return Ok(None);
    }

    let api_url = format!(
        "https://addons.mozilla.org/api/v5/addons/addon/{}/",
        urlencoding::encode(&slug)
    );
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|d| !d.is_null()) else {
        return Ok(None);
    };

    let fetched_at = now_iso();
    let default_locale = data
        .get("default_locale")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("en-US");
    let loc = |p: &str| {
        data.pointer(p)
            .and_then(|v| localized_text(v, Some(default_locale)))
    };

    let name = loc("/name").unwrap_or_else(|| slug.clone());
    let summary = loc("/summary").filter(|s| !s.is_empty());
    let description = loc("/description")
        .filter(|s| !s.is_empty())
        .map(|d| html_to_basic_markdown(&d))
        .filter(|s| !s.is_empty());

    let authors: Vec<String> = data
        .get("authors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("name").and_then(Value::as_str))
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();

    let rating_avg = data.pointer("/ratings/average").and_then(Value::as_f64);
    let rating_count = data.pointer("/ratings/count").and_then(Value::as_f64);
    let users = data
        .get("average_daily_users")
        .and_then(Value::as_f64)
        .or_else(|| data.get("weekly_downloads").and_then(Value::as_f64));
    let version = data
        .pointer("/current_version/version")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let categories = normalize_categories(data.get("categories"));

    let license_name = loc("/current_version/license/name").or_else(|| {
        data.pointer("/current_version/license/slug")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let license_name = license_name.filter(|s| !s.is_empty());
    let license_url = data
        .pointer("/current_version/license/url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let homepage = loc("/homepage/url")
        .or_else(|| loc("/homepage/outgoing"))
        .filter(|s| !s.is_empty());
    let permissions = collect_permissions(data.pointer("/current_version/file"));

    let mut md = format!("# {name}\n\n");
    if let Some(s) = &summary {
        md += &format!("{s}\n\n");
    }
    if !authors.is_empty() {
        let plural = if authors.len() > 1 { "s" } else { "" };
        md += &format!("**Author{plural}:** {}\n", authors.join(", "));
    }
    if let Some(avg) = rating_avg {
        md += &format!("**Rating:** {avg:.2}");
        if let Some(c) = rating_count {
            md += &format!(" ({} reviews)", format_number(c));
        }
        md += "\n";
    }
    if let Some(u) = users {
        md += &format!("**Users:** {}\n", format_number(u));
    }
    if let Some(v) = version {
        md += &format!("**Version:** {v}\n");
    }
    if !categories.is_empty() {
        md += &format!("**Categories:** {}\n", categories.join(", "));
    }
    match (&license_name, license_url) {
        (Some(n), Some(u)) => md += &format!("**License:** [{n}]({u})\n"),
        (Some(n), None) => md += &format!("**License:** {n}\n"),
        (None, Some(u)) => md += &format!("**License:** {u}\n"),
        (None, None) => {}
    }
    if let Some(h) = &homepage {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(d) = &description {
        md += &format!("\n## Description\n\n{d}\n");
    }
    if !permissions.is_empty() {
        md += &format!("\n## Permissions ({})\n\n", permissions.len());
        for p in permissions.iter().take(40) {
            md += &format!("- {p}\n");
        }
        if permissions.len() > 40 {
            md += &format!("\n[…{} permissions elided…]\n", permissions.len() - 40);
        }
    }

    let final_url = data
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or(&result.final_url);
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(final_url),
            method: "firefox-addons",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Firefox Add-ons API".into()],
            ..Default::default()
        },
    )))
}
