//! NVD CVE pages via the NVD CVE API 2.0 (omp `scrapers/nvd.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date, load_page,
    now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// JS template-literal rendering of a JSON value.
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            Some(f) => f.to_string(),
            None => n.to_string(),
        },
        Some(v) => v.to_string(),
    }
}

fn non_empty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn extract_cpes(configurations: Option<&Value>) -> Vec<String> {
    let mut cpes: Vec<String> = Vec::new();
    for config in configurations
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for node in config
            .get("nodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            for m in node
                .get("cpeMatch")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if m.get("vulnerable").and_then(Value::as_bool) == Some(true)
                    && let Some(c) = non_empty(m.get("criteria"))
                    && !cpes.iter().any(|x| x == c)
                {
                    cpes.push(c.to_string());
                }
            }
        }
    }
    cpes
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)/vuln/detail/(CVE-\d{4}-\d+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("nvd.nist.gov") {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let cve_id = m[1].to_uppercase();
    let fetched_at = now_iso();

    let api_url = format!("https://services.nvd.nist.gov/rest/json/cves/2.0?cveId={cve_id}");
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
    let Some(vuln) = data
        .pointer("/vulnerabilities/0/cve")
        .filter(|v| v.is_object())
    else {
        return Ok(None);
    };
    let Some(descriptions) = vuln.get("descriptions").and_then(Value::as_array) else {
        return Ok(None);
    };
    let date = |k: &str| format_iso_date(vuln.get(k).and_then(Value::as_str).unwrap_or(""));

    let mut md = format!("# {}\n\n", js(vuln.get("id")));
    if let Some(s) = non_empty(vuln.get("vulnStatus")) {
        md += &format!("**Status:** {s}\n");
    }
    md += &format!("**Published:** {}", date("published"));
    md += &format!(" · **Modified:** {}\n\n", date("lastModified"));

    if let Some(desc) = descriptions
        .iter()
        .find(|d| d.get("lang").and_then(Value::as_str) == Some("en"))
        .and_then(|d| non_empty(d.get("value")))
    {
        md += &format!("## Description\n\n{desc}\n\n");
    }

    let metric = |k: &str| {
        vuln.get("metrics")
            .and_then(|m| m.get(k))
            .and_then(|a| a.get(0))
            .filter(|v| !v.is_null())
    };
    let (cvss31, cvss30, cvss2) = (
        metric("cvssMetricV31"),
        metric("cvssMetricV30"),
        metric("cvssMetricV2"),
    );
    if cvss31.is_some() || cvss30.is_some() || cvss2.is_some() {
        md += "## CVSS Scores\n\n";
        if let Some(c) = cvss31 {
            let d = c.get("cvssData");
            let f = |k: &str| js(d.and_then(|d| d.get(k)));
            md += "### CVSS 3.1\n\n";
            md += &format!(
                "- **Base Score:** {} ({})\n",
                f("baseScore"),
                f("baseSeverity")
            );
            md += &format!("- **Vector:** `{}`\n", f("vectorString"));
            if let Some(e) = c.get("exploitabilityScore") {
                md += &format!("- **Exploitability:** {}\n", js(Some(e)));
            }
            if let Some(i) = c.get("impactScore") {
                md += &format!("- **Impact:** {}\n", js(Some(i)));
            }
            md += "\n";
        }
        if let (Some(c), None) = (cvss30, cvss31) {
            let d = c.get("cvssData");
            let f = |k: &str| js(d.and_then(|d| d.get(k)));
            md += "### CVSS 3.0\n\n";
            md += &format!(
                "- **Base Score:** {} ({})\n",
                f("baseScore"),
                f("baseSeverity")
            );
            md += &format!("- **Vector:** `{}`\n", f("vectorString"));
            md += "\n";
        }
        if let Some(c) = cvss2 {
            let d = c.get("cvssData");
            let f = |k: &str| js(d.and_then(|d| d.get(k)));
            md += "### CVSS 2.0\n\n";
            md += &format!("- **Base Score:** {}", f("baseScore"));
            if let Some(s) = non_empty(d.and_then(|d| d.get("severity"))) {
                md += &format!(" ({s})");
            }
            md += &format!("\n- **Vector:** `{}`\n\n", f("vectorString"));
        }
    }

    let cwes: Vec<String> = vuln
        .get("weaknesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|w| {
            w.get("description")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter(|d| d.get("lang").and_then(Value::as_str) == Some("en"))
        .map(|d| js(d.get("value")))
        .filter(|v| v != "NVD-CWE-Other" && v != "NVD-CWE-noinfo")
        .collect();
    if !cwes.is_empty() {
        md += "## Weaknesses\n\n";
        for c in &cwes {
            md += &format!("- {c}\n");
        }
        md += "\n";
    }

    let cpes = extract_cpes(vuln.get("configurations"));
    if !cpes.is_empty() {
        md += "## Affected Products\n\n";
        for c in cpes.iter().take(20) {
            md += &format!("- `{c}`\n");
        }
        if cpes.len() > 20 {
            md += &format!("\n[…{} CPEs elided…]\n", cpes.len() - 20);
        }
        md += "\n";
    }

    if let Some(refs) = vuln
        .get("references")
        .and_then(Value::as_array)
        .filter(|r| !r.is_empty())
    {
        md += "## References\n\n";
        for r in refs.iter().take(15) {
            let tags = r
                .get("tags")
                .and_then(Value::as_array)
                .filter(|t| !t.is_empty())
                .map(|t| {
                    let t: Vec<String> = t.iter().map(|v| js(Some(v))).collect();
                    format!(" ({})", t.join(", "))
                })
                .unwrap_or_default();
            md += &format!("- {}{tags}\n", js(r.get("url")));
        }
        if refs.len() > 15 {
            md += &format!("\n[…{} references elided…]\n", refs.len() - 15);
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "nvd",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via NVD API".into()],
            ..Default::default()
        },
    )))
}
