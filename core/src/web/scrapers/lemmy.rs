//! Lemmy posts and comments (omp `web/scrapers/lemmy.ts`) via the `/api/v3` API of any instance.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use super::utils::{PlatformProbeCache, is_non_json_api_response};
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

/// Origins known (not) to serve the Lemmy API; skips doomed API calls on non-Lemmy hosts.
static LEMMY_ORIGINS: PlatformProbeCache = PlatformProbeCache::new();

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

fn actor_host(v: &Value) -> Option<String> {
    let actor = v["actor_id"].as_str().filter(|s| !s.is_empty())?;
    url::Url::parse(actor).ok()?.host_str().map(str::to_string)
}

fn format_community(community: &Value) -> String {
    match actor_host(community) {
        Some(host) => format!("!{}@{host}", js(&community["name"])),
        None => format!("!{}", js(&community["name"])),
    }
}

fn format_author(creator: &Value) -> String {
    match actor_host(creator) {
        Some(host) => format!("@{}@{host}", js(&creator["name"])),
        None => js(&creator["name"]),
    }
}

fn indent_block(text: &str, indent: &str) -> String {
    text.split('\n')
        .map(|l| format!("{indent}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_comments(comments: &[Value]) -> String {
    let ids: HashSet<i64> = comments
        .iter()
        .filter_map(|v| v["comment"]["id"].as_i64())
        .collect();
    let mut children: HashMap<i64, Vec<&Value>> = HashMap::new();
    for view in comments {
        let parent = view["comment"]["parent_id"]
            .as_i64()
            .filter(|p| *p != 0 && ids.contains(p))
            .unwrap_or(0);
        children.entry(parent).or_default().push(view);
    }

    fn render_thread(children: &HashMap<i64, Vec<&Value>>, parent: i64, depth: usize) -> String {
        let mut output = String::new();
        for view in children.get(&parent).map(Vec::as_slice).unwrap_or_default() {
            let author = if view["creator"]["name"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                format_author(&view["creator"])
            } else {
                "unknown".into()
            };
            let score = match &view["counts"]["score"] {
                Value::Null => "0".into(),
                v => js(v),
            };
            let content = view["comment"]["content"].as_str().unwrap_or("").trim();
            let indent = "  ".repeat(depth);
            output.push_str(&format!("{indent}- **{author}** · {score} points\n"));
            if !content.is_empty() {
                output.push_str(&format!(
                    "{}\n",
                    indent_block(content, &format!("{indent}  "))
                ));
            }
            // A comment without an id has no children (JS map lookup of undefined).
            if let Some(id) = view["comment"]["id"].as_i64() {
                output.push_str(&render_thread(children, id, depth + 1));
            }
            output.push('\n');
        }
        output
    }

    render_thread(&children, 0, 0).trim().to_string()
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/(post|comment)/(\d+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let kind = m[1].to_string();
    let Ok(id) = m[2].parse::<i64>() else {
        return Ok(None);
    };
    let base_url = parsed.origin().ascii_serialization();
    if LEMMY_ORIGINS.get(&base_url) == Some(false) {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let opts = LoadPageOptions::timeout(timeout);

    let mut post_id = id;
    if kind == "comment" {
        let comment_url = format!("{base_url}/api/v3/comment?id={id}");
        let result = load_page(&comment_url, &opts, &cx.cancel).await?;
        if !result.ok {
            if is_non_json_api_response(&result) {
                LEMMY_ORIGINS.record(&base_url, false);
            }
            return Ok(None);
        }
        let data = try_parse_json::<Value>(&result.content);
        if data.as_ref().is_none_or(Value::is_null) {
            LEMMY_ORIGINS.record(&base_url, false);
        }
        let Some(comment_post_id) = data
            .as_ref()
            .and_then(|d| d["comment_view"]["comment"]["post_id"].as_i64())
            .filter(|p| *p != 0)
        else {
            return Ok(None);
        };
        post_id = comment_post_id;
    }

    let post_url = format!("{base_url}/api/v3/post?id={post_id}");
    let comments_url = format!("{base_url}/api/v3/comment/list?post_id={post_id}");
    let (post_result, comments_result) = futures::join!(
        load_page(&post_url, &opts, &cx.cancel),
        load_page(&comments_url, &opts, &cx.cancel)
    );
    let (post_result, comments_result) = (post_result?, comments_result?);
    if !post_result.ok || !comments_result.ok {
        if !post_result.ok && is_non_json_api_response(&post_result) {
            LEMMY_ORIGINS.record(&base_url, false);
        }
        return Ok(None);
    }

    let post_data = try_parse_json::<Value>(&post_result.content);
    if post_data.as_ref().is_none_or(Value::is_null) {
        LEMMY_ORIGINS.record(&base_url, false);
    }
    let Some(post_view) = post_data
        .as_ref()
        .map(|d| &d["post_view"])
        .filter(|v| v.is_object())
    else {
        return Ok(None);
    };
    // Only negatives gate requests; a positive overwrites a negative a concurrent request recorded.
    LEMMY_ORIGINS.record(&base_url, true);

    let comments_data = try_parse_json::<Value>(&comments_result.content);
    let comments: &[Value] = comments_data
        .as_ref()
        .and_then(|d| d["comments"].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();

    let post = &post_view["post"];
    let mut md = format!("# {}\n\n", js(&post["name"]));
    let score = match &post_view["counts"]["score"] {
        Value::Null => "0".into(),
        v => js(v),
    };
    let comment_count = match &post_view["counts"]["comments"] {
        Value::Null => comments.len().to_string(),
        v => js(v),
    };
    md.push_str(&format!(
        "**Community:** {} · **Author:** {} · **Score:** {score} · **Comments:** {comment_count}\n",
        format_community(&post_view["community"]),
        format_author(&post_view["creator"])
    ));
    if let Some(link) = post["url"].as_str().filter(|s| !s.is_empty()) {
        md.push_str(&format!("**Link:** {link}\n"));
    }
    md.push('\n');
    if let Some(body) = post["body"].as_str().filter(|s| !s.is_empty()) {
        md.push_str(&format!("---\n\n{body}\n\n"));
    }
    if !comments.is_empty() {
        let threaded = render_comments(comments);
        if !threaded.is_empty() {
            md.push_str(&format!("---\n\n## Comments\n\n{threaded}\n"));
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "lemmy-api",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Lemmy API".into()],
            ..Default::default()
        },
    )))
}
