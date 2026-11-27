//! CISA Known Exploited Vulnerabilities entries via the KEV JSON feed (omp `scrapers/cisa-kev.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

const KEV_FEED_URL: &str =
    "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json";

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static CVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)CVE-\d{4}-\d{4,7}").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let hostname = parsed.host_str().unwrap_or("").to_lowercase();
    if !hostname.ends_with("cisa.gov") {
        return Ok(None);
    }
    if !parsed
        .path()
        .to_lowercase()
        .contains("known-exploited-vulnerabilities")
    {
        return Ok(None);
    }
    let search = parsed.query().map(|q| format!("?{q}")).unwrap_or_default();
    let Some(cve) = CVE.find(parsed.path()).or_else(|| CVE.find(&search)) else {
        return Ok(None);
    };
    let cve_id = cve.as_str().to_uppercase();
    let fetched_at = now_iso();

    let result = load_page(
        KEV_FEED_URL,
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
    let Some(entry) = data
        .get("vulnerabilities")
        .and_then(Value::as_array)
        .and_then(|v| {
            v.iter().find(|e| {
                e.get("cveID")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.to_uppercase() == cve_id)
            })
        })
    else {
        return Ok(None);
    };
    let field = |k: &str| {
        entry
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };

    let mut md = format!("# {}\n\n", field("cveID").unwrap_or(""));
    if let Some(n) = field("vulnerabilityName") {
        md += &format!("{n}\n\n");
    }
    md += "## Metadata\n\n";
    for (key, label) in [
        ("vendorProject", "Vendor"),
        ("product", "Product"),
        ("dateAdded", "Date Added"),
        ("dueDate", "Due Date"),
    ] {
        if let Some(v) = field(key) {
            md += &format!("**{label}:** {v}\n");
        }
    }
    md += "\n";
    if let Some(d) = field("shortDescription") {
        md += &format!("## Description\n\n{d}\n\n");
    }
    if let Some(a) = field("requiredAction") {
        md += &format!("## Required Action\n\n{a}\n\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "cisa-kev",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via CISA KEV feed".into()],
            ..Default::default()
        },
    )))
}
