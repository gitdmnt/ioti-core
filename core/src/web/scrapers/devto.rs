//! dev.to (omp `web/scrapers/devto.ts`) via the public API: tag pages, user profiles, articles.

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date,
    format_number, html_to_basic_markdown, load_page, now_iso,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// JS `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Non-empty string field (JS truthiness).
fn truthy_str<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v[key].as_str().filter(|s| !s.is_empty())
}

/// `tag_list || tags || []` (an empty array is truthy in JS).
fn tags(article: &Value) -> Vec<String> {
    let list = if article["tag_list"].is_array() || article["tag_list"].is_string() {
        &article["tag_list"]
    } else {
        &article["tags"]
    };
    match list {
        Value::Array(a) => a
            .iter()
            .map(|t| {
                t.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| t.to_string())
            })
            .collect(),
        // The single-article endpoint returns `tag_list` as a comma-joined string (omp's
        // `.map` throws on it and drops the article); split it instead.
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn reactions(article: &Value) -> f64 {
    article["positive_reactions_count"]
        .as_f64()
        .or_else(|| article["public_reactions_count"].as_f64())
        .unwrap_or(0.0)
}

fn published(article: &Value) -> String {
    format_iso_date(
        truthy_str(article, "published_at")
            .or_else(|| truthy_str(article, "published_timestamp"))
            .unwrap_or(""),
    )
}

fn hash_tags(tags: &[String]) -> String {
    tags.iter()
        .map(|t| format!("#{t}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn int(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

/// Listing of articles; `with_author` renders the "by" line (tag pages).
fn render_listing(title: &str, articles: &[Value], with_author: bool) -> String {
    let mut md = format!("# {title}\n\n## Recent Articles ({})\n\n", articles.len());
    for article in articles {
        let tags = tags(article);
        let reactions = reactions(article);
        let read_time = article["reading_time_minutes"]
            .as_f64()
            .filter(|n| *n != 0.0)
            .map(|n| format!(" · {} min read", int(n)))
            .unwrap_or_default();
        let react_str = if reactions > 0.0 {
            format!(" · {} reactions", format_number(reactions))
        } else {
            String::new()
        };
        md.push_str(&format!(
            "### {}\n\n",
            article["title"].as_str().unwrap_or("undefined")
        ));
        if with_author {
            let user = &article["user"];
            md.push_str(&format!(
                "by **{}** (@{})",
                truthy_str(user, "name").unwrap_or("Unknown"),
                truthy_str(user, "username").unwrap_or("unknown")
            ));
            md.push_str(&format!("{read_time}{react_str}\n"));
        } else {
            md.push_str(&format!(
                "{}{react_str}\n",
                read_time.get(3..).unwrap_or("")
            ));
        }
        md.push_str(&format!("*{}*\n", published(article)));
        if !tags.is_empty() {
            md.push_str(&format!("Tags: {}\n", hash_tags(&tags)));
        }
        if let Some(d) = truthy_str(article, "description") {
            md.push_str(&format!("\n{d}\n"));
        }
        md.push_str("\n---\n\n");
    }
    md
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("dev.to") {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let opts = LoadPageOptions::timeout(timeout);
    let path_parts: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let done = |md: &str| {
        Some(build_result(
            md,
            ResultOpts {
                url,
                method: "devto",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via dev.to API".into()],
                ..Default::default()
            },
        ))
    };

    // Tag page: /t/{tag}; user profile: /{username}
    let listing = if path_parts.first() == Some(&"t") && path_parts.len() >= 2 {
        let tag = path_parts[1];
        Some((
            format!(
                "https://dev.to/api/articles?tag={}&per_page=20",
                encode_uri_component(tag)
            ),
            format!("dev.to/t/{tag}"),
            true,
        ))
    } else if path_parts.len() == 1 {
        let username = path_parts[0];
        Some((
            format!(
                "https://dev.to/api/articles?username={}&per_page=20",
                encode_uri_component(username)
            ),
            format!("dev.to/{username}"),
            false,
        ))
    } else {
        None
    };
    if let Some((api_url, title, with_author)) = listing {
        let result = load_page(&api_url, &opts, &cx.cancel).await?;
        if !result.ok {
            return Ok(None);
        }
        let Ok(Value::Array(articles)) = serde_json::from_str::<Value>(&result.content) else {
            return Ok(None);
        };
        if articles.is_empty() {
            return Ok(None);
        }
        return Ok(done(&render_listing(&title, &articles, with_author)));
    }

    // Article: /{username}/{slug}
    if path_parts.len() >= 2 {
        let username = path_parts[0];
        let slug = path_parts[1];
        let api_url = format!(
            "https://dev.to/api/articles/{}/{}",
            encode_uri_component(username),
            encode_uri_component(slug)
        );
        let result = load_page(&api_url, &opts, &cx.cancel).await?;
        if !result.ok {
            return Ok(None);
        }
        let Ok(article) = serde_json::from_str::<Value>(&result.content) else {
            return Ok(None);
        };
        let Some(title) = truthy_str(&article, "title") else {
            return Ok(None);
        };
        let tags = tags(&article);
        let reactions = reactions(&article);
        let comments = article["comments_count"].as_f64().unwrap_or(0.0);
        let read_time = article["reading_time_minutes"].as_f64().unwrap_or(0.0);
        let user = &article["user"];

        let mut md = format!("# {title}\n\n");
        md.push_str(&format!(
            "**Author:** {} (@{})\n",
            truthy_str(user, "name").unwrap_or("Unknown"),
            truthy_str(user, "username").unwrap_or(username)
        ));
        md.push_str(&format!("**Published:** {}\n", published(&article)));
        if read_time > 0.0 {
            md.push_str(&format!("**Reading time:** {} min\n", int(read_time)));
        }
        if reactions > 0.0 {
            md.push_str(&format!("**Reactions:** {}\n", format_number(reactions)));
        }
        if comments > 0.0 {
            md.push_str(&format!("**Comments:** {}\n", format_number(comments)));
        }
        if !tags.is_empty() {
            md.push_str(&format!("**Tags:** {}\n", hash_tags(&tags)));
        }
        md.push_str("\n---\n\n");
        if let Some(body) = truthy_str(&article, "body_markdown") {
            md.push_str(body);
        } else if let Some(html) = truthy_str(&article, "body_html") {
            md.push_str(&html_to_basic_markdown(html));
        }
        return Ok(done(&md));
    }
    Ok(None)
}
