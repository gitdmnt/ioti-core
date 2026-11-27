//! choosealicense.com license pages via the site's raw GitHub sources (omp `scrapers/choosealicense.ts`).

use std::collections::HashMap;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
};

const ALLOWED_HOSTS: [&str; 2] = ["choosealicense.com", "www.choosealicense.com"];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

enum Yaml {
    Str(String),
    List(Vec<String>),
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

/// kebab-case → camelCase, as pi-utils normalizes frontmatter keys.
fn kebab_to_camel(key: &str) -> String {
    let mut out = String::new();
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek().is_some_and(|n| n.is_ascii_lowercase()) {
            out.push(chars.next().unwrap().to_ascii_uppercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The subset of pi-utils `parseFrontmatter` these files use: top-level `key: scalar` and
/// `key:` followed by `- item` lists (nested maps are skipped).
fn parse_frontmatter(content: &str) -> (HashMap<String, Yaml>, String) {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut fm = HashMap::new();
    if !normalized.starts_with("---") {
        return (fm, normalized);
    }
    let Some(end) = normalized[3..].find("\n---").map(|i| i + 3) else {
        return (fm, normalized);
    };
    let metadata = normalized.get(4..end).unwrap_or("");
    let body = normalized[end + 4..].trim().to_string();

    let mut list_key: Option<String> = None;
    for line in metadata.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t', '-']) {
            let item = line.trim_start();
            if let (Some(key), Some(rest)) = (&list_key, item.strip_prefix('-'))
                && let Some(Yaml::List(items)) = fm.get_mut(key)
            {
                items.push(unquote(rest));
            }
            continue;
        }
        list_key = None;
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = kebab_to_camel(key.trim());
        let value = value.trim();
        if value.is_empty() {
            fm.insert(key.clone(), Yaml::List(Vec::new()));
            list_key = Some(key);
        } else if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            let items = inner
                .split(',')
                .map(unquote)
                .filter(|s| !s.is_empty())
                .collect();
            fm.insert(key, Yaml::List(items));
        } else {
            fm.insert(key, Yaml::Str(unquote(value)));
        }
    }
    (fm, body)
}

fn normalize_list(value: Option<&Yaml>) -> Vec<String> {
    match value {
        Some(Yaml::List(items)) => items
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Yaml::Str(s)) => s
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => Vec::new(),
    }
}

fn format_label(value: &str) -> String {
    static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_]+").unwrap());
    static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    let cleaned = SEP.replace_all(value, " ");
    let cleaned = WS.replace_all(&cleaned, " ");
    let cleaned = cleaned.trim();
    let mut chars = cleaned.chars();
    match chars.next() {
        None => value.to_string(),
        Some(c) => c.to_uppercase().chain(chars).collect(),
    }
}

fn format_section(title: &str, items: &[String]) -> String {
    let mut md = format!("## {title}\n\n");
    if items.is_empty() {
        md += "- None listed\n\n";
        return md;
    }
    for item in items {
        md += &format!("- {}\n", format_label(item));
    }
    md += "\n";
    md
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static LICENSE_PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^/licenses/([^/]+)/?$").unwrap());
    static APPENDIX_PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^/appendix/?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !ALLOWED_HOSTS.contains(&parsed.host_str().unwrap_or("")) {
        return Ok(None);
    }
    let license_match = LICENSE_PATH
        .captures(parsed.path())
        .map(|c| c[1].to_string());
    let is_appendix = APPENDIX_PATH.is_match(parsed.path());
    if license_match.is_none() && !is_appendix {
        return Ok(None);
    }
    let license_slug = match &license_match {
        Some(m) => match urlencoding::decode(m) {
            Ok(s) => s.to_lowercase(),
            Err(_) => return Ok(None),
        },
        None => "appendix".to_string(),
    };
    let raw_url = if license_match.is_some() {
        format!(
            "https://raw.githubusercontent.com/github/choosealicense.com/gh-pages/_licenses/{license_slug}.txt"
        )
    } else {
        "https://raw.githubusercontent.com/github/choosealicense.com/gh-pages/_pages/appendix.md"
            .into()
    };

    let fetched_at = now_iso();
    let result = load_page(
        &raw_url,
        &LoadPageOptions::timeout(timeout).header("Accept", "text/plain"),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    let (fm, body) = parse_frontmatter(&result.content);
    let as_str = |k: &str| match fm.get(k) {
        Some(Yaml::Str(s)) => Some(s.as_str()),
        _ => None,
    };

    let title = as_str("title")
        .map(str::to_string)
        .unwrap_or_else(|| format_label(&license_slug));
    let spdx_id = as_str("spdxId").unwrap_or("Unknown");

    let mut md = format!("# {title}\n\n");
    if let Some(d) = as_str("description").filter(|d| !d.is_empty()) {
        md += &format!("{d}\n\n");
    }
    md += &format!("**SPDX ID:** {spdx_id}\n");
    let source_path = if is_appendix {
        "/appendix".to_string()
    } else {
        format!("/licenses/{license_slug}/")
    };
    md += &format!("**Source:** https://choosealicense.com{source_path}\n\n");
    md += &format_section("Permissions", &normalize_list(fm.get("permissions")));
    md += &format_section("Conditions", &normalize_list(fm.get("conditions")));
    md += &format_section("Limitations", &normalize_list(fm.get("limitations")));

    let license_text = body.trim();
    if !license_text.is_empty() {
        md += &format!("---\n\n## License Text\n\n{license_text}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "choosealicense",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Choose a License".into()],
            ..Default::default()
        },
    )))
}
