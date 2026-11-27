//! Discourse forum topics and posts (omp `web/scrapers/discourse.ts`) via the JSON API
//! (`/t/{id}.json`, `/posts/{id}.json`), on any host, including forums under a base path.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use super::utils::{PlatformProbeCache, is_non_json_api_response};
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date,
    html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

/// Forum bases known (not) to serve the Discourse JSON API; skips doomed API calls elsewhere.
static DISCOURSE_BASES: PlatformProbeCache = PlatformProbeCache::new();

const MAX_POSTS: usize = 20;

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// JS template interpolation of a JSON value.
fn js(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::Null => "undefined".into(),
        other => other.to_string(),
    }
}

fn normalize_base_path(base_path: &str) -> &str {
    if base_path.is_empty() || base_path == "/" {
        return "";
    }
    base_path.strip_suffix('/').unwrap_or(base_path)
}

fn format_author(name: Option<&str>, username: Option<&str>) -> String {
    let name = name.map(str::trim).filter(|s| !s.is_empty());
    let username = username.map(str::trim).filter(|s| !s.is_empty());
    match (name, username) {
        (Some(n), Some(u)) if n != u => format!("{n} (@{u})"),
        (_, Some(u)) => format!("@{u}"),
        (Some(n), None) => n.to_string(),
        (None, None) => "unknown".into(),
    }
}

