//! Lobste.rs (omp `web/scrapers/lobsters.ts`) via its JSON API: stories with comments,
//! front page, newest, and tag listings.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date, load_page,
    now_iso, try_parse_json,
};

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

fn tags(story: &Value) -> Vec<String> {
    story["tags"]
        .as_array()
        .map(|a| a.iter().map(js).collect())
        .unwrap_or_default()
}

fn non_empty_str<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v[key].as_str().filter(|s| !s.is_empty())
}

/// Render comments recursively, skipping those at `max_depth` or deeper.
fn render_comments(comments: &[Value], max_depth: i64) -> String {
    let mut md = String::new();
    for comment in comments {
        let level = comment["indent_level"].as_i64().unwrap_or(0);
        if level >= max_depth {
            continue;
        }
        let indent = "  ".repeat(level.max(0) as usize);
        md.push_str(&format!(
            "{indent}### {} · {} points\n\n",
            js(&comment["commenting_user"]),
            js(&comment["score"])
        ));
        let body = comment["comment"].as_str().unwrap_or("");
        md.push_str(&format!(
            "{indent}{}\n\n",
            body.split('\n')
                .collect::<Vec<_>>()
                .join(&format!("\n{indent}"))
        ));
        if let Some(children) = comment["comments"].as_array()
            && !children.is_empty()
        {
            md.push_str(&render_comments(children, max_depth));
        }
        md.push_str(&format!("{indent}---\n\n"));
    }
    md
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static STORY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/s/([^/]+)").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/t/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("lobste.rs") {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let opts = LoadPageOptions::timeout(timeout);
    let path = parsed.path();
    let done = |md: &str, json_url: &str| {
        Some(build_result(
            md,
            ResultOpts {
                url,
                final_url: Some(json_url),
                method: "lobsters",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via Lobste.rs JSON API".into()],
                ..Default::default()
            },
        ))
    };

    // Story page: lobste.rs/s/{short_id}/{slug}
    if let Some(m) = STORY.captures(path) {
        let json_url = format!("https://lobste.rs/s/{}.json", &m[1]);
        let result = load_page(&json_url, &opts, &cx.cancel).await?;
        if !result.ok {
            return Ok(None);
        }
        let Some(story) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let tags = tags(&story);
        let mut md = format!("# {}\n\n", js(&story["title"]));
        md.push_str(&format!(
            "**{}** · {} points · {} comments",
            js(&story["submitter_user"]),
            js(&story["score"]),
            js(&story["comment_count"])
        ));
        if !tags.is_empty() {
            md.push_str(&format!(" · [{}]", tags.join(", ")));
        }
        md.push('\n');
        md.push_str(&format!(
            "*{}*\n\n",
            format_iso_date(story["created_at"].as_str().unwrap_or(""))
        ));
        if let Some(d) = non_empty_str(&story, "description") {
            md.push_str(&format!("---\n\n{d}\n\n"));
        } else if let Some(u) = non_empty_str(&story, "url") {
            md.push_str(&format!("**Link:** {u}\n\n"));
        }
        if let Some(comments) = story["comments"].as_array()
            && !comments.is_empty()
        {
            md.push_str("---\n\n## Comments\n\n");
            md.push_str(&render_comments(comments, 5));
        }
        return Ok(done(&md, &json_url));
    }

    // Front page, newest, or tag page
    if path == "/" || path == "/newest" || path.starts_with("/t/") {
        let json_url = match path {
            "/" => "https://lobste.rs/hottest.json".to_string(),
            "/newest" => "https://lobste.rs/newest.json".to_string(),
            _ => match TAG.captures(path) {
                Some(m) => format!("https://lobste.rs/t/{}.json", &m[1]),
                None => return Ok(None),
            },
        };
        let result = load_page(&json_url, &opts, &cx.cancel).await?;
        if !result.ok {
            return Ok(None);
        }
        let Some(Value::Array(stories)) = try_parse_json::<Value>(&result.content) else {
            return Ok(None);
        };
        let title = match path {
            "/" => "Lobste.rs Front Page".to_string(),
            "/newest" => "Lobste.rs Newest".to_string(),
            _ => format!(
                "Lobste.rs Tag: {}",
                path.split('/').nth(2).unwrap_or("undefined")
            ),
        };
        let mut md = format!("# {title}\n\n");
        for story in stories.iter().take(20) {
            md.push_str(&format!(
                "- **{}** ({} pts, {} comments)\n",
                js(&story["title"]),
                js(&story["score"]),
                js(&story["comment_count"])
            ));
            md.push_str(&format!("  by {}", js(&story["submitter_user"])));
            let tags = tags(story);
            if !tags.is_empty() {
                md.push_str(&format!(" · [{}]", tags.join(", ")));
            }
            md.push('\n');
            if let Some(u) = non_empty_str(story, "url") {
                md.push_str(&format!("  {u}\n"));
            }
            md.push_str(&format!(
                "  https://lobste.rs/s/{}\n\n",
                js(&story["short_id"])
            ));
        }
        return Ok(done(&md, &json_url));
    }
    Ok(None)
}
