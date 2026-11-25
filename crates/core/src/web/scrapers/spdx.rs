//! SPDX license pages via the SPDX JSON API (omp `scrapers/spdx.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, html_to_basic_markdown,
    load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn format_yes_no(v: Option<&Value>) -> &'static str {
    match v {
        Some(Value::Bool(true)) => "Yes",
        Some(Value::Bool(false)) => "No",
        _ => "Unknown",
    }
}

/// crossRef URLs by `order`, then seeAlso, de-duplicated keeping first occurrence.
fn collect_cross_references(license: &Value) -> Vec<String> {
    let mut ordered: Vec<(f64, String)> = license
        .get("crossRef")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let url = r
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some((
                r.get("order").and_then(Value::as_f64).unwrap_or(0.0),
                url.to_string(),
            ))
        })
        .collect();
    ordered.sort_by(|a, b| a.0.total_cmp(&b.0));
    let see_also = license
        .get("seeAlso")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut out: Vec<String> = Vec::new();
    for url in ordered.into_iter().map(|(_, u)| u).chain(see_also) {
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^/licenses/([^/]+?)(?:\.html)?/?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "spdx.org" && host != "www.spdx.org" {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(license_id) = urlencoding::decode(&m[1]) else {
        return Ok(None);
    };
    let license_id = license_id.into_owned();
    if license_id.is_empty() {
        return Ok(None);
    }

    let fetched_at = now_iso();
    let api_url = format!(
        "https://spdx.org/licenses/{}.json",
        urlencoding::encode(&license_id)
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
    let Some(license) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let field = |k: &str| {
        license
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };

    let title = field("name")
        .or_else(|| field("licenseId"))
        .unwrap_or(&license_id);
    let mut md = format!("# {title}\n\n");
    md += &format!(
        "**License ID:** `{}`\n",
        field("licenseId").unwrap_or(&license_id)
    );
    md += &format!(
        "**OSI Approved:** {}\n",
        format_yes_no(license.get("isOsiApproved"))
    );
    md += &format!(
        "**FSF Libre:** {}\n",
        format_yes_no(license.get("isFsfLibre"))
    );

    // `licenseComments ?? comment`: an empty licenseComments still wins.
    let description = license
        .get("licenseComments")
        .and_then(Value::as_str)
        .or_else(|| license.get("comment").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    if let Some(d) = description {
        md += &format!("\n## Description\n\n{d}\n");
    }

    let refs = collect_cross_references(&license);
    if !refs.is_empty() {
        md += "\n## Cross References\n\n";
        for r in refs {
            md += &format!("- {r}\n");
        }
    }

    let license_text = match field("licenseText") {
        Some(t) => Some(t.to_string()),
        None => field("licenseTextHtml").map(html_to_basic_markdown),
    }
    .filter(|t| !t.is_empty());
    if let Some(t) = license_text {
        md += &format!("\n## License Text\n\n```\n{t}\n```\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "spdx-api",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via SPDX license API".into()],
            ..Default::default()
        },
    )))
}
