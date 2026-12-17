//! OWNER: RouterCore. Image generation (`Llm::generate_image`): OpenAI Images API (also xAI and
//! DeepInfra), OpenRouter `/images`, Gemini `generateContent` with image output, the hosted
//! Responses `image_generation` tool carried by a chat model (ChatGPT Codex subscription), and
//! agy's `generate_image` through the Antigravity CLI.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::http::{self, Frames};
use super::{endpoint, with_cancel};
use crate::auth::ResolvedAuth;
use crate::{
    AuthStore, Catalog, GeneratedImage, ImageRequest, ImageResult, Model, RequestMetrics, Usage,
    model_ref,
};

const HOSTED_INSTRUCTIONS: &str = "You are an AI image generator. Generate images based on user descriptions. Focus on creating high-quality, visually appealing images that match the user's request.";

/// Aspect ratios Gemini and OpenRouter accept.
const RATIOS: [(u32, u32); 10] = [
    (1, 1),
    (2, 3),
    (3, 2),
    (3, 4),
    (4, 3),
    (4, 5),
    (5, 4),
    (9, 16),
    (16, 9),
    (21, 9),
];

pub(crate) async fn generate(
    catalog: &Catalog,
    auth: &AuthStore,
    model: &Model,
    req: &ImageRequest,
) -> anyhow::Result<ImageResult> {
    ensure!(
        model.is_image(),
        "{} is not an image model; pick one for the `image` role",
        model_ref(model)
    );
    let started = Instant::now();
    let run = async {
        match model.api.as_str() {
            "openai-images" | "openrouter-images" => images_api(auth, model, req).await,
            "google-generative-ai" => gemini(auth, model, req).await,
            "openai-responses" | "openai-codex-responses" => {
                hosted(catalog, auth, model, req).await
            }
            "antigravity-acp" => {
                crate::antigravity_cli::generate_image(auth, req, aspect_ratio(req.size.as_deref()))
                    .await
            }
            api => bail!("image generation does not support the `{api}` api"),
        }
    };
    let mut out = with_cancel(&req.cancel, run)
        .await
        .ok_or_else(|| anyhow!("aborted"))??;
    ensure!(
        !out.images.is_empty(),
        "{} returned no image{}",
        model_ref(model),
        out.text
            .as_deref()
            .map(|t| format!(": {t}"))
            .unwrap_or_default()
    );
    out.metrics.duration_ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

/// Model and credential headers plus the key: Bearer for OAuth tokens, else `key_header`.
fn headers(model: &Model, auth: &ResolvedAuth, key_header: &str) -> BTreeMap<String, String> {
    let mut h: BTreeMap<String, String> = model
        .headers
        .iter()
        .chain(&auth.headers)
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    match (&auth.bearer, &auth.api_key) {
        (Some(t), _) => {
            h.insert("authorization".into(), format!("Bearer {t}"));
        }
        (None, Some(k)) if key_header == "authorization" => {
            h.insert("authorization".into(), format!("Bearer {k}"));
        }
        (None, Some(k)) => {
            h.insert(key_header.into(), k.clone());
        }
        (None, None) => {}
    }
    h.insert("content-type".into(), "application/json".into());
    h
}

fn base_url(model: &Model, auth: &ResolvedAuth) -> String {
    auth.base_url
        .clone()
        .unwrap_or_else(|| model.base_url.clone())
        .trim_end_matches('/')
        .to_string()
}

/// POSTs JSON and returns the response; HTTP errors carry the status and the body's message.
/// ponytail: no retry on 429/5xx (image calls are rare and slow); the caller sees the error.
async fn post(
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &Value,
    metrics: &mut RequestMetrics,
) -> anyhow::Result<reqwest::Response> {
    // Headers first: `json` then only sets content-type when it is missing (no duplicate value).
    let mut b = http::client().post(url);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let b = b.json(body);
    let resp = b.send().await.context("image request failed")?;
    let status = resp.status();
    metrics.http_status = Some(status.as_u16());
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("image request failed ({status}): {}", error_message(&text));
    }
    Ok(resp)
}

fn error_message(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    v.pointer("/error/message")
        .or_else(|| v.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body.chars().take(500).collect())
}

