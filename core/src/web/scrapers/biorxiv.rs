//! bioRxiv / medRxiv preprints via their details API (omp `scrapers/biorxiv.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// Non-empty string field (JS truthiness).
fn field<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static DOI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/content/(10\.\d{4,}/[^\s?#]+)").unwrap());
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"v\d+$").unwrap());
    static FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.full(\.pdf)?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let hostname = parsed.host_str().unwrap_or("").to_lowercase();
    let is_biorxiv = hostname == "www.biorxiv.org" || hostname == "biorxiv.org";
    let is_medrxiv = hostname == "www.medrxiv.org" || hostname == "medrxiv.org";
    if !is_biorxiv && !is_medrxiv {
        return Ok(None);
    }
    let Some(m) = DOI.captures(parsed.path()) else {
        return Ok(None);
    };
    let doi = VERSION.replace(&m[1], "").into_owned();
    let doi = FULL.replace(&doi, "").into_owned();

    let server = if is_biorxiv { "biorxiv" } else { "medrxiv" };
    let api_url = format!("https://api.{server}.org/details/{server}/{doi}/na/json");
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
    let Some(paper) = data
        .get("collection")
        .and_then(Value::as_array)
        .and_then(|c| c.last())
    else {
        return Ok(None);
    };

    let server_name = if is_biorxiv { "bioRxiv" } else { "medRxiv" };
    let paper_doi = field(paper, "biorxiv_doi")
        .or_else(|| field(paper, "medrxiv_doi"))
        .unwrap_or(&doi);

    let mut md = format!(
        "# {}\n\n",
        field(paper, "title").unwrap_or("Untitled Preprint")
    );
    if let Some(a) = field(paper, "authors") {
        md += &format!("**Authors:** {a}\n");
    }
    if let Some(c) = field(paper, "author_corresponding") {
        let mut line = format!("**Corresponding Author:** {c}");
        if let Some(i) = field(paper, "author_corresponding_institution") {
            line += &format!(" ({i})");
        }
        md += &format!("{line}\n");
    }
    for (key, label) in [
        ("date", "Posted"),
        ("category", "Category"),
        ("version", "Version"),
        ("license", "License"),
    ] {
        if let Some(v) = field(paper, key) {
            md += &format!("**{label}:** {v}\n");
        }
    }
    md += &format!("**DOI:** [{paper_doi}](https://doi.org/{paper_doi})\n");
    md += &format!("**Server:** {server_name}\n");
    if let Some(p) = field(paper, "published") {
        md += &format!("\n> **Published in journal:** [{p}](https://doi.org/{p})\n");
    }
    md += &format!(
        "\n---\n\n## Abstract\n\n{}\n",
        field(paper, "abstract").unwrap_or("No abstract available.")
    );
    md += "\n---\n\n## Links\n\n";
    md += &format!("- [View on {server_name}](https://www.{server}.org/content/{paper_doi})\n");
    md += &format!("- [PDF](https://www.{server}.org/content/{paper_doi}.full.pdf)\n");
    if let Some(j) = field(paper, "jatsxml") {
        md += &format!("- [JATS XML]({j})\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: server,
            fetched_at: &now_iso(),
            notes: vec![format!("Fetched via {server_name} API")],
            ..Default::default()
        },
    )))
}
