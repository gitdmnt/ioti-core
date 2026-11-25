//! Spotify episodes, shows, tracks, albums and playlists from oEmbed plus Open Graph tags,
//! without authentication (omp `web/scrapers/spotify.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_media_duration,
    load_page, now_iso,
};

#[derive(Default)]
struct OEmbed {
    title: Option<String>,
    thumbnail_url: Option<String>,
}

#[derive(Default)]
struct OpenGraph {
    title: Option<String>,
    description: Option<String>,
    image: Option<String>,
    duration: Option<String>,
    album: Option<String>,
    musician: Option<String>,
    artist: Option<String>,
    release_date: Option<String>,
}

fn parse_open_graph(html: &str) -> OpenGraph {
    static META: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<meta\s+(?:property|name)="([^"]+)"\s+content="([^"]*)"[^>]*>"#).unwrap()
    });
    let mut og = OpenGraph::default();
    for c in META.captures_iter(html) {
        let content = Some(c[2].to_string());
        match &c[1] {
            "og:title" => og.title = content,
            "og:description" => og.description = content,
            "og:image" => og.image = content,
            "music:duration" => og.duration = content,
            "music:album" => og.album = content,
            "music:musician" => og.musician = content,
            "music:release_date" => og.release_date = content,
            "twitter:audio:artist_name" => og.artist = content,
            _ => {}
        }
    }
    og
}

fn content_type_of(url: &str) -> Option<&'static str> {
    [
        ("/episode/", "podcast-episode"),
        ("/show/", "podcast-show"),
        ("/track/", "track"),
        ("/album/", "album"),
        ("/playlist/", "playlist"),
    ]
    .into_iter()
    .find(|(p, _)| url.contains(p))
    .map(|(_, t)| t)
}

/// JS `parseInt` → formatted duration.
fn format_duration(seconds: &str) -> Option<String> {
    let t = seconds.trim_start();
    let end = t
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+'))))
        .map_or(t.len(), |(i, _)| i);
    let n: i64 = t[..end].parse().ok()?;
    Some(format_media_duration(n as f64))
}

fn nonempty(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

fn format_output(content_type: &str, oembed: &OEmbed, og: &OpenGraph, url: &str) -> String {
    let mut sections: Vec<String> = Vec::new();
    let title = nonempty(&og.title)
        .or(nonempty(&oembed.title))
        .unwrap_or("Unknown");
    sections.push(format!("# {title}\n"));
    sections.push(format!("**Type**: {content_type}\n"));
    if let Some(d) = nonempty(&og.description) {
        sections.push(format!("**Description**: {d}\n"));
    }
    if content_type == "track" || content_type == "podcast-episode" {
        if let Some(a) = nonempty(&og.artist).or(nonempty(&og.musician)) {
            sections.push(format!("**Artist**: {a}\n"));
        }
        if let Some(a) = nonempty(&og.album) {
            sections.push(format!("**Album**: {a}\n"));
        }
        if let Some(d) = nonempty(&og.duration).and_then(format_duration) {
            sections.push(format!("**Duration**: {d}\n"));
        }
    }
    if content_type == "album"
        && let Some(r) = nonempty(&og.release_date)
    {
        sections.push(format!("**Release Date**: {r}\n"));
    }
    sections.push("\n---\n".into());
    let what = match content_type {
        "playlist" => {
            Some("Playlist details (tracks, creator, follower count) require authentication. ")
        }
        "album" => Some("Track listing and detailed album information require authentication. "),
        "podcast-show" => {
            Some("Episode listing and detailed show information require authentication. ")
        }
        _ => None,
    };
    if let Some(w) = what {
        sections.push(format!(
            "**Note**: {w}Only basic metadata is available without Spotify API credentials.\n"
        ));
    }
    sections.push(format!("**URL**: {url}\n"));
    if let Some(t) = nonempty(&oembed.thumbnail_url) {
        sections.push(format!("**Thumbnail**: {t}\n"));
    } else if let Some(i) = nonempty(&og.image) {
        sections.push(format!("**Image**: {i}\n"));
    }
    sections.join("\n")
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        if !url.contains("open.spotify.com/") {
            return Ok(None);
        }
        let Some(content_type) = content_type_of(url) else {
            return Ok(None);
        };
        let mut notes: Vec<String> = Vec::new();
        let mut oembed = OEmbed::default();
        let mut og = OpenGraph::default();
        let status = |s: Option<u16>| {
            s.filter(|&s| s != 0)
                .map_or("error".to_string(), |s| s.to_string())
        };

        let oembed_url = format!(
            "https://open.spotify.com/oembed?url={}",
            urlencoding::encode(url)
        );
        let r = load_page(&oembed_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
        if r.ok {
            match serde_json::from_str::<Value>(&r.content) {
                Ok(v) => {
                    let get = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
                    oembed = OEmbed {
                        title: get("title"),
                        thumbnail_url: get("thumbnail_url"),
                    };
                    notes.push("Retrieved metadata via Spotify oEmbed API".into());
                }
                Err(e) => notes.push(format!("Failed to fetch oEmbed data: {e}")),
            }
        } else {
            notes.push(format!("oEmbed API returned status {}", status(r.status)));
        }

        let page = load_page(url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
        if page.ok {
            og = parse_open_graph(&page.content);
            notes.push("Parsed Open Graph metadata from page HTML".into());
        } else {
            notes.push(format!(
                "Page fetch returned status {}",
                status(page.status)
            ));
        }

        let output = format_output(content_type, &oembed, &og, url);
        Ok(Some(build_result(
            &output,
            ResultOpts {
                url,
                method: "spotify",
                fetched_at: &now_iso(),
                notes,
                ..Default::default()
            },
        )))
    })
}
