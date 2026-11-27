//! Bluesky posts and profiles via the public AppView XRPC API (omp `web/scrapers/bluesky.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, LoadPageResult, RenderResult, ResultOpts, build_result,
    format_number, load_page, now_iso,
};

const API_BASE: &str = "https://public.api.bsky.app/xrpc";

async fn get_json(url: &str, timeout: f64, cx: &WebCx) -> Result<LoadPageResult, Aborted> {
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    load_page(url, &opts, &cx.cancel).await
}

fn opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("undefined")
}

fn local_time(iso: &str) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.with_timezone(&chrono::Local))
}

/// en-US `toLocaleString` with short month and 2-digit hour/minute: `Jan 5, 2025, 03:04 PM`.
fn post_date(iso: &str) -> String {
    local_time(iso).map_or_else(
        || "Invalid Date".into(),
        |d| d.format("%b %-d, %Y, %I:%M %p").to_string(),
    )
}

fn quote_lines(text: &str) -> String {
    text.split('\n')
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn num(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn format_post(post: &Value, is_quote: bool) -> String {
    let author = post.get("author").cloned().unwrap_or(Value::Null);
    let handle = s(&author, "handle");
    let name = opt(&author, "displayName").unwrap_or(handle);
    let record = post.get("record").cloned().unwrap_or(Value::Null);
    let text = s(&record, "text");
    let date = post_date(s(&record, "createdAt"));

    let mut md = String::new();
    if is_quote {
        md += &format!("> **{name}** (@{handle}) - {date}\n>\n");
        md += &quote_lines(text);
        md += "\n";
    } else {
        md += &format!("**{name}** (@{handle})\n*{date}*\n\n{text}\n");
    }

    if let Some(embed) = post.get("embed").filter(|e| e.is_object()) {
        let ty = s(embed, "$type");
        if ty == "app.bsky.embed.external#view"
            && let Some(ext) = embed.get("external").filter(|e| e.is_object())
        {
            let uri = s(ext, "uri");
            md += &format!("\n📎 [{}]({uri})", opt(ext, "title").unwrap_or(uri));
            if let Some(d) = opt(ext, "description") {
                md += &format!("\n*{d}*");
            }
            md += "\n";
        } else if ty == "app.bsky.embed.images#view"
            && let Some(images) = embed.get("images").and_then(Value::as_array)
        {
            md += &format!("\n🖼️ {} image(s)", images.len());
            for img in images {
                if let Some(alt) = opt(img, "alt") {
                    md += &format!("\n- Alt: \"{alt}\"");
                }
            }
            md += "\n";
        } else if (ty == "app.bsky.embed.record#view"
            || ty == "app.bsky.embed.recordWithMedia#view")
            && let Some(rec) = embed.get("record").filter(|r| r.is_object())
            && let Some(text) = rec.get("value").and_then(|v| opt(v, "text"))
            && let Some(ra) = rec.get("author").filter(|a| a.is_object())
        {
            let rh = s(ra, "handle");
            md += "\n**Quoted post:**\n";
            md += &format!("> **{}** (@{rh})\n", opt(ra, "displayName").unwrap_or(rh));
            md += &quote_lines(text);
            md += "\n";
        }
    }

    if !is_quote {
        let mut stats: Vec<String> = Vec::new();
        for (key, icon) in [
            ("likeCount", "❤️"),
            ("repostCount", "🔁"),
            ("replyCount", "💬"),
            ("quoteCount", "📝"),
        ] {
            let n = num(post, key);
            if n != 0.0 {
                stats.push(format!("{icon} {}", format_number(n)));
            }
        }
        if !stats.is_empty() {
            md += &format!("\n{}\n", stats.join(" • "));
        }
    }
    md
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        let Ok(parsed) = url::Url::parse(url) else {
            return Ok(None);
        };
        if !matches!(parsed.host_str(), Some("bsky.app" | "www.bsky.app")) {
            return Ok(None);
        }
        let fetched_at = now_iso();
        let parts: Vec<&str> = parsed.path().split('/').filter(|p| !p.is_empty()).collect();
        if parts.first() != Some(&"profile") || parts.get(1).is_none() {
            return Ok(None);
        }
        let handle = parts[1];
        let profile_url = format!(
            "{API_BASE}/app.bsky.actor.getProfile?actor={}",
            urlencoding::encode(handle)
        );

        // /profile/{handle}/post/{rkey}
        if parts.get(2) == Some(&"post")
            && let Some(rkey) = parts.get(3)
        {
            // Resolve the handle to a DID first.
            let r = get_json(&profile_url, timeout, cx).await?;
            if !r.ok {
                return Ok(None);
            }
            let Some(did) = serde_json::from_str::<Value>(&r.content)
                .ok()
                .and_then(|v| v.get("did").and_then(Value::as_str).map(str::to_string))
            else {
                return Ok(None);
            };
            let at_uri = format!("at://{did}/app.bsky.feed.post/{rkey}");
            let thread_url = format!(
                "{API_BASE}/app.bsky.feed.getPostThread?uri={}&depth=6&parentHeight=3",
                urlencoding::encode(&at_uri)
            );
            let r = get_json(&thread_url, timeout, cx).await?;
            if !r.ok {
                return Ok(None);
            }
            let Ok(data) = serde_json::from_str::<Value>(&r.content) else {
                return Ok(None);
            };
            let Some(thread) = data.get("thread").filter(|t| t.is_object()) else {
                return Ok(None);
            };
            let Some(post) = thread.get("post").filter(|p| !p.is_null()) else {
                return Ok(None);
            };

            let mut md = String::from("# Bluesky Post\n\n");
            if let Some(parent) = thread.get("parent").and_then(|p| p.get("post")) {
                md += "**Replying to:**\n";
                md += &format_post(parent, true);
                md += "\n---\n\n";
            }
            md += &format_post(post, false);
            if let Some(replies) = thread.get("replies").and_then(Value::as_array)
                && !replies.is_empty()
            {
                md += "\n---\n\n## Replies\n\n";
                for reply in replies.iter().filter_map(|r| r.get("post")).take(10) {
                    md += &format_post(reply, false);
                    md += "\n---\n\n";
                }
            }
            return Ok(Some(build_result(
                &md,
                ResultOpts {
                    url,
                    method: "bluesky-api",
                    fetched_at: &fetched_at,
                    notes: vec![format!("AT URI: {at_uri}")],
                    ..Default::default()
                },
            )));
        }

        // Profile only.
        let r = get_json(&profile_url, timeout, cx).await?;
        if !r.ok {
            return Ok(None);
        }
        let Ok(profile) = serde_json::from_str::<Value>(&r.content) else {
            return Ok(None);
        };
        let phandle = s(&profile, "handle");
        let mut md = format!("# {}\n\n", opt(&profile, "displayName").unwrap_or(phandle));
        md += &format!("**@{phandle}**\n\n");
        if let Some(d) = opt(&profile, "description") {
            md += &format!("{d}\n\n");
        }
        md += "---\n\n";
        md += &format!(
            "- **Followers:** {}\n",
            format_number(num(&profile, "followersCount"))
        );
        md += &format!(
            "- **Following:** {}\n",
            format_number(num(&profile, "followsCount"))
        );
        md += &format!(
            "- **Posts:** {}\n",
            format_number(num(&profile, "postsCount"))
        );
        if let Some(created) = opt(&profile, "createdAt") {
            let joined = local_time(created).map_or_else(
                || "Invalid Date".into(),
                |d| d.format("%B %-d, %Y").to_string(),
            );
            md += &format!("- **Joined:** {joined}\n");
        }
        md += &format!("\n**DID:** `{}`\n", s(&profile, "did"));
        Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                method: "bluesky-api",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via AT Protocol API".into()],
                ..Default::default()
            },
        )))
    })
}
