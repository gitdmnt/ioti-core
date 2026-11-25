//! MusicBrainz artists, releases and recordings via the ws/2 API (omp `web/scrapers/musicbrainz.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use super::github::USER_AGENT;
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_media_duration,
    load_page, now_iso, try_parse_json,
};

const MAX_TRACKS: usize = 50;

fn parse_entity(parsed: &url::Url) -> Option<(&'static str, String)> {
    let host = parsed.host_str()?;
    if host != "musicbrainz.org" && host != "www.musicbrainz.org" {
        return None;
    }
    let parts: Vec<&str> = parsed.path().split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let entity = match parts[0] {
        "artist" => "artist",
        "release" => "release",
        "recording" => "recording",
        _ => return None,
    };
    let mbid = parts[1];
    if mbid.len() != 36 || !mbid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    Some((entity, mbid.to_string()))
}

async fn fetch_json(api: &str, timeout: f64, cx: &WebCx) -> Result<Option<Value>, Aborted> {
    let opts = LoadPageOptions::timeout(timeout)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json");
    let r = load_page(api, &opts, &cx.cancel).await?;
    Ok(if r.ok {
        try_parse_json::<Value>(&r.content).filter(Value::is_object)
    } else {
        None
    })
}

fn opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn title(v: &Value) -> &str {
    v.get("title")
        .and_then(Value::as_str)
        .unwrap_or("undefined")
}

fn format_life_span(life: Option<&Value>) -> Option<String> {
    let life = life.filter(|v| v.is_object())?;
    let begin = life
        .get("begin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let end = life
        .get("end")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ended = life.get("ended").and_then(Value::as_bool);
    let state = |e: Option<bool>| if e == Some(true) { "ended" } else { "present" };
    match (begin, end) {
        (Some(b), Some(e)) => Some(format!("{b} - {e}")),
        (Some(b), None) => Some(format!("{b} - {}", state(ended))),
        (None, Some(e)) => Some(format!("? - {e}")),
        (None, None) => ended.map(|e| state(Some(e)).to_string()),
    }
}

fn format_duration_ms(ms: Option<f64>) -> Option<String> {
    let ms = ms.filter(|&m| m > 0.0)?;
    Some(format_media_duration((ms / 1000.0).round()))
}

fn format_track(t: &Value) -> String {
    let rec = t.get("recording");
    let title = opt(t, "title")
        .or_else(|| rec.and_then(|r| opt(r, "title")))
        .unwrap_or("Untitled");
    let length = t
        .get("length")
        .and_then(Value::as_f64)
        .or_else(|| rec.and_then(|r| r.get("length")).and_then(Value::as_f64));
    let number = opt(t, "number").map(str::to_string).or_else(|| {
        t.get("position")
            .filter(|p| p.as_f64().is_some_and(|n| n != 0.0))
            .map(Value::to_string)
    });
    let mut line = match number {
        Some(n) => format!("{n}. {title}"),
        None => format!("- {title}"),
    };
    if let Some(d) = format_duration_ms(length) {
        line += &format!(" ({d})");
    }
    line
}

fn build_artist(a: &Value) -> String {
    let mut md = format!(
        "# {}\n\n",
        a.get("name").and_then(Value::as_str).unwrap_or("undefined")
    );
    let mut meta: Vec<String> = Vec::new();
    if let Some(t) = opt(a, "type") {
        meta.push(format!("**Type**: {t}"));
    }
    if let Some(c) = opt(a, "country") {
        meta.push(format!("**Country**: {c}"));
    }
    if let Some(l) = format_life_span(a.get("life-span")) {
        meta.push(format!("**Life Span**: {l}"));
    }
    if !meta.is_empty() {
        md += &format!("{}\n", meta.join("\n"));
    }
    md
}

fn build_release(r: &Value) -> String {
    let mut md = format!("# {}\n\n", title(r));
    let media: &[Value] = r
        .get("media")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let total = match r.get("track-count").and_then(Value::as_u64) {
        Some(n) => n,
        None => media
            .iter()
            .map(|m| {
                m.get("track-count")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| {
                        m.get("tracks")
                            .and_then(Value::as_array)
                            .map_or(0, |t| t.len() as u64)
                    })
            })
            .sum(),
    };
    if total > 0 {
        md += &format!("**Tracks**: {total}\n\n");
    }
    if !media.is_empty() {
        md += "## Tracks\n\n";
        let include_position = media.len() > 1;
        for medium in media {
            let mut parts: Vec<String> = Vec::new();
            if include_position
                && let Some(p) = medium
                    .get("position")
                    .filter(|p| p.as_f64().is_some_and(|n| n != 0.0))
            {
                parts.push(format!("Disc {p}"));
            }
            if let Some(f) = opt(medium, "format") {
                parts.push(f.to_string());
            }
            if !parts.is_empty() {
                md += &format!("### {}\n\n", parts.join(" - "));
            }
            let tracks: &[Value] = medium
                .get("tracks")
                .and_then(Value::as_array)
                .map_or(&[], Vec::as_slice);
            if !tracks.is_empty() {
                let lines: Vec<String> = tracks.iter().take(MAX_TRACKS).map(format_track).collect();
                md += &format!("{}\n\n", lines.join("\n"));
                if tracks.len() > MAX_TRACKS {
                    md += &format!(
                        "_Showing first {MAX_TRACKS} of {} tracks._\n\n",
                        tracks.len()
                    );
                }
            } else if let Some(n) = medium
                .get("track-count")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
            {
                md += &format!("- {n} tracks (details unavailable)\n\n");
            }
        }
    }
    md
}

fn build_recording(r: &Value) -> String {
    let mut md = format!("# {}\n\n", title(r));
    let mut meta: Vec<String> = Vec::new();
    let names: Vec<&str> = r
        .get("artist-credit")
        .and_then(Value::as_array)
        .map(|credits| {
            credits
                .iter()
                .filter_map(|c| {
                    opt(c, "name").or_else(|| c.get("artist").and_then(|a| opt(a, "name")))
                })
                .collect()
        })
        .unwrap_or_default();
    if !names.is_empty() {
        meta.push(format!("**Artists**: {}", names.join(", ")));
    }
    if let Some(l) = format_duration_ms(r.get("length").and_then(Value::as_f64)) {
        meta.push(format!("**Length**: {l}"));
    }
    if !meta.is_empty() {
        md += &format!("{}\n", meta.join("\n"));
    }
    md
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        let Some((entity, mbid)) = url::Url::parse(url).ok().as_ref().and_then(parse_entity) else {
            return Ok(None);
        };
        let fetched_at = now_iso();
        let (api, build): (String, fn(&Value) -> String) = match entity {
            "artist" => (
                format!("https://musicbrainz.org/ws/2/artist/{mbid}?fmt=json&inc=url-rels"),
                build_artist,
            ),
            "release" => (
                format!("https://musicbrainz.org/ws/2/release/{mbid}?fmt=json&inc=recordings"),
                build_release,
            ),
            _ => (
                format!("https://musicbrainz.org/ws/2/recording/{mbid}?fmt=json"),
                build_recording,
            ),
        };
        let Some(data) = fetch_json(&api, timeout, cx).await? else {
            return Ok(None);
        };
        Ok(Some(build_result(
            &build(&data),
            ResultOpts {
                url,
                method: "musicbrainz-api",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via MusicBrainz API".into()],
                ..Default::default()
            },
        )))
    })
}
