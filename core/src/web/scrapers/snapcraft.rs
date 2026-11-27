//! Snapcraft snaps via the snap store API (omp `web/scrapers/snapcraft.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// `v[k]` unless null/missing (JS `??` operand).
fn nn<'v>(v: Option<&'v Value>, k: &str) -> Option<&'v Value> {
    v?.get(k).filter(|x| !x.is_null())
}

/// JS template interpolation.
fn js(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn format_publisher(publisher: Option<&Value>) -> Option<String> {
    let p = publisher?;
    let display = nn(Some(p), "display-name")
        .or_else(|| nn(Some(p), "username"))
        .or_else(|| nn(Some(p), "id"))
        .filter(|v| truthy(v))?;
    let display = js(display);
    if let Some(user) = nn(Some(p), "username").filter(|v| truthy(v)).map(js)
        && display != user
    {
        return Some(format!("{display} (@{user})"));
    }
    Some(display)
}

fn format_channel_name(channel: Option<&Value>) -> Option<String> {
    let c = channel?;
    let name = nn(Some(c), "name");
    if let Some(n) = name.and_then(Value::as_str).filter(|n| n.contains('/')) {
        return Some(n.to_string());
    }
    let track = nn(Some(c), "track").filter(|v| truthy(v));
    let risk = nn(Some(c), "risk").filter(|v| truthy(v));
    if let (Some(t), Some(r)) = (track, risk) {
        let branch = nn(Some(c), "branch")
            .filter(|v| truthy(v))
            .map(|b| format!("/{}", js(b)))
            .unwrap_or_default();
        return Some(format!("{}/{}{branch}", js(t), js(r)));
    }
    name.map(js)
}

fn pick_version_from_channels(entries: &[Value]) -> Option<String> {
    let version = |e: &Value| nn(Some(e), "version").filter(|v| truthy(v)).map(js);
    entries
        .iter()
        .find(|e| {
            nn(Some(e), "channel")
                .and_then(|c| c.get("risk"))
                .and_then(Value::as_str)
                == Some("stable")
                && version(e).is_some()
        })
        .and_then(version)
        .or_else(|| entries.iter().find_map(version))
}

/// Approximation of JS `localeCompare` (case-insensitive first, then code points).
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static INSTALL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/install/([^/]+)/?$").unwrap());
    static DIRECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/([^/]+)/?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "snapcraft.io" && host != "www.snapcraft.io" {
        return Ok(None);
    }
    let path = parsed.path();
    let Some(m) = INSTALL.captures(path).or_else(|| DIRECT.captures(path)) else {
        return Ok(None);
    };
    let Ok(snap_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!(
        "https://api.snapcraft.io/v2/snaps/info/{}",
        urlencoding::encode(&snap_name)
    );
    let opts = LoadPageOptions::timeout(timeout)
        .header("Accept", "application/json")
        .header("Snap-Device-Series", "16");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let data = Some(&data);
    let snap = nn(data, "snap").or(data);
    let either = |k: &str| nn(snap, k).or_else(|| nn(data, k));

    let name = nn(snap, "title")
        .or_else(|| nn(snap, "name"))
        .or_else(|| nn(data, "name"))
        .map(js)
        .unwrap_or_else(|| snap_name.clone());
    let summary = either("summary");
    let description = either("description");
    let publisher = format_publisher(either("publisher"));
    let confinement = either("confinement").filter(|v| truthy(v));
    let base = either("base").filter(|v| truthy(v));

    let channel_map: &[Value] = nn(data, "channel-map")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut version = either("version").map(js);
    if version.as_deref().is_none_or(str::is_empty) && !channel_map.is_empty() {
        version = pick_version_from_channels(channel_map);
    }

    let downloads = [
        snap.and_then(|s| s.get("downloads")),
        snap.and_then(|s| s.get("download")),
        data.and_then(|d| d.get("downloads")),
        data.and_then(|d| d.get("download")),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_f64)
    .filter(|n| n.is_finite());

    // Insertion-ordered (JS Map): name → (first version, architectures).
    let mut channels: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
    for entry in channel_map {
        let channel = nn(Some(entry), "channel");
        let Some(cname) = format_channel_name(channel).filter(|n| !n.is_empty()) else {
            continue;
        };
        let idx = match channels.iter().position(|(n, _, _)| *n == cname) {
            Some(i) => i,
            None => {
                channels.push((cname, None, Vec::new()));
                channels.len() - 1
            }
        };
        let slot = &mut channels[idx];
        if slot.1.is_none()
            && let Some(v) = nn(Some(entry), "version").filter(|v| truthy(v))
        {
            slot.1 = Some(js(v));
        }
        if let Some(arch) = nn(channel, "architecture").filter(|v| truthy(v)).map(js)
            && !slot.2.contains(&arch)
        {
            slot.2.push(arch);
        }
    }

    let mut md = format!("# {name}\n\n");
    if let Some(s) = summary.filter(|v| truthy(v)) {
        md += &format!("{}\n\n", js(s));
    }
    md += &format!("**Version:** {}", version.as_deref().unwrap_or("unknown"));
    if let Some(c) = confinement {
        md += &format!(" · **Confinement:** {}", js(c));
    }
    if let Some(b) = base {
        md += &format!(" · **Base:** {}", js(b));
    }
    md += "\n";
    if let Some(p) = publisher {
        md += &format!("**Publisher:** {p}\n");
    }
    if let Some(d) = downloads {
        md += &format!("**Downloads:** {}\n", format_number(d));
    }
    md += "\n";

    if !channels.is_empty() {
        md += "## Channels\n\n";
        channels.sort_by(|a, b| locale_compare(&a.0, &b.0));
        for (cname, ver, mut arches) in channels {
            arches.sort();
            let ver = ver.map(|v| format!(": {v}")).unwrap_or_default();
            let arch = if arches.is_empty() {
                String::new()
            } else {
                format!(" ({})", arches.join(", "))
            };
            md += &format!("- {cname}{ver}{arch}\n");
        }
        md += "\n";
    }

    if let Some(d) = description.or(summary).filter(|v| truthy(v)) {
        md += &format!("## Description\n\n{}\n", js(d));
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "snapcraft",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Snapcraft API".into()],
            ..Default::default()
        },
    )))
}