fn format_category(topic: &Value) -> Option<String> {
    let mut parts = Vec::new();
    let name = topic["category"]["name"]
        .as_str()
        .or_else(|| topic["category_slug"].as_str());
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        parts.push(name.to_string());
    }
    let id = match &topic["category"]["id"] {
        Value::Null => &topic["category_id"],
        v => v,
    };
    if !id.is_null() {
        parts.push(format!("#{}", js(id)));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn format_post_body(post: &Value) -> String {
    if let Some(raw) = post["raw"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return raw.to_string();
    }
    match post["cooked"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(cooked) => html_to_basic_markdown(cooked),
        None => String::new(),
    }
}

/// A parsed JSON body that JS would treat as truthy enough to read fields from.
fn parse_object(content: &str) -> Option<Value> {
    try_parse_json::<Value>(content).filter(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    })
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static TOPIC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(.*?)(?:/t/)(?:[^/]+/)?(\d+)(?:\.json)?(?:/|$)").unwrap());
    static POST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(.*?)(?:/posts/)(\d+)(?:\.json)?(?:/|$)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let path = parsed.path();
    let topic_match = TOPIC.captures(path);
    let post_match = if topic_match.is_some() {
        None
    } else {
        POST.captures(path)
    };
    let base_path = match (&topic_match, &post_match) {
        (Some(m), _) | (None, Some(m)) => m.get(1).map_or("", |g| g.as_str()),
        (None, None) => return Ok(None),
    };
    let base_url = format!(
        "{}{}",
        parsed.origin().ascii_serialization(),
        normalize_base_path(base_path)
    );
    if DISCOURSE_BASES.get(&base_url) == Some(false) {
        return Ok(None);
    }
    let opts = LoadPageOptions::timeout(timeout);

    let mut requested_post: Option<Value> = None;
    let mut topic_id = topic_match.as_ref().map(|m| m[2].to_string());

    if topic_id.is_none()
        && let Some(m) = &post_match
    {
        let post_url = format!("{base_url}/posts/{}.json?include_raw=1", &m[2]);
        let post_result = load_page(&post_url, &opts, &cx.cancel).await?;
        if !post_result.ok {
            if is_non_json_api_response(&post_result) {
                DISCOURSE_BASES.record(&base_url, false);
            }
            return Ok(None);
        }
        let Some(post_data) = parse_object(&post_result.content) else {
            DISCOURSE_BASES.record(&base_url, false);
            return Ok(None);
        };
        let tid = &post_data["topic_id"];
        if tid.is_null() || tid.as_f64() == Some(0.0) || tid.as_str() == Some("") {
            return Ok(None);
        }
        topic_id = Some(js(tid));
        requested_post = Some(post_data);
    }
    let Some(topic_id) = topic_id else {
        return Ok(None);
    };

    let topic_url = format!("{base_url}/t/{topic_id}.json?include_raw=1");
    let topic_result = load_page(&topic_url, &opts, &cx.cancel).await?;
    if !topic_result.ok {
        if is_non_json_api_response(&topic_result) {
            DISCOURSE_BASES.record(&base_url, false);
        }
        return Ok(None);
    }
    let Some(topic) = parse_object(&topic_result.content) else {
        DISCOURSE_BASES.record(&base_url, false);
        return Ok(None);
    };
    let Some(title) = topic["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| topic["fancy_title"].as_str().filter(|s| !s.is_empty()))
    else {
        return Ok(None);
    };
    // Only negatives gate requests; a positive overwrites a negative a concurrent request recorded.
    DISCOURSE_BASES.record(&base_url, true);
    let fetched_at = now_iso();

    let mut posts: Vec<&Value> = topic["post_stream"]["posts"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if let Some(rp) = &requested_post
        && !posts.iter().any(|p| p["id"] == rp["id"])
    {
        posts.insert(0, rp);
    }

    let mut md = format!("# {title}\n\n");
    let mut meta = Vec::new();
    for (key, label) in [
        ("id", "Topic ID"),
        ("posts_count", "Posts"),
        ("views", "Views"),
        ("like_count", "Likes"),
    ] {
        if !topic[key].is_null() {
            meta.push(format!("**{label}:** {}", js(&topic[key])));
        }
    }
    if !meta.is_empty() {
        md.push_str(&format!("{}\n", meta.join(" | ")));
    }
    if let Some(category) = format_category(&topic) {
        md.push_str(&format!("**Category:** {category}\n"));
    }
    if let Some(tags) = topic["tags"].as_array()
        && !tags.is_empty()
    {
        let tags: Vec<String> = tags
            .iter()
            .map(|t| match t {
                // Newer Discourse returns tag objects
                Value::Object(_) => js(&t["name"]),
                v => js(v),
            })
            .collect();
        md.push_str(&format!("**Tags:** {}\n", tags.join(", ")));
    }
    let creator = &topic["details"]["created_by"];
    let created_by = if creator.is_object() {
        format_author(creator["name"].as_str(), creator["username"].as_str())
    } else {
        "unknown".into()
    };
    let created_at = topic["created_at"].as_str().unwrap_or("");
    if created_by != "unknown" || !created_at.is_empty() {
        md.push_str(&format!(
            "**Created by:** {created_by} - {}\n",
            format_iso_date(created_at)
        ));
    }
    md.push('\n');

    let description = match topic["excerpt"].as_str().filter(|s| !s.is_empty()) {
        Some(excerpt) => html_to_basic_markdown(excerpt),
        None => posts
            .first()
            .map(|p| format_post_body(p))
            .unwrap_or_default(),
    };
    if !description.is_empty() {
        md.push_str(&format!("## Description\n\n{description}\n\n"));
    }

    if !posts.is_empty() {
        md.push_str("## Posts\n\n");
        for post in posts.iter().take(MAX_POSTS) {
            let author = format_author(post["name"].as_str(), post["username"].as_str());
            let date = format_iso_date(post["created_at"].as_str().unwrap_or(""));
            let likes = match &post["like_count"] {
                Value::Null => "0".into(),
                v => js(v),
            };
            let content = format_post_body(post);
            let label = match &post["post_number"] {
                Value::Null => format!("Post {}", js(&post["id"])),
                v => format!("Post {}", js(v)),
            };
            md.push_str(&format!(
                "### {label} - {author} - {date} - Likes: {likes}\n\n"
            ));
            if content.is_empty() {
                md.push_str("_No content available._\n\n---\n\n");
            } else {
                md.push_str(&format!("{content}\n\n---\n\n"));
            }
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "discourse-api",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Discourse API".into()],
            ..Default::default()
        },
    )))
}
