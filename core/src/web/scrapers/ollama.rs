//! Ollama model library pages via the tags API plus page metadata (omp `scrapers/ollama.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::fetch::format_bytes;
use crate::web::http::{
    Aborted, LoadPageOptions, LoadPageResult, RenderResult, ResultOpts, build_result,
    decode_html_entities, load_page, now_iso, try_parse_json,
};

const VALID_HOSTNAMES: [&str; 2] = ["ollama.com", "www.ollama.com"];
const RESERVED_ROOTS: [&str; 16] = [
    "library", "models", "blog", "docs", "download", "cloud", "signin", "signout", "search", "api",
    "terms", "privacy", "license", "settings", "pricing", "account",
];
const TAGS_URL: &str = "https://ollama.com/api/tags";

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn extract_meta_description(html: &str) -> Option<String> {
    static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            r#"(?i)<meta[^>]+name=["']description["'][^>]*content=["']([^"']+)["']"#,
            r#"(?i)<meta[^>]+property=["']og:description["'][^>]*content=["']([^"']+)["']"#,
            r#"(?i)<meta[^>]+property=["']twitter:description["'][^>]*content=["']([^"']+)["']"#,
        ]
        .map(|p| Regex::new(p).unwrap())
    });
    PATTERNS
        .iter()
        .find_map(|p| p.captures(html))
        .map(|c| decode_html_entities(c[1].trim()))
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

fn extract_parameter_sizes(html: &str) -> Vec<String> {
    static SIZE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)x-test-size[^>]*>([^<]+)</span>").unwrap());
    let mut sizes = Vec::new();
    for c in SIZE.captures_iter(html) {
        let raw = c[1].trim();
        if !raw.is_empty() {
            push_unique(&mut sizes, raw.to_uppercase());
        }
    }
    sizes
}

fn extract_tags_from_html(html: &str, base_ref: &str) -> Vec<String> {
    static HREF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)href=["']/library/([^"']+)["']"#).unwrap());
    let mut tags = Vec::new();
    for c in HREF.captures_iter(html) {
        let raw = c[1].trim();
        if raw.is_empty() {
            continue;
        }
        let decoded = decode_html_entities(raw);
        if decoded == base_ref || decoded.starts_with(&format!("{base_ref}:")) {
            push_unique(&mut tags, decoded);
        }
    }
    tags
}

fn build_model_path(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|p| urlencoding::encode(p).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

struct ParsedUrl {
    model_ref: String,
    base_ref: String,
    page_url: String,
    shorthand: bool,
}

fn parse_ollama_url(url: &str) -> Option<ParsedUrl> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    if !VALID_HOSTNAMES.contains(&host) {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    let parts: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let first = *parts.first()?;
    let decode = |s: &str| urlencoding::decode(s).ok().map(|d| d.into_owned());
    let base_of = |s: &str| s.split(':').next().unwrap_or(s).to_string();

    if first == "library" && parts.len() >= 2 {
        let model_ref = decode(parts[1])?;
        let base_ref = base_of(&model_ref);
        let page_url = format!("{origin}/{}", build_model_path(&["library", &base_ref]));
        return Some(ParsedUrl {
            model_ref,
            base_ref,
            page_url,
            shorthand: false,
        });
    }
    let base_root = first.split(':').next().unwrap_or(first);
    if RESERVED_ROOTS.contains(&base_root) {
        return None;
    }
    // Single-segment shorthands share the root namespace with marketing routes; the handler
    // confirms them against the tags index before fetching the page.
    if parts.len() == 1 {
        let model_ref = decode(first)?;
        let base_ref = base_of(&model_ref);
        let page_url = format!("{origin}/{}", build_model_path(&["library", &base_ref]));
        return Some(ParsedUrl {
            model_ref,
            base_ref,
            page_url,
            shorthand: true,
        });
    }
    let namespace = decode(parts[0])?;
    let model = decode(parts[1])?;
    let model_base = base_of(&model);
    Some(ParsedUrl {
        model_ref: format!("{namespace}/{model}"),
        base_ref: format!("{namespace}/{model_base}"),
        page_url: format!("{origin}/{}", build_model_path(&[&namespace, &model_base])),
        shorthand: false,
    })
}

/// `:latest` tags first, then lexicographic (≈ `localeCompare`).
fn sort_tags(mut tags: Vec<String>) -> Vec<String> {
    tags.sort_by(|a, b| {
        let (al, bl) = (a.ends_with(":latest"), b.ends_with(":latest"));
        bl.cmp(&al)
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| a.cmp(b))
    });
    tags
}

fn format_tag_list(tags: &[String], max_items: usize) -> String {
    let formatted = tags
        .iter()
        .take(max_items)
        .map(|t| format!("`{t}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if tags.len() > max_items {
        return format!("{formatted} […{} tags elided…]", tags.len() - max_items);
    }
    formatted
}

fn model_name(m: &Value) -> String {
    m.get("model")
        .filter(|v| !v.is_null())
        .or_else(|| m.get("name").filter(|v| !v.is_null()))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn collect_parameter_sizes(models: &[&Value], html_sizes: &[String]) -> Vec<String> {
    let mut sizes = Vec::new();
    for m in models {
        if let Some(p) = m
            .pointer("/details/parameter_size")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            push_unique(&mut sizes, p.to_uppercase());
        }
    }
    for s in html_sizes {
        push_unique(&mut sizes, s.clone());
    }
    sizes
}

fn match_tags_models<'v>(base_ref: &str, index: Option<&'v [Value]>) -> Vec<&'v Value> {
    let base_lower = base_ref.to_lowercase();
    index
        .unwrap_or(&[])
        .iter()
        .filter(|m| {
            let name = model_name(m).to_lowercase();
            name == base_lower || name.starts_with(&format!("{base_lower}:"))
        })
        .collect()
}

