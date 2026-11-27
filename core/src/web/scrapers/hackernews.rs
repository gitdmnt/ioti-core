//! Hacker News (omp `web/scrapers/hackernews.ts`) via the Firebase API: items with two levels
//! of comments, and the top/new/best listings.

use std::sync::LazyLock;

use futures::StreamExt;
use futures::future::{BoxFuture, join_all};
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, decode_html_entities,
    format_iso_date_ms, load_page, now_iso, try_parse_json,
};

/// Comment threads rendered at once; each fetches up to 10 replies in parallel.
const HN_CHILD_THREAD_CONCURRENCY: usize = 2;
const API_BASE: &str = "https://hacker-news.firebaseio.com/v0";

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

async fn fetch_item(id: i64, timeout: f64, cx: &WebCx) -> Result<Option<Value>, Aborted> {
    let url = format!("{API_BASE}/item/{id}.json");
    let result = load_page(&url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    Ok(try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()))
}

async fn fetch_items(
    ids: &[i64],
    timeout: f64,
    limit: usize,
    cx: &WebCx,
) -> Result<Vec<Value>, Aborted> {
    let results = join_all(
        ids.iter()
            .take(limit)
            .map(|id| fetch_item(*id, timeout, cx)),
    )
    .await;
    let mut items = Vec::new();
    for item in results {
        if let Some(item) = item?
            && item["deleted"].as_bool() != Some(true)
            && item["dead"].as_bool() != Some(true)
        {
            items.push(item);
        }
    }
    Ok(items)
}

/// Markdown-flavored text of an HN HTML body (story text, comment).
pub fn decode_hn_text(html: &str) -> String {
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<a href="([^"]+)"[^>]*>([^<]*)</a>"#).unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    let s = html
        .replace("<p>", "\n\n")
        .replace("</p>", "")
        .replace("<pre><code>", "\n```\n")
        .replace("</code></pre>", "\n```\n")
        .replace("<code>", "`")
        .replace("</code>", "`")
        .replace("<i>", "*")
        .replace("</i>", "*");
    let s = LINK.replace_all(&s, "[$2]($1)");
    let s = TAG.replace_all(&s, "");
    decode_html_entities(&s).trim().to_string()
}

fn format_timestamp(unix_time: i64) -> String {
    let diff = chrono::Utc::now().timestamp_millis() - unix_time * 1000;
    let hours = diff.div_euclid(1000 * 60 * 60);
    let days = hours.div_euclid(24);
    if days > 7 {
        return format_iso_date_ms(unix_time * 1000);
    }
    if days > 0 {
        return format!("{days}d ago");
    }
    if hours > 0 {
        return format!("{hours}h ago");
    }
    format!("{}m ago", diff.div_euclid(1000 * 60))
}

