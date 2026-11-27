//! Discogs releases and masters via the Discogs API (omp `web/scrapers/discogs.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use super::github::USER_AGENT;
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

fn opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn strs(v: &Value, key: &str) -> Vec<String> {
    arr(v, key)
        .iter()
        .map(|x| {
            x.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| x.to_string())
        })
        .collect()
}

/// JS truthiness of a number field, rendered.
fn truthy_num(v: &Value, key: &str) -> Option<String> {
    let n = v.get(key)?;
    match n.as_f64() {
        Some(f) if f != 0.0 => Some(n.to_string()),
        _ => None,
    }
}

/// Artist names honoring name variations (`anv`) and join phrases.
fn format_artists(artists: &[Value]) -> String {
    if artists.is_empty() {
        return "Unknown Artist".into();
    }
    static TRAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[,&]\s*$").unwrap());
    let joined: String = artists
        .iter()
        .map(|a| {
            let name = opt(a, "anv").or(opt(a, "name")).unwrap_or("");
            match opt(a, "join") {
                Some(j) => format!("{name} {j} "),
                None => name.to_string(),
            }
        })
        .collect();
    TRAIL.replace(&joined, "").trim().to_string()
}

fn format_track(t: &Value) -> String {
    let mut line = match opt(t, "position") {
        Some(p) => format!("{p}. "),
        None => "- ".into(),
    };
    line += t
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("undefined");
    if let Some(d) = opt(t, "duration") {
        line += &format!(" ({d})");
    }
    let artists = arr(t, "artists");
    if !artists.is_empty() {
        line += &format!(" - {}", format_artists(artists));
    }
    line
}

