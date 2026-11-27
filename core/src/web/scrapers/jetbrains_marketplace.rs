//! JetBrains Marketplace plugins via the API (omp `web/scrapers/jetbrains-marketplace.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number,
    html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn non_null<'v>(v: &'v Value, k: &str) -> Option<&'v Value> {
    v.get(k).filter(|v| !v.is_null())
}

/// `(value, votes)`; rating may be a number or an object with assorted key names.
fn extract_rating(plugin: &Value) -> (Option<f64>, Option<f64>) {
    let rating_count = non_null(plugin, "ratingCount");
    match plugin.get("rating") {
        Some(Value::Number(n)) => (n.as_f64(), rating_count.and_then(Value::as_f64)),
        Some(r @ Value::Object(_)) => {
            let value = non_null(r, "rating")
                .or_else(|| non_null(r, "value"))
                .or_else(|| non_null(r, "score"));
            let votes = non_null(r, "votes")
                .or_else(|| non_null(r, "totalVotes"))
                .or_else(|| non_null(r, "count"))
                .or(rating_count);
            (value.and_then(Value::as_f64), votes.and_then(Value::as_f64))
        }
        _ => (None, rating_count.and_then(Value::as_f64)),
    }
}

fn format_build_compatibility(update: &Value) -> Option<String> {
    let s = |k: &str| {
        update
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    if let Some(su) = s("sinceUntil") {
        return Some(su.to_string());
    }
    match (s("since"), s("until")) {
        (Some(a), Some(b)) => Some(format!("{a} - {b}")),
        (Some(a), None) => Some(format!("{a}+")),
        _ => None,
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PLUGIN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/plugin/(\d+)(?:-[^/]+)?(?:/|$)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("plugins.jetbrains.com") {
        return Ok(None);
    }
    let Some(m) = PLUGIN.captures(parsed.path()) else {
        return Ok(None);
    };
    let plugin_id = m[1].to_string();
    let fetched_at = now_iso();

    let plugin_url = format!("https://plugins.jetbrains.com/api/plugins/{plugin_id}");
    let updates_url =
        format!("https://plugins.jetbrains.com/api/plugins/{plugin_id}/updates?size=1");
    let opts = LoadPageOptions::timeout(timeout);
    let (plugin_result, updates_result) = tokio::join!(
        load_page(&plugin_url, &opts, &cx.cancel),
        load_page(&updates_url, &opts, &cx.cancel),
    );
    let (plugin_result, updates_result) = (plugin_result?, updates_result?);
    if !plugin_result.ok || !updates_result.ok {
        return Ok(None);
    }
    let (Some(plugin), Some(updates)) = (
        try_parse_json::<Value>(&plugin_result.content),
        try_parse_json::<Value>(&updates_result.content),
    ) else {
        return Ok(None);
    };
    if plugin.is_null() || updates.is_null() {
        return Ok(None);
    }
    let update = updates.get(0).filter(|u| !u.is_null());
    let Some(name) = plugin
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };

    let vendor = plugin.get("vendor");
    let vendor_name = vendor
        .and_then(|v| non_null(v, "name").or_else(|| non_null(v, "publicName")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let description_source = non_null(&plugin, "description")
        .or_else(|| non_null(&plugin, "preview"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let description = if description_source.is_empty() {
        String::new()
    } else {
        html_to_basic_markdown(description_source)
    };
    let tags: Vec<&str> = plugin
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let (rating_value, rating_votes) = extract_rating(&plugin);
    let build_compatibility = update.and_then(format_build_compatibility);

    let mut md = format!("# {name}\n\n");
    if !description.is_empty() {
        md += &format!("{description}\n\n");
    }
    md += &format!("**Plugin ID:** {plugin_id}\n");
    if let Some(v) = vendor_name {
        md += &format!("**Vendor:** {v}\n");
    }
    if let Some(d) = non_null(&plugin, "downloads") {
        md += &format!(
            "**Downloads:** {}\n",
            format_number(d.as_f64().unwrap_or(f64::NAN))
        );
    }
    if let Some(v) = rating_value {
        md += &format!("**Rating:** {v:.2}");
        if let Some(votes) = rating_votes {
            md += &format!(" ({} votes)", format_number(votes));
        }
        md += "\n";
    }
    if !tags.is_empty() {
        md += &format!("**Tags:** {}\n", tags.join(", "));
    }

    if let Some(update) = update {
        let s = |k: &str| {
            update
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        md += "\n## Latest Release\n\n";
        if let Some(v) = s("version") {
            md += &format!("**Version:** {v}\n");
        }
        if let Some(c) = s("channel") {
            md += &format!("**Channel:** {c}\n");
        }
        if let Some(b) = &build_compatibility {
            md += &format!("**Build Compatibility:** {b}\n");
        }
        if let Some(d) = non_null(update, "downloads") {
            md += &format!(
                "**Release Downloads:** {}\n",
                format_number(d.as_f64().unwrap_or(f64::NAN))
            );
        }
    }

    if let Some(compat) = update
        .and_then(|u| u.get("compatibleVersions"))
        .and_then(Value::as_object)
        .filter(|c| !c.is_empty())
    {
        let mut entries: Vec<(&String, &Value)> = compat.iter().collect();
        // Approximates JS localeCompare (case-insensitive first).
        entries.sort_by(|(a, _), (b, _)| {
            a.to_lowercase()
                .cmp(&b.to_lowercase())
                .then_with(|| a.cmp(b))
        });
        md += "\n## IDE Compatibility\n\n";
        for (product, version) in entries {
            let v = version
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| version.to_string());
            md += &format!("- {product}: {v}\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "jetbrains-marketplace",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via JetBrains Marketplace API".into()],
            ..Default::default()
        },
    )))
}
