//! PubMed articles via NCBI E-utilities: metadata, abstract, MeSH terms (omp `scrapers/pubmed.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, LoadPageResult, RenderResult, ResultOpts, build_result, load_page,
    now_iso, try_parse_json,
};

const USER_AGENT: &str = concat!("harness/", env!("CARGO_PKG_VERSION"));

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn ncbi_opts(timeout: f64, accept: &str) -> LoadPageOptions {
    LoadPageOptions::timeout(timeout)
        .header("User-Agent", USER_AGENT)
        .header("Accept", accept)
}

/// One retry on failure.
async fn fetch_with_retry(
    url: &str,
    timeout: f64,
    accept_json: bool,
    cx: &WebCx,
) -> Result<LoadPageResult, Aborted> {
    let accept = if accept_json {
        "application/json"
    } else {
        "text/plain, */*;q=0.8"
    };
    let opts = ncbi_opts(timeout, accept);
    let response = load_page(url, &opts, &cx.cancel).await?;
    if response.ok {
        return Ok(response);
    }
    load_page(url, &opts, &cx.cancel).await
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PUBMED_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(\d+)").unwrap());
    static NCBI_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/pubmed/(\d+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    let is_pubmed = host == "pubmed.ncbi.nlm.nih.gov";
    if !is_pubmed && !(host == "ncbi.nlm.nih.gov" && parsed.path().starts_with("/pubmed")) {
        return Ok(None);
    }
    let re: &Regex = if is_pubmed { &PUBMED_PATH } else { &NCBI_PATH };
    let Some(pmid) = re.captures(parsed.path()).map(|c| c[1].to_string()) else {
        return Ok(None);
    };

    let fetched_at = now_iso();
    let mut notes: Vec<String> = Vec::new();
    let fallback = |note: &str| {
        Ok(Some(build_result(
            &format!(
                "# PubMed Article\n\n**PMID:** {pmid}\n\n---\n\n## Abstract\n\nNo abstract available.\n"
            ),
            ResultOpts {
                url,
                method: "pubmed",
                fetched_at: &fetched_at,
                notes: vec![note.to_string()],
                ..Default::default()
            },
        )))
    };

    let summary_url = format!(
        "https://eutils.ncbi.nlm.nih.gov/entrez/eutils/esummary.fcgi?db=pubmed&id={pmid}&retmode=json"
    );
    let summary = fetch_with_retry(&summary_url, timeout, true, cx).await?;
    if !summary.ok {
        return fallback("Failed to fetch PubMed summary metadata");
    }
    let Some(data) = try_parse_json::<Value>(&summary.content).filter(|v| !v.is_null()) else {
        return fallback("Failed to parse PubMed summary metadata");
    };
    let Some(article) = data
        .get("result")
        .and_then(|r| r.get(&pmid))
        .filter(|a| !a.is_null() && *a != &Value::Bool(false))
    else {
        return fallback("PubMed record unavailable from E-utilities summary endpoint");
    };
    let field = |k: &str| {
        article
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };

    let abstract_url = format!(
        "https://eutils.ncbi.nlm.nih.gov/entrez/eutils/efetch.fcgi?db=pubmed&id={pmid}&rettype=abstract&retmode=text"
    );
    let abstract_result = fetch_with_retry(&abstract_url, timeout, false, cx).await?;
    let mut abstract_text = String::new();
    if abstract_result.ok {
        abstract_text = abstract_result.content.trim().to_string();
        notes.push("Fetched abstract via NCBI E-utilities".into());
    }

    let mut doi = String::new();
    let mut pmcid = String::new();
    for id in article
        .get("articleids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let value = id
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match id.get("idtype").and_then(Value::as_str) {
            Some("doi") => doi = value,
            Some("pmc") => pmcid = value,
            _ => {}
        }
    }
    if doi.is_empty()
        && let Some(e) = field("elocationid")
    {
        doi = e.to_string();
    }

    let mut md = format!("# {}\n\n", field("title").unwrap_or("PubMed Article"));
    if let Some(authors) = article
        .get("authors")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let names: Vec<&str> = authors
            .iter()
            .map(|a| a.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        md += &format!("**Authors:** {}\n", names.join(", "));
    }
    if let Some(j) = field("fulljournalname") {
        md += &format!("**Journal:** {j}");
        if let Some(d) = field("pubdate") {
            md += &format!(" ({d})");
        }
        md += "\n";
    }
    let mut citation: Vec<String> = Vec::new();
    if let Some(v) = field("volume") {
        citation.push(format!("Vol {v}"));
    }
    if let Some(i) = field("issue") {
        citation.push(format!("Issue {i}"));
    }
    if let Some(p) = field("pages") {
        citation.push(format!("pp {p}"));
    }
    if !citation.is_empty() {
        md += &format!("**Citation:** {}\n", citation.join(", "));
    }
    md += &format!("**PMID:** {pmid}\n");
    if !doi.is_empty() {
        md += &format!("**DOI:** {doi}\n");
    }
    if !pmcid.is_empty() {
        md += &format!("**PMCID:** {pmcid}\n");
    }
    md += "\n---\n\n";
    if abstract_text.is_empty() {
        md += "## Abstract\n\nNo abstract available.\n";
    } else {
        md += &format!("## Abstract\n\n{abstract_text}\n");
    }

    let mesh_url = format!(
        "https://eutils.ncbi.nlm.nih.gov/entrez/eutils/efetch.fcgi?db=pubmed&id={pmid}&rettype=medline&retmode=text"
    );
    let mesh = load_page(
        &mesh_url,
        &ncbi_opts(timeout.min(5.0), "text/plain, */*;q=0.8"),
        &cx.cancel,
    )
    .await?;
    if mesh.ok {
        let terms: Vec<&str> = mesh
            .content
            .split('\n')
            .filter_map(|l| l.strip_prefix("MH  - "))
            .map(str::trim)
            .collect();
        if !terms.is_empty() {
            md += "\n## MeSH Terms\n\n";
            for t in terms {
                md += &format!("- {t}\n");
            }
            notes.push("Fetched MeSH terms via NCBI E-utilities".into());
        }
    }

    if notes.is_empty() {
        notes.push("Fetched via NCBI E-utilities".into());
    }
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "pubmed",
            fetched_at: &fetched_at,
            notes,
            ..Default::default()
        },
    )))
}