fn parse_tags_index(result: &LoadPageResult) -> Option<Vec<Value>> {
    if !result.ok {
        return None;
    }
    let data = try_parse_json::<Value>(&result.content)?;
    data.get("models")?.as_array().cloned()
}

fn render_ollama_model(
    url: &str,
    p: &ParsedUrl,
    fetched_at: &str,
    tags_ok: bool,
    matching: &[&Value],
    page: &LoadPageResult,
) -> Option<RenderResult> {
    let html = if page.ok { page.content.as_str() } else { "" };
    let description = (!html.is_empty())
        .then(|| extract_meta_description(html))
        .flatten();
    let html_sizes = if html.is_empty() {
        Vec::new()
    } else {
        extract_parameter_sizes(html)
    };
    let html_tags = if html.is_empty() {
        Vec::new()
    } else {
        extract_tags_from_html(html, &p.base_ref)
    };

    if !page.ok && (!tags_ok || matching.is_empty()) {
        return None;
    }

    let tag_ref = p.model_ref.contains(':').then_some(p.model_ref.as_str());
    let selected = tag_ref.and_then(|t| matching.iter().copied().find(|m| model_name(m) == t));

    let mut available = Vec::new();
    for m in matching {
        let n = model_name(m);
        if !n.is_empty() {
            push_unique(&mut available, n);
        }
    }
    let available = sort_tags(available);
    let fallback = sort_tags(html_tags);
    let tags_to_use = if available.is_empty() {
        fallback
    } else {
        available
    };

    let size_models: Vec<&Value> = match selected {
        Some(s) => vec![s],
        None => matching.to_vec(),
    };
    let parameter_sizes = collect_parameter_sizes(&size_models, &html_sizes);

    let sizes: Vec<f64> = matching
        .iter()
        .filter_map(|m| m.get("size").and_then(Value::as_f64))
        .collect();
    let selected_size = selected
        .and_then(|s| s.get("size"))
        .and_then(Value::as_f64)
        .filter(|s| *s != 0.0);
    let size_line = if let Some(s) = selected_size {
        Some(format_bytes(s as usize))
    } else if !sizes.is_empty() {
        let min = sizes.iter().copied().fold(f64::INFINITY, f64::min);
        let max = sizes.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        Some(if min == max {
            format_bytes(min as usize)
        } else {
            format!(
                "{} - {}",
                format_bytes(min as usize),
                format_bytes(max as usize)
            )
        })
    } else {
        None
    };

    let mut md = format!("# {}\n\n", p.base_ref);
    if let Some(d) = description.filter(|d| !d.is_empty()) {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Model:** {}\n", p.base_ref);
    if let Some(t) = tag_ref {
        md += &format!("**Tag:** {t}\n");
    }
    if !parameter_sizes.is_empty() {
        md += &format!("**Parameters:** {}\n", parameter_sizes.join(", "));
    }
    if let Some(s) = size_line {
        let label = if s.contains(" - ") {
            "Size Range"
        } else {
            "Size"
        };
        md += &format!("**{label}:** {s}\n");
    }
    if !tags_to_use.is_empty() {
        md += &format!(
            "**Available Tags:** {}\n",
            format_tag_list(&tags_to_use, 40)
        );
    }

    Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(if page.ok { &page.final_url } else { url }),
            method: "ollama",
            fetched_at,
            notes: vec!["Fetched via Ollama API".into()],
            ..Default::default()
        },
    ))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Some(p) = parse_ollama_url(url) else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let tags_opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let page_opts = LoadPageOptions::timeout(timeout);

    if p.shorthand {
        // Only a parsed index can reject a shorthand; a failed fetch falls through to the page.
        let tags_result = load_page(TAGS_URL, &tags_opts, &cx.cancel).await?;
        let index = parse_tags_index(&tags_result);
        let matching = match_tags_models(&p.base_ref, index.as_deref());
        if index.is_some() && matching.is_empty() {
            return Ok(None);
        }
        // A tagged shorthand names an exact tag; reject one the index does not list.
        let tag_known = !p.model_ref.contains(':') || {
            let tag_ref = p.model_ref.to_lowercase();
            matching
                .iter()
                .any(|m| model_name(m).to_lowercase() == tag_ref)
        };
        if index.is_some() && !tag_known {
            return Ok(None);
        }
        let page = load_page(&p.page_url, &page_opts, &cx.cancel).await?;
        return Ok(render_ollama_model(
            url,
            &p,
            &fetched_at,
            tags_result.ok,
            &matching,
            &page,
        ));
    }

    // Canonical/namespaced URLs fetch tags and page in parallel to keep the timeout budget.
    let (tags_result, page) = tokio::join!(
        load_page(TAGS_URL, &tags_opts, &cx.cancel),
        load_page(&p.page_url, &page_opts, &cx.cancel)
    );
    let (tags_result, page) = (tags_result?, page?);
    let index = parse_tags_index(&tags_result);
    let matching = match_tags_models(&p.base_ref, index.as_deref());
    Ok(render_ollama_model(
        url,
        &p,
        &fetched_at,
        tags_result.ok,
        &matching,
        &page,
    ))
}
