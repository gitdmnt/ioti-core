//! DOI links via the CrossRef works API (omp `scrapers/crossref.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, html_to_basic_markdown,
    load_page, now_iso, try_parse_json,
};

const DOI_HOSTS: [&str; 3] = ["doi.org", "dx.doi.org", "www.doi.org"];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn first_str<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key)
        .and_then(|a| a.get(0))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn format_authors(authors: Option<&Value>) -> Option<String> {
    let names: Vec<String> = authors?
        .as_array()?
        .iter()
        .filter_map(|a| {
            if let Some(n) = a
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(n.to_string());
            }
            let parts: Vec<&str> = ["given", "family"]
                .iter()
                .filter_map(|k| a.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
                .collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        })
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

fn format_date(date: Option<&Value>) -> Option<String> {
    let parts = date?.get("date-parts")?.get(0)?.as_array()?;
    let num = |i: usize| parts.get(i).and_then(Value::as_i64).filter(|n| *n != 0);
    let year = num(0)?;
    let mut out = vec![year.to_string()];
    if let Some(m) = num(1) {
        out.push(format!("{m:02}"));
    }
    if let Some(d) = num(2) {
        out.push(format!("{d:02}"));
    }
    Some(out.join("-"))
}

fn format_abstract(abstract_: Option<&str>) -> Option<String> {
    static JATS_P: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?jats:p[^>]*>").unwrap());
    let a = abstract_.filter(|s| !s.is_empty())?;
    let normalized = JATS_P.replace_all(a, |c: &regex::Captures| {
        if c[0].starts_with("</") {
            "</p>"
        } else {
            "<p>"
        }
        .to_string()
    });
    let md = html_to_basic_markdown(&normalized);
    (!md.trim().is_empty()).then_some(md)
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if !DOI_HOSTS.contains(&host.as_str()) {
        return Ok(None);
    }
    let raw = parsed.path().trim_start_matches('/');
    if raw.is_empty() {
        return Ok(None);
    }
    let Ok(doi) = urlencoding::decode(raw) else {
        return Ok(None);
    };
    let doi = doi.into_owned();

    let fetched_at = now_iso();
    let api_url = format!(
        "https://api.crossref.org/works/{}",
        urlencoding::encode(&doi)
    );
    let result = load_page(
        &api_url,
        &LoadPageOptions::timeout(timeout).header("Accept", "application/json"),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(message) = data.get("message").filter(|m| m.is_object()) else {
        return Ok(None);
    };

    let title = message
        .get("title")
        .and_then(|t| t.get(0))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CrossRef Record");
    let authors = format_authors(message.get("author"));
    let journal = first_str(message, "container-title")
        .or_else(|| first_str(message, "short-container-title"));
    let publisher = message
        .get("publisher")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let published = [
        "published",
        "published-print",
        "published-online",
        "issued",
        "created",
    ]
    .iter()
    .find_map(|k| format_date(message.get(*k)));
    let doi_value = message
        .get("DOI")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&doi);
    let abstract_ = format_abstract(message.get("abstract").and_then(Value::as_str));
    let type_ = message
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|t| t.replace('-', " "));

    let mut md = format!("# {title}\n\n");
    if let Some(a) = &authors {
        md += &format!("**Authors:** {a}\n");
    }
    if let Some(j) = journal {
        md += &format!("**Journal:** {j}\n");
    }
    if let Some(p) = publisher {
        md += &format!("**Publisher:** {p}\n");
    }
    if let Some(p) = &published {
        md += &format!("**Published:** {p}\n");
    }
    md += &format!("**DOI:** {doi_value}\n");
    if let Some(t) = &type_ {
        md += &format!("**Type:** {t}\n");
    }
    md += "\n---\n\n## Abstract\n\n";
    md += abstract_.as_deref().unwrap_or("No abstract available.");
    md += "\n";

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "crossref",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via CrossRef API".into()],
            ..Default::default()
        },
    )))
}