/// `WIDTHxHEIGHT` of `size`.
fn pixels(size: &str) -> Option<(u32, u32)> {
    let (w, h) = size.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Nearest supported aspect ratio (`W:H`) of a pixel size or ratio; None for "auto" or unset.
fn aspect_ratio(size: Option<&str>) -> Option<String> {
    let s = size?.trim();
    let (w, h) = match s.split_once(':') {
        Some((w, h)) => (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?),
        None => pixels(s)?,
    };
    if w == 0 || h == 0 {
        return None;
    }
    let want = (w as f64 / h as f64).ln();
    let dist = |(x, y): (u32, u32)| ((x as f64 / y as f64).ln() - want).abs();
    let (rw, rh) = RATIOS
        .into_iter()
        .min_by(|a, b| dist(*a).total_cmp(&dist(*b)))?;
    Some(format!("{rw}:{rh}"))
}

/// OpenAI pixel size: pixel sizes pass through, ratios map to the three standard sizes.
fn openai_size(size: Option<&str>) -> Option<String> {
    let s = size?.trim();
    if s.is_empty() || s == "auto" {
        return None;
    }
    if pixels(s).is_some() {
        return Some(s.to_string());
    }
    let (w, h) = s.split_once(':')?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    Some(
        match w.cmp(&h) {
            std::cmp::Ordering::Equal => "1024x1024",
            std::cmp::Ordering::Greater => "1536x1024",
            std::cmp::Ordering::Less => "1024x1536",
        }
        .into(),
    )
}

/// OpenAI Images API (`/images/generations`), and the same shape on OpenRouter (`/images`) and xAI.
async fn images_api(
    store: &AuthStore,
    model: &Model,
    req: &ImageRequest,
) -> anyhow::Result<ImageResult> {
    let auth = store.resolve(model).await?;
    let base = base_url(model, &auth);
    let openrouter = model.api == "openrouter-images";
    let xai = model.provider.starts_with("xai");
    let gpt_image = model.id.starts_with("gpt-image") || model.id.starts_with("chatgpt-image");
    let mut body = json!({
        "model": model.id,
        "prompt": req.prompt,
        "n": req.count.clamp(1, 10),
    });
    if !gpt_image {
        body["response_format"] = json!("b64_json");
    }
    if openrouter || xai {
        if let Some(r) = aspect_ratio(req.size.as_deref()) {
            body["aspect_ratio"] = json!(r);
        }
    } else {
        if let Some(s) = openai_size(req.size.as_deref()) {
            body["size"] = json!(s);
        }
        if let Some(q) = req.quality.as_deref().filter(|q| !q.is_empty()) {
            body["quality"] = json!(q);
        }
    }
    let url = if openrouter {
        format!("{base}/images")
    } else {
        format!("{base}/images/generations")
    };
    let mut metrics = RequestMetrics::default();
    let resp = post(
        &url,
        &headers(model, &auth, "authorization"),
        &body,
        &mut metrics,
    )
    .await?;
    let v: Value = resp.json().await.context("image response is not JSON")?;
    let mut out = decode_images_response(&v).await?;
    if openrouter {
        out.usage.cost.total = v
            .pointer("/usage/cost")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
    }
    out.metrics = metrics;
    Ok(out)
}

async fn decode_images_response(v: &Value) -> anyhow::Result<ImageResult> {
    let data = v
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("image response has no `data`"))?;
    let format_mime = v
        .get("output_format")
        .and_then(Value::as_str)
        .map(|f| format!("image/{}", if f == "jpg" { "jpeg" } else { f }));
    let mut images = Vec::new();
    for item in data {
        if let Some(b64) = item.get("b64_json").and_then(Value::as_str) {
            let data = STANDARD.decode(b64).context("image is not valid base64")?;
            let mime_type = item
                .get("media_type")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| sniff(&data).map(str::to_string))
                .or_else(|| format_mime.clone())
                .unwrap_or_else(|| "image/png".into());
            images.push(GeneratedImage { mime_type, data });
        } else if let Some(url) = item.get("url").and_then(Value::as_str) {
            images.push(fetch_url(url).await?);
        }
    }
    Ok(ImageResult {
        images,
        usage: usage(v.get("usage"), "input_tokens", "output_tokens"),
        ..Default::default()
    })
}

