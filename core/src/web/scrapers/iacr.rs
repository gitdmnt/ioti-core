//! IACR ePrint Archive papers (omp `scrapers/iacr.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use scraper::{ElementRef, Html, Selector};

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

fn sel(s: &str) -> Selector {
    Selector::parse(s).unwrap()
}

fn text(e: ElementRef) -> String {
    e.text().collect()
}

/// Extracted page metadata; `Html` is not `Send`, so it is parsed and dropped before any await.
struct Meta {
    title: Option<String>,
    authors: Vec<String>,
    abstract_: Option<String>,
    keywords: Option<String>,
    pub_date: Option<String>,
}

fn parse_meta(html: &str) -> Meta {
    let doc = Html::parse_document(html);
    let meta = |name: &str| {
        doc.select(&sel(&format!(r#"meta[name="{name}"]"#)))
            .next()
            .and_then(|m| m.value().attr("content"))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let title = doc
        .select(&sel("h3.mb-3"))
        .next()
        .map(|e| text(e).trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| meta("citation_title"));
    let authors = doc
        .select(&sel(r#"meta[name="citation_author"]"#))
        .filter_map(|m| m.value().attr("content"))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let abstract_ = doc
        .select(&sel("h5"))
        .find(|h| text(*h).contains("Abstract"))
        .and_then(|h| h.parent().and_then(ElementRef::wrap))
        .and_then(|p| p.select(&sel("p")).next())
        .map(|p| text(p).trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| meta("description"));
    let keywords = doc
        .select(&sel(".keywords"))
        .next()
        .map(|e| text(e).replacen("Keywords:", "", 1).trim().to_string())
        .filter(|s| !s.is_empty());
    Meta {
        title,
        authors,
        abstract_,
        keywords,
        pub_date: meta("citation_publication_date"),
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/(\d{4})/(\d+)(?:\.pdf)?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("eprint.iacr.org") {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let paper_id = format!("{}/{}", &m[1], &m[2]);
    let fetched_at = now_iso();
    let mut notes: Vec<String> = Vec::new();

    let page_url = format!("https://eprint.iacr.org/{paper_id}");
    let result = load_page(&page_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let meta = parse_meta(&result.content);

    let mut md = format!(
        "# {}\n\n",
        meta.title.as_deref().unwrap_or("IACR ePrint Paper")
    );
    if !meta.authors.is_empty() {
        md += &format!("**Authors:** {}\n", meta.authors.join(", "));
    }
    if let Some(d) = &meta.pub_date {
        md += &format!("**Date:** {d}\n");
    }
    md += &format!("**ePrint:** {paper_id}\n");
    if let Some(k) = &meta.keywords {
        md += &format!("**Keywords:** {k}\n");
    }
    md += &format!(
        "\n---\n\n## Abstract\n\n{}\n\n",
        meta.abstract_
            .as_deref()
            .unwrap_or("No abstract available.")
    );

    if parsed.path().ends_with(".pdf") {
        let pdf_url = format!("https://eprint.iacr.org/{paper_id}.pdf");
        notes.push("Fetching PDF for full content...".into());
        if let Ok(pdf) = fetch_binary(&pdf_url, timeout, &cx.cancel).await? {
            let converted = convert_with_markit(&pdf.bytes, ".pdf", timeout, &cx.cancel).await?;
            if converted.ok && converted.content.encode_utf16().count() > 500 {
                md += &format!("---\n\n## Full Paper\n\n{}\n", converted.content);
                notes.push("PDF converted via markit".into());
            }
        }
    }

    if notes.is_empty() {
        notes.push("Fetched from IACR ePrint Archive".into());
    }
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "iacr",
            fetched_at: &fetched_at,
            notes,
            ..Default::default()
        },
    )))
}