/// Credits grouped by role, in first-seen role order.
fn format_credits(extra: &[Value]) -> String {
    let mut by_role: Vec<(String, Vec<String>)> = Vec::new();
    for a in extra {
        let role = opt(a, "role").unwrap_or("Other").to_string();
        let name = opt(a, "anv").or(opt(a, "name")).unwrap_or("").to_string();
        match by_role.iter_mut().find(|(r, _)| *r == role) {
            Some((_, names)) => names.push(name),
            None => by_role.push((role, vec![name])),
        }
    }
    by_role
        .iter()
        .map(|(role, names)| format!("- **{role}**: {}", names.join(", ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `2× LP Album, Reissue + CD`.
fn format_formats(formats: &[Value]) -> String {
    formats
        .iter()
        .map(|f| {
            let mut parts: Vec<String> = Vec::new();
            if let Some(q) = opt(f, "qty")
                && q.trim().parse::<i64>().is_ok_and(|n| n > 1)
            {
                parts.push(format!("{q}×"));
            }
            parts.push(
                f.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("undefined")
                    .into(),
            );
            let d = strs(f, "descriptions");
            if !d.is_empty() {
                parts.push(d.join(", "));
            }
            parts.join(" ")
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn format_labels(labels: &[Value]) -> String {
    labels
        .iter()
        .map(|l| {
            let name = l.get("name").and_then(Value::as_str).unwrap_or("undefined");
            match opt(l, "catno") {
                Some(c) if c != "none" => format!("{name} ({c})"),
                _ => name.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn title(v: &Value) -> &str {
    v.get("title")
        .and_then(Value::as_str)
        .unwrap_or("undefined")
}

fn push_tracklist(sections: &mut Vec<String>, v: &Value) {
    let tracks = arr(v, "tracklist");
    if !tracks.is_empty() {
        sections.push("## Tracklist\n".into());
        let lines: Vec<String> = tracks.iter().map(format_track).collect();
        sections.push(format!("{}\n", lines.join("\n")));
    }
}

fn push_genres(meta: &mut Vec<String>, v: &Value) {
    let genres = strs(v, "genres");
    if !genres.is_empty() {
        meta.push(format!("**Genre**: {}", genres.join(", ")));
    }
    let styles = strs(v, "styles");
    if !styles.is_empty() {
        meta.push(format!("**Style**: {}", styles.join(", ")));
    }
}

fn build_release_markdown(r: &Value) -> String {
    let mut sections = vec![format!(
        "# {} - {}\n",
        format_artists(arr(r, "artists")),
        title(r)
    )];
    let mut meta: Vec<String> = Vec::new();
    if let Some(y) = truthy_num(r, "year") {
        meta.push(format!("**Year**: {y}"));
    }
    if let Some(c) = opt(r, "country") {
        meta.push(format!("**Country**: {c}"));
    }
    let format = format_formats(arr(r, "formats"));
    if !format.is_empty() {
        meta.push(format!("**Format**: {format}"));
    }
    let labels = format_labels(arr(r, "labels"));
    if !labels.is_empty() {
        meta.push(format!("**Label**: {labels}"));
    }
    push_genres(&mut meta, r);
    if let Some(m) = truthy_num(r, "master_id") {
        meta.push(format!(
            "**Master Release**: [{m}](https://www.discogs.com/master/{m})"
        ));
    }
    if !meta.is_empty() {
        sections.push(format!("{}\n", meta.join("\n")));
    }
    push_tracklist(&mut sections, r);
    let credits = format_credits(arr(r, "extraartists"));
    if !credits.is_empty() {
        sections.push("## Credits\n".into());
        sections.push(format!("{credits}\n"));
    }
    if let Some(n) = opt(r, "notes") {
        sections.push("## Notes\n".into());
        sections.push(format!("{n}\n"));
    }
    sections.join("\n")
}

fn build_master_markdown(m: &Value) -> String {
    let mut sections = vec![
        format!("# {} - {}\n", format_artists(arr(m, "artists")), title(m)),
        "*Master Release*\n".into(),
    ];
    let mut meta: Vec<String> = Vec::new();
    if let Some(y) = truthy_num(m, "year") {
        meta.push(format!("**Year**: {y}"));
    }
    push_genres(&mut meta, m);
    if let Some(r) = truthy_num(m, "main_release") {
        meta.push(format!(
            "**Main Release**: [{r}](https://www.discogs.com/release/{r})"
        ));
    }
    if let Some(n) = m.get("num_for_sale").and_then(Value::as_f64)
        && n > 0.0
    {
        meta.push(format!("**For Sale**: {} copies", m["num_for_sale"]));
        if let Some(p) = m.get("lowest_price").and_then(Value::as_f64) {
            meta.push(format!("**Lowest Price**: ${p:.2}"));
        }
    }
    if !meta.is_empty() {
        sections.push(format!("{}\n", meta.join("\n")));
    }
    push_tracklist(&mut sections, m);
    if let Some(n) = opt(m, "notes") {
        sections.push("## Notes\n".into());
        sections.push(format!("{n}\n"));
    }
    sections.join("\n")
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
        if !parsed.host_str().unwrap_or("").contains("discogs.com") {
            return Ok(None);
        }
        // `/release/{id}` or `/master/{id}`, optionally followed by `-Artist-Title`.
        static RELEASE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/release/(\d+)").unwrap());
        static MASTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/master/(\d+)").unwrap());
        let (is_release, id) = if let Some(c) = RELEASE.captures(parsed.path()) {
            (true, c[1].to_string())
        } else if let Some(c) = MASTER.captures(parsed.path()) {
            (false, c[1].to_string())
        } else {
            return Ok(None);
        };
        let fetched_at = now_iso();
        let api = if is_release {
            format!("https://api.discogs.com/releases/{id}")
        } else {
            format!("https://api.discogs.com/masters/{id}")
        };
        let opts = LoadPageOptions::timeout(timeout)
            .header("Accept", "application/json")
            .header("User-Agent", USER_AGENT);
        let r = load_page(&api, &opts, &cx.cancel).await?;
        if !r.ok {
            return Ok(None);
        }
        let Some(data) = try_parse_json::<Value>(&r.content).filter(Value::is_object) else {
            return Ok(None);
        };
        let md = if is_release {
            build_release_markdown(&data)
        } else {
            build_master_markdown(&data)
        };
        Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                method: "discogs",
                fetched_at: &fetched_at,
                notes: vec![format!(
                    "Fetched via Discogs API ({})",
                    if is_release { "release" } else { "master" }
                )],
                ..Default::default()
            },
        )))
    })
}