async fn fetch_url(url: &str) -> anyhow::Result<GeneratedImage> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, b64) = rest
            .split_once(',')
            .ok_or_else(|| anyhow!("bad data URL"))?;
        let data = STANDARD.decode(b64).context("image is not valid base64")?;
        let mime_type = meta.split(';').next().unwrap_or("image/png").to_string();
        return Ok(GeneratedImage { mime_type, data });
    }
    let resp = http::client()
        .get(url)
        .send()
        .await
        .context("download image")?;
    ensure!(
        resp.status().is_success(),
        "download image failed ({})",
        resp.status()
    );
    let header = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let data = resp.bytes().await.context("download image")?.to_vec();
    let mime_type = sniff(&data)
        .map(str::to_string)
        .or(header)
        .unwrap_or_else(|| "image/png".into());
    Ok(GeneratedImage { mime_type, data })
}

fn usage(v: Option<&Value>, input: &str, output: &str) -> Usage {
    let n = |k: &str| {
        v.and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Usage {
        input: n(input),
        output: n(output),
        ..Default::default()
    }
}

/// Mime type from the file's magic number.
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    Some(match data {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        _ => return None,
    })
}

/// Gemini `generateContent` with `responseModalities: [IMAGE]` (API key or Google OAuth).
async fn gemini(
    store: &AuthStore,
    model: &Model,
    req: &ImageRequest,
) -> anyhow::Result<ImageResult> {
    let auth = store.resolve(model).await?;
    let base = base_url(model, &auth);
    let mut config = json!({ "responseModalities": ["IMAGE"] });
    if let Some(r) = aspect_ratio(req.size.as_deref()) {
        config["imageConfig"] = json!({ "aspectRatio": r });
    }
    if req.count > 1 {
        config["candidateCount"] = json!(req.count.min(10));
    }
    let body = json!({
        "contents": [{ "role": "user", "parts": [{ "text": req.prompt }] }],
        "generationConfig": config,
    });
    let url = format!("{base}/models/{}:generateContent", model.id);
    let mut metrics = RequestMetrics::default();
    let resp = post(
        &url,
        &headers(model, &auth, "x-goog-api-key"),
        &body,
        &mut metrics,
    )
    .await?;
    let v: Value = resp.json().await.context("image response is not JSON")?;
    let mut out = decode_gemini(&v)?;
    out.metrics = metrics;
    Ok(out)
}

