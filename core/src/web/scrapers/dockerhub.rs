//! Docker Hub repository pages via the v2 API (omp `web/scrapers/dockerhub.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::fetch::format_bytes;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date,
    format_number, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static OFFICIAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/_/([^/]+)").unwrap());
    static REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/r/([^/]+)/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("hub.docker.com") {
        return Ok(None);
    }
    let path = parsed.path();
    let (namespace, repository) = if let Some(m) = OFFICIAL.captures(path) {
        ("library".to_string(), m[1].to_string())
    } else if let Some(m) = REPO.captures(path) {
        (m[1].to_string(), m[2].to_string())
    } else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let repo_url = format!("https://hub.docker.com/v2/repositories/{namespace}/{repository}/");
    let tags_url = format!(
        "https://hub.docker.com/v2/repositories/{namespace}/{repository}/tags/?page_size=10"
    );
    let (repo_opts, tags_opts) = (
        LoadPageOptions::timeout(timeout).header("Accept", "application/json"),
        LoadPageOptions::timeout(timeout.min(10.0)).header("Accept", "application/json"),
    );
    let (repo_res, tags_res) = tokio::join!(
        load_page(&repo_url, &repo_opts, &cx.cancel),
        load_page(&tags_url, &tags_opts, &cx.cancel),
    );
    let (repo_res, tags_res) = (repo_res?, tags_res?);
    if !repo_res.ok {
        return Ok(None);
    }
    let Some(repo) = try_parse_json::<Value>(&repo_res.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };

    let tags: Vec<Value> = if tags_res.ok {
        try_parse_json::<Value>(&tags_res.content)
            .and_then(|t| t.get("results").and_then(Value::as_array).cloned())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let name = repo
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("undefined");
    let full_name = if namespace == "library" {
        name.to_string()
    } else {
        format!("{namespace}/{name}")
    };
    let mut md = format!("# {full_name}\n\n");
    if let Some(d) = repo
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        md += &format!("{d}\n\n");
    }

    let count = |k: &str| repo.get(k).map(|v| v.as_f64().unwrap_or(0.0));
    let truthy = |k: &str| repo.get(k).and_then(Value::as_bool).unwrap_or(false);
    let mut stats = Vec::new();
    if let Some(p) = count("pull_count") {
        stats.push(format!("**Pulls:** {}", format_number(p)));
    }
    if let Some(s) = count("star_count") {
        stats.push(format!("**Stars:** {}", format_number(s)));
    }
    if truthy("is_official") {
        stats.push("**Official Image**".to_string());
    }
    if truthy("is_automated") {
        stats.push("**Automated Build**".to_string());
    }
    if !stats.is_empty() {
        md += &format!("{}\n", stats.join(" · "));
    }
    if let Some(u) = repo
        .get("last_updated")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        md += &format!("**Last Updated:** {}\n", format_iso_date(u));
    }
    md += "\n";

    md += "## Quick Start\n\n";
    md += "```bash\n";
    md += &format!("docker pull {full_name}\n");
    md += "```\n\n";

    if !tags.is_empty() {
        md += "## Recent Tags\n\n";
        md += "| Tag | Size | Architectures | Updated |\n";
        md += "|-----|------|---------------|--------|\n";
        for tag in &tags {
            let size = tag
                .get("full_size")
                .and_then(Value::as_f64)
                .filter(|n| *n != 0.0)
                .map(|n| format_bytes(n as usize))
                .unwrap_or_else(|| "-".into());
            let archs: Vec<&str> = tag
                .get("images")
                .and_then(Value::as_array)
                .map(|imgs| {
                    imgs.iter()
                        .filter_map(|i| i.get("architecture").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let archs = if archs.is_empty() {
                "-".to_string()
            } else {
                archs.join(", ")
            };
            let updated = tag
                .get("last_updated")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(format_iso_date)
                .unwrap_or_else(|| "-".into());
            let tag_name = tag
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("undefined");
            md += &format!("| `{tag_name}` | {size} | {archs} | {updated} |\n");
        }
        md += "\n";
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "dockerhub",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Docker Hub API".into()],
            ..Default::default()
        },
    )))
}