fn kids(item: &Value) -> Vec<i64> {
    item["kids"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn time(item: &Value) -> i64 {
    item["time"].as_i64().unwrap_or(0)
}

fn non_empty_str<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v[key].as_str().filter(|s| !s.is_empty())
}

fn render_story<'a>(
    item: &'a Value,
    timeout: f64,
    depth: usize,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<String, Aborted>> {
    Box::pin(async move {
        let mut output = String::new();
        if depth == 0 {
            output.push_str(&format!("# {}\n\n", js(&item["title"])));
            if let Some(u) = non_empty_str(item, "url") {
                output.push_str(&format!("**URL:** {u}\n\n"));
            }
            let score = if item["score"].is_null() {
                "0".into()
            } else {
                js(&item["score"])
            };
            output.push_str(&format!(
                "**Posted by:** {} | **Score:** {score} | **Time:** {}",
                js(&item["by"]),
                format_timestamp(time(item))
            ));
            if item["descendants"].as_f64().is_some_and(|n| n != 0.0) {
                output.push_str(&format!(" | **Comments:** {}", js(&item["descendants"])));
            }
            output.push_str("\n\n");
        }
        if let Some(text) = non_empty_str(item, "text") {
            output.push_str(&format!("{}\n\n", decode_hn_text(text)));
        }

        let kid_ids = kids(item);
        if !kid_ids.is_empty() && depth < 2 {
            let top: Vec<i64> = kid_ids
                .into_iter()
                .take(if depth == 0 { 20 } else { 10 })
                .collect();
            let comments = fetch_items(&top, timeout, top.len(), cx).await?;
            if !comments.is_empty() {
                if depth == 0 {
                    output.push_str("---\n\n## Comments\n\n");
                }
                // Child threads are independent: render a couple at a time, stitched in order.
                let child_futures: Vec<BoxFuture<'_, Result<String, Aborted>>> = comments
                    .iter()
                    .map(|comment| {
                        if !kids(comment).is_empty() && depth < 1 {
                            render_story(comment, timeout, depth + 1, cx)
                        } else {
                            Box::pin(async { Ok(String::new()) })
                        }
                    })
                    .collect();
                let child_outputs: Vec<Result<String, Aborted>> =
                    futures::stream::iter(child_futures)
                        .buffered(HN_CHILD_THREAD_CONCURRENCY)
                        .collect()
                        .await;
                let indent = "  ".repeat(depth);
                for (comment, child) in comments.iter().zip(child_outputs) {
                    let child = child?;
                    output.push_str(&format!(
                        "{indent}**{}** ({})",
                        js(&comment["by"]),
                        format_timestamp(time(comment))
                    ));
                    if !comment["score"].is_null() {
                        output.push_str(&format!(" [{}]", js(&comment["score"])));
                    }
                    output.push('\n');
                    if let Some(text) = non_empty_str(comment, "text") {
                        let text = decode_hn_text(text);
                        let lines: Vec<String> =
                            text.split('\n').map(|l| format!("{indent}{l}")).collect();
                        output.push_str(&format!("{}\n\n", lines.join("\n")));
                    }
                    output.push_str(&child);
                }
            }
        }
        Ok(output)
    })
}

async fn render_listing(
    ids: &[i64],
    timeout: f64,
    title: &str,
    cx: &WebCx,
) -> Result<String, Aborted> {
    let mut output = format!("# {title}\n\n");
    let stories = fetch_items(ids, timeout, 20, cx).await?;
    for (i, story) in stories.iter().enumerate() {
        output.push_str(&format!("{}. **{}**\n", i + 1, js(&story["title"])));
        if let Some(u) = non_empty_str(story, "url") {
            output.push_str(&format!("   {u}\n"));
        }
        let score = if story["score"].is_null() {
            "0".into()
        } else {
            js(&story["score"])
        };
        output.push_str(&format!(
            "   {score} points by {} | {}",
            js(&story["by"]),
            format_timestamp(time(story))
        ));
        if story["descendants"].as_f64().is_some_and(|n| n != 0.0) {
            output.push_str(&format!(" | {} comments", js(&story["descendants"])));
        }
        output.push_str(&format!(
            "\n   https://news.ycombinator.com/item?id={}\n\n",
            js(&story["id"])
        ));
    }
    Ok(output)
}

/// `Err(message)` mirrors omp's thrown errors, rendered as an error page.
async fn render(
    parsed: &url::Url,
    timeout: f64,
    cx: &WebCx,
    notes: &mut Vec<String>,
) -> Result<Option<Result<String, String>>, Aborted> {
    let item_id = parsed
        .query_pairs()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.into_owned());
    if let Some(item_id) = item_id {
        let digits: String = item_id
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let item = match digits.parse::<i64>() {
            Ok(id) => fetch_item(id, timeout, cx).await?,
            Err(_) => None,
        };
        let Some(item) = item else {
            return Ok(Some(Err(format!("Failed to fetch item {item_id}"))));
        };
        let content = render_story(&item, timeout, 0, cx).await?;
        notes.push(format!(
            "Fetched HN item {item_id} with top-level comments (depth 2)"
        ));
        return Ok(Some(Ok(content)));
    }
    let (feed, kind, title, note) = match parsed.path() {
        "/" | "/news" => (
            "topstories",
            "top",
            "Hacker News - Top Stories",
            "Fetched top 20 stories from HN front page",
        ),
        "/newest" => (
            "newstories",
            "new",
            "Hacker News - New Stories",
            "Fetched top 20 new stories",
        ),
        "/best" => (
            "beststories",
            "best",
            "Hacker News - Best Stories",
            "Fetched top 20 best stories",
        ),
        _ => return Ok(None),
    };
    let result = load_page(
        &format!("{API_BASE}/{feed}.json"),
        &LoadPageOptions::timeout(timeout),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(Some(Err(format!("Failed to fetch {kind} stories"))));
    }
    let Some(ids) = try_parse_json::<Vec<i64>>(&result.content) else {
        return Ok(Some(Err(format!("Failed to parse {kind} stories"))));
    };
    let content = render_listing(&ids, timeout, title, cx).await?;
    notes.push(note.into());
    Ok(Some(Ok(content)))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed
        .host_str()
        .unwrap_or("")
        .contains("news.ycombinator.com")
    {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let mut notes = Vec::new();
    let md = match render(&parsed, timeout, cx, &mut notes).await? {
        None => return Ok(None),
        Some(Ok(content)) => content,
        Some(Err(msg)) => {
            notes.push(format!("Error: {msg}"));
            format!("# Error fetching Hacker News content\n\n{msg}")
        }
    };
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "hackernews",
            fetched_at: &fetched_at,
            notes,
            ..Default::default()
        },
    )))
}