fn decode_gemini(v: &Value) -> anyhow::Result<ImageResult> {
    let mut images = Vec::new();
    let mut texts = Vec::new();
    let parts = v
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.pointer("/content/parts").and_then(Value::as_array))
        .flatten();
    for part in parts {
        if let Some(t) = part.get("text").and_then(Value::as_str) {
            texts.push(t.to_string());
        }
        if let Some(d) = part.get("inlineData") {
            let b64 = d.get("data").and_then(Value::as_str).unwrap_or_default();
            let data = STANDARD.decode(b64).context("image is not valid base64")?;
            let mime_type = d
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("image/png")
                .to_string();
            images.push(GeneratedImage { mime_type, data });
        }
    }
    let text = texts.join("\n").trim().to_string();
    let metadata = v.get("usageMetadata");
    let mut token_usage = usage(metadata, "promptTokenCount", "candidatesTokenCount");
    let n = |key: &str| {
        metadata
            .and_then(|v| v.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    token_usage.cache_read = n("cachedContentTokenCount").min(token_usage.input);
    token_usage.input -= token_usage.cache_read;
    token_usage.output = token_usage.output.saturating_add(n("thoughtsTokenCount"));
    Ok(ImageResult {
        images,
        text: (!text.is_empty()).then_some(text),
        usage: token_usage,
        ..Default::default()
    })
}

/// Cheapest chat model of `provider` that carries the hosted `image_generation` tool.
fn carrier(catalog: &Catalog, provider: &str) -> Option<Model> {
    catalog
        .all()
        .into_iter()
        .filter(|m| m.provider == provider && !m.is_image() && catalog.compat(m).hosted_image)
        .min_by(|a, b| a.cost.input.total_cmp(&b.cost.input))
}

/// Hosted Responses `image_generation` tool, one request per image. The Codex backend ignores `size`
/// and picks its own image model, so the shape is spelled out in the prompt.
async fn hosted(
    catalog: &Catalog,
    store: &AuthStore,
    model: &Model,
    req: &ImageRequest,
) -> anyhow::Result<ImageResult> {
    let carrier = carrier(catalog, &model.provider).ok_or_else(|| {
        anyhow!(
            "no chat model of {} can carry the image tool",
            model.provider
        )
    })?;
    let auth = store.resolve(&carrier).await?;
    let compat = catalog.compat(&carrier);
    let target = endpoint::target(&carrier, &compat, &auth).map_err(|e| anyhow!(e))?;
    let codex = carrier.api == "openai-codex-responses";
    let size = openai_size(req.size.as_deref());
    let mut tool = json!({ "type": "image_generation", "output_format": "png" });
    if let Some(s) = &size {
        tool["size"] = json!(s);
    }
    if !codex {
        tool["model"] = json!(model.id);
    }
    let prompt = match (codex, size.as_deref().and_then(pixels)) {
        (true, Some((w, h))) => {
            let shape = match w.cmp(&h) {
                std::cmp::Ordering::Equal => "square",
                std::cmp::Ordering::Greater => "landscape",
                std::cmp::Ordering::Less => "portrait",
            };
            format!(
                "{}\n\nOutput format: {shape} image, {w}x{h} pixels.",
                req.prompt
            )
        }
        _ => req.prompt.clone(),
    };
    let body = json!({
        "model": compat.request_model_id.as_deref().unwrap_or(&carrier.id),
        "instructions": HOSTED_INSTRUCTIONS,
        "input": [{ "role": "user", "content": [{ "type": "input_text", "text": prompt }] }],
        "tools": [tool],
        "tool_choice": { "type": "image_generation" },
        "store": false,
        "stream": true,
    });
    let mut out = ImageResult::default();
    for _ in 0..req.count.clamp(1, 10) {
        let resp = post(&target.url, &target.headers, &body, &mut out.metrics).await?;
        let one = decode_hosted(Frames::new(resp, false)).await?;
        out.images.extend(one.images);
        out.usage.input += one.usage.input;
        out.usage.output += one.usage.output;
        out.text = one.text.or(out.text);
        out.model = one.model.or(out.model);
    }
    Ok(out)
}

async fn decode_hosted(mut frames: Frames) -> anyhow::Result<ImageResult> {
    let mut items: Vec<Value> = Vec::new();
    let mut completed: Option<Value> = None;
    while let Some(frame) = frames.next().await {
        let frame = frame.map_err(|e| anyhow!(e))?;
        let Ok(ev) = serde_json::from_str::<Value>(&frame.data) else {
            continue;
        };
        match ev.get("type").and_then(Value::as_str).unwrap_or_default() {
            "error" => bail!(
                "image request failed: {}",
                ev.pointer("/error/message")
                    .or_else(|| ev.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            ),
            "response.failed" => bail!(
                "image request failed: {}",
                ev.pointer("/response/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            ),
            "response.output_item.done" => items.extend(ev.get("item").cloned()),
            "response.completed" | "response.done" => completed = ev.get("response").cloned(),
            _ => {}
        }
    }
    let response = completed.unwrap_or(Value::Null);
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .filter(|o| !o.is_empty())
        .cloned()
        .unwrap_or(items);
    let mut out = ImageResult {
        usage: usage(response.get("usage"), "input_tokens", "output_tokens"),
        model: response
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|t| t.get("type").and_then(Value::as_str) == Some("image_generation"))
            .and_then(|t| t.get("model"))
            .and_then(Value::as_str)
            .map(str::to_string),
        ..Default::default()
    };
    let mut texts = Vec::new();
    for item in &output {
        match item.get("type").and_then(Value::as_str) {
            Some("image_generation_call") => {
                if let Some(b64) = item.get("result").and_then(Value::as_str) {
                    let data = STANDARD.decode(b64).context("image is not valid base64")?;
                    let mime_type = sniff(&data).unwrap_or("image/png").to_string();
                    out.images.push(GeneratedImage { mime_type, data });
                }
            }
            Some("message") => {
                let parts = item.get("content").and_then(Value::as_array);
                for part in parts.into_iter().flatten() {
                    if let Some(t) = part
                        .get("text")
                        .or_else(|| part.get("refusal"))
                        .and_then(Value::as_str)
                    {
                        texts.push(t.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let text = texts.join("\n").trim().to_string();
    out.text = (!text.is_empty()).then_some(text);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_image_usage_includes_thoughts_and_separates_cached_input() {
        let out = decode_gemini(&json!({
            "usageMetadata": {
                "promptTokenCount": 100,
                "cachedContentTokenCount": 40,
                "candidatesTokenCount": 20,
                "thoughtsTokenCount": 30
            }
        }))
        .unwrap();
        assert_eq!(
            (out.usage.input, out.usage.cache_read, out.usage.output),
            (60, 40, 50)
        );
    }
}
