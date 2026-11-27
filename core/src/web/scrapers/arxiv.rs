//! arXiv papers via the arXiv Atom API (omp `scrapers/arxiv.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;

use super::utils::{convert_with_markit, fetch_binary};
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn text_of(node: roxmltree::Node) -> String {
    node.descendants()
        .filter(|n| n.is_text())
        .filter_map(|n| n.text())
        .collect()
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/(abs|pdf)/(.+?)(?:\.pdf)?$").unwrap());
    static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("arxiv.org") {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let kind = m[1].to_string();
    let paper_id = m[2].to_string();
    let fetched_at = now_iso();
    let mut notes: Vec<String> = Vec::new();

    let api_url = format!("https://export.arxiv.org/api/query?id_list={paper_id}");
    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Ok(doc) = roxmltree::Document::parse(&result.content) else {
        return Ok(None);
    };
    let Some(entry) = doc.descendants().find(|n| n.has_tag_name("entry")) else {
        return Ok(None);
    };
    let child = |name: &str| entry.descendants().find(|n| n.tag_name().name() == name);

    let title = child("title")
        .map(|n| WS.replace_all(text_of(n).trim(), " ").into_owned())
        .filter(|s| !s.is_empty());
    let summary = child("summary")
        .map(|n| text_of(n).trim().to_string())
        .filter(|s| !s.is_empty());
    let authors: Vec<String> = entry
        .descendants()
        .filter(|n| n.tag_name().name() == "author")
        .flat_map(|a| {
            a.descendants()
                .filter(|n| n.tag_name().name() == "name")
                .collect::<Vec<_>>()
        })
        .map(|n| text_of(n).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let published = child("published")
        .map(|n| {
            text_of(n)
                .trim()
                .split('T')
                .next()
                .unwrap_or("")
                .to_string()
        })
        .filter(|s| !s.is_empty());
    let categories: Vec<String> = entry
        .descendants()
        .filter(|n| n.tag_name().name() == "category")
        .filter_map(|c| c.attribute("term"))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let pdf_link = entry
        .descendants()
        .find(|n| n.tag_name().name() == "link" && n.attribute("title") == Some("pdf"))
        .and_then(|n| n.attribute("href"))
        .map(str::to_string);

    let mut md = format!("# {}\n\n", title.as_deref().unwrap_or("arXiv Paper"));
    if !authors.is_empty() {
        md += &format!("**Authors:** {}\n", authors.join(", "));
    }
    if let Some(p) = &published {
        md += &format!("**Published:** {p}\n");
    }
    if !categories.is_empty() {
        md += &format!("**Categories:** {}\n", categories.join(", "));
    }
    md += &format!("**arXiv:** {paper_id}\n\n");
    md += &format!(
        "---\n\n## Abstract\n\n{}\n\n",
        summary.as_deref().unwrap_or("No abstract available.")
    );

    if (kind == "pdf" || parsed.path().contains(".pdf"))
        && let Some(pdf_link) = pdf_link
    {
        notes.push("Fetching PDF for full content...".into());
        if let Ok(pdf) = fetch_binary(&pdf_link, timeout, &cx.cancel).await? {
            let converted = convert_with_markit(&pdf.bytes, ".pdf", timeout, &cx.cancel).await?;
            if converted.ok && converted.content.encode_utf16().count() > 500 {
                md += &format!("---\n\n## Full Paper\n\n{}\n", converted.content);
                notes.push("PDF converted via markit".into());
            }
        }
    }

    if notes.is_empty() {
        notes.push("Fetched via arXiv API".into());
    }
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "arxiv",
            fetched_at: &fetched_at,
            notes,
            ..Default::default()
        },
    )))
}
