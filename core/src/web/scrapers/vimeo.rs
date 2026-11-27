//! Vimeo videos via oEmbed plus the player config (omp `web/scrapers/vimeo.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_media_duration,
    load_page, now_iso, try_parse_json,
};

fn extract_video_id(parsed: &url::Url) -> Option<String> {
    let host = parsed.host_str()?;
    let path = parsed.path();
    if host == "player.vimeo.com" {
        let rest = path.strip_prefix("/video/")?;
        let id: String = rest.chars().take_while(char::is_ascii_digit).collect();
        return (!id.is_empty()).then_some(id);
    }
    if host == "vimeo.com" || host == "www.vimeo.com" {
        let last = path.split('/').rfind(|p| !p.is_empty())?;
        if last.bytes().all(|b| b.is_ascii_digit()) {
            return Some(last.to_string());
        }
    }
    None
}

fn js(v: &Value, key: &str) -> String {
    match v.get(key) {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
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
        if !parsed.host_str().unwrap_or("").contains("vimeo.com") {
            return Ok(None);
        }
        let Some(video_id) = extract_video_id(&parsed) else {
            return Ok(None);
        };
        let fetched_at = now_iso();

        // Canonical URL for oEmbed (handles staffpicks and other URL shapes).
        let canonical = format!("https://vimeo.com/{video_id}");
        let oembed_url = format!(
            "https://vimeo.com/api/oembed.json?url={}",
            urlencoding::encode(&canonical)
        );
        let r = load_page(&oembed_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
        if !r.ok {
            return Ok(None);
        }
        let Some(oembed) = try_parse_json::<Value>(&r.content).filter(Value::is_object) else {
            return Ok(None);
        };

        let mut md = format!("# {}\n\n", js(&oembed, "title"));
        md += &format!(
            "**Author:** [{}]({})\n",
            js(&oembed, "author_name"),
            js(&oembed, "author_url")
        );
        let duration = oembed
            .get("duration")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        md += &format!("**Duration:** {}\n", format_media_duration(duration));
        if let Some(d) = opt(&oembed, "upload_date") {
            md += &format!("**Uploaded:** {d}\n");
        }
        md += &format!("**Video ID:** {video_id}\n\n");
        if let Some(d) = opt(&oembed, "description") {
            md += &format!("---\n\n## Description\n\n{d}\n\n");
        }
        md += &format!("---\n\n**Thumbnail:** {}\n", js(&oembed, "thumbnail_url"));

        // Optional quality details from the player config.
        let config_url = format!("https://player.vimeo.com/video/{video_id}/config");
        let cr = load_page(
            &config_url,
            &LoadPageOptions::timeout(timeout.min(5.0)),
            &cx.cancel,
        )
        .await?;
        if cr.ok
            && let Some(config) = try_parse_json::<Value>(&cr.content)
            && let Some(progressive) = config
                .pointer("/request/files/progressive")
                .and_then(Value::as_array)
            && !progressive.is_empty()
        {
            md += "\n**Available Qualities:**\n";
            for q in progressive.iter().take(5) {
                md += &format!(
                    "- {}: {}x{} @ {}fps\n",
                    js(q, "quality"),
                    js(q, "width"),
                    js(q, "height"),
                    js(q, "fps")
                );
            }
        }

        Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                method: "vimeo",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via Vimeo oEmbed API".into()],
                ..Default::default()
            },
        )))
    })
}
