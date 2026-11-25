//! RAWG game pages via the RAWG API (omp `web/scrapers/rawg.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, html_to_basic_markdown,
    load_page, now_iso, try_parse_json,
};

fn extract_game_slug(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/games/")?;
    let raw = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|s| !s.is_empty())?;
    let slug = urlencoding::decode(raw).ok()?;
    let slug = slug.trim();
    (!slug.is_empty()).then(|| slug.to_string())
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn requires_api_key(game: &Value) -> bool {
    let detail = format!("{} {}", str_of(game, "detail"), str_of(game, "error")).to_lowercase();
    detail.contains("api key") || detail.contains("key is required") || detail.contains("apikey")
}

/// Trimmed, deduplicated names in first-seen order.
fn collect_names<'a>(values: impl Iterator<Item = Option<&'a str>>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for v in values.flatten() {
        let t = v.trim();
        if !t.is_empty() && !names.iter().any(|n| n == t) {
            names.push(t.to_string());
        }
    }
    names
}

fn entries(v: &Value, key: &str) -> Vec<Value> {
    v.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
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
        if !matches!(parsed.host_str(), Some("rawg.io" | "www.rawg.io")) {
            return Ok(None);
        }
        let Some(slug) = extract_game_slug(parsed.path()) else {
            return Ok(None);
        };
        let fetched_at = now_iso();
        let encoded = urlencoding::encode(&slug);
        let api = format!("https://api.rawg.io/api/games/{encoded}");
        let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
        let r = load_page(&api, &opts, &cx.cancel).await?;
        if !r.ok {
            return Ok(None);
        }
        let Some(game) = try_parse_json::<Value>(&r.content).filter(Value::is_object) else {
            return Ok(None);
        };
        if requires_api_key(&game) {
            return Ok(None);
        }

        let name = str_of(&game, "name").trim();
        let title = if name.is_empty() { slug.as_str() } else { name };
        let mut md = format!("# {title}\n\n");
        if let Some(rel) = game
            .get("released")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            md += &format!("**Released:** {rel}\n");
        }
        if let Some(rating) = game.get("rating").and_then(Value::as_f64) {
            md += &format!("**Rating:** {rating:.2} / 5\n");
        }
        let platforms = entries(&game, "platforms");
        let platforms = collect_names(platforms.iter().map(|e| {
            e.get("platform")
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
        }));
        if !platforms.is_empty() {
            md += &format!("**Platforms:** {}\n", platforms.join(", "));
        }
        let genres = entries(&game, "genres");
        let genres = collect_names(genres.iter().map(|e| e.get("name").and_then(Value::as_str)));
        if !genres.is_empty() {
            md += &format!("**Genres:** {}\n", genres.join(", "));
        }
        md += &format!("**RAWG:** https://rawg.io/games/{encoded}\n\n");

        let description = match game
            .get("description_raw")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(raw.trim().to_string()),
            None => game
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|d| html_to_basic_markdown(d).trim().to_string())
                .filter(|s| !s.is_empty()),
        };
        if let Some(d) = description.filter(|d| !d.is_empty()) {
            md += &format!("## Description\n\n{d}\n");
        }
        Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                method: "rawg",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via RAWG API".into()],
                ..Default::default()
            },
        )))
    })
}
