//! Semantic Scholar papers via the Graph API (omp `scrapers/semantic-scholar.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

const FIELDS: &str = "title,abstract,authors,year,citationCount,referenceCount,fieldsOfStudy,publicationTypes,journal,externalIds,tldr,openAccessPdf";

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn extract_paper_id(url: &str) -> Option<String> {
    static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            Regex::new(r"(?i)semanticscholar\.org/paper/[^/]+/([a-f0-9]{40})").unwrap(),
            Regex::new(r"(?i)semanticscholar\.org/paper/([a-f0-9]{40})").unwrap(),
            Regex::new(r"(?i)api\.semanticscholar\.org/.*/paper/([a-f0-9]{40})").unwrap(),
        ]
    });
    PATTERNS
        .iter()
        .find_map(|p| p.captures(url).map(|c| c[1].to_string()))
}

fn failure(url: &str, final_url: Option<&str>, message: &str, note: &str) -> RenderResult {
    build_result(
        message,
        ResultOpts {
            url,
            final_url,
            method: "semantic-scholar",
            fetched_at: &now_iso(),
            notes: vec![note.into()],
            content_type: Some("text/plain"),
            ..Default::default()
        },
    )
}

fn js_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".into(),
        None => "undefined".into(),
        Some(v) => v.to_string(),
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    if !url.contains("semanticscholar.org") {
        return Ok(None);
    }
    let Some(paper_id) = extract_paper_id(url) else {
        return Ok(Some(failure(
            url,
            None,
            "Failed to extract paper ID from Semantic Scholar URL",
            "Invalid URL format",
        )));
    };

    let api_url =
        format!("https://api.semanticscholar.org/graph/v1/paper/{paper_id}?fields={FIELDS}");
    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok || result.content.is_empty() {
        return Ok(Some(failure(
            url,
            Some(&api_url),
            "Failed to fetch paper from Semantic Scholar API",
            "API request failed",
        )));
    }
    let Some(paper) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(Some(failure(
            url,
            Some(&api_url),
            "Failed to parse response from Semantic Scholar API",
            "JSON parse error",
        )));
    };
    let str_at = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let mut sections: Vec<String> = Vec::new();
    sections.push(format!(
        "# {}",
        str_at(paper.get("title")).as_deref().unwrap_or("Untitled")
    ));
    sections.push(String::new());

    if let Some(authors) = paper
        .get("authors")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let list: Vec<String> = authors
            .iter()
            .map(|a| match a.get("name") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            })
            .collect();
        sections.push(format!("**Authors:** {}", list.join(", ")));
        sections.push(String::new());
    }

    let mut metadata: Vec<String> = Vec::new();
    if let Some(y) = paper
        .get("year")
        .and_then(Value::as_f64)
        .filter(|y| *y != 0.0)
    {
        metadata.push(format!("Year: {y}"));
    }
    if let Some(n) = str_at(paper.pointer("/journal/name")) {
        metadata.push(format!("Venue: {n}"));
    }
    if let Some(c) = paper.get("citationCount") {
        metadata.push(format!(
            "Citations: {}",
            format_number(c.as_f64().unwrap_or(0.0))
        ));
    }
    if let Some(r) = paper.get("referenceCount") {
        metadata.push(format!(
            "References: {}",
            format_number(r.as_f64().unwrap_or(0.0))
        ));
    }
    if !metadata.is_empty() {
        sections.push(metadata.join(" • "));
        sections.push(String::new());
    }

    if let Some(f) = paper
        .get("fieldsOfStudy")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let list: Vec<String> = f.iter().map(|v| js_string(Some(v))).collect();
        sections.push(format!("**Fields:** {}", list.join(", ")));
        sections.push(String::new());
    }

    if let Some(t) = str_at(paper.pointer("/tldr/text")) {
        sections.extend(["## TL;DR".into(), String::new(), t, String::new()]);
    }
    if let Some(a) = str_at(paper.get("abstract")) {
        sections.extend(["## Abstract".into(), String::new(), a, String::new()]);
    }

    let mut links: Vec<String> = Vec::new();
    if let Some(u) = str_at(paper.pointer("/openAccessPdf/url")) {
        links.push(format!("[PDF]({u})"));
    }
    if let Some(a) = str_at(paper.pointer("/externalIds/ArXiv")) {
        links.push(format!("[arXiv](https://arxiv.org/abs/{a})"));
    }
    if let Some(d) = str_at(paper.pointer("/externalIds/DOI")) {
        links.push(format!("[DOI](https://doi.org/{d})"));
    }
    if let Some(p) = str_at(paper.pointer("/externalIds/PubMed")) {
        links.push(format!("[PubMed](https://pubmed.ncbi.nlm.nih.gov/{p}/)"));
    }
    links.push(format!(
        "[Semantic Scholar](https://www.semanticscholar.org/paper/{})",
        js_string(paper.get("paperId"))
    ));
    sections.extend([
        "## Links".into(),
        String::new(),
        links.join(" • "),
        String::new(),
    ]);

    Ok(Some(build_result(
        &sections.join("\n"),
        ResultOpts {
            url,
            final_url: Some(&result.final_url),
            method: "semantic-scholar",
            fetched_at: &now_iso(),
            ..Default::default()
        },
    )))
}
