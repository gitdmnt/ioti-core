//! OSV vulnerability pages via the OSV API (omp `scrapers/osv.ts`).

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
        Some(v) => v.to_string(),
    }
}

fn non_empty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/vulnerability/([A-Za-z0-9-]+)$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("osv.dev") {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let vuln_id = &m[1];
    let fetched_at = now_iso();

    let api_url = format!("https://api.osv.dev/v1/vulns/{vuln_id}");
    let result = load_page(
        &api_url,
        &LoadPageOptions::timeout(timeout).header("Accept", "application/json"),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(vuln) = try_parse_json::<Value>(&result.content).filter(|v| v.is_object()) else {
        return Ok(None);
    };

    let mut md = format!("# {}\n\n", js(vuln.get("id")));
    if let Some(s) = non_empty(vuln.get("summary")) {
        md += &format!("{s}\n\n");
    }
    md += "## Metadata\n\n";
    let aliases = arr(vuln.get("aliases"));
    if !aliases.is_empty() {
        let a: Vec<String> = aliases.iter().map(|v| js(Some(v))).collect();
        md += &format!("**Aliases:** {}\n", a.join(", "));
    }
    for (key, label) in [
        ("published", "Published"),
        ("modified", "Modified"),
        ("withdrawn", "Withdrawn"),
    ] {
        if let Some(d) = non_empty(vuln.get(key)) {
            md += &format!("**{label}:** {}\n", format_iso_date(d));
        }
    }

    // `vuln.severity || affected.flatMap(severity)`: an empty top-level array still wins.
    let severities: Vec<&Value> = match vuln.get("severity").filter(|s| s.is_array()) {
        Some(s) => arr(Some(s)).iter().collect(),
        None => arr(vuln.get("affected"))
            .iter()
            .flat_map(|a| arr(a.get("severity")))
            .collect(),
    };
    if !severities.is_empty() {
        let f: Vec<String> = severities
            .iter()
            .map(|s| format!("{}: {}", js(s.get("type")), js(s.get("score"))))
            .collect();
        md += &format!("**Severity:** {}\n", f.join(", "));
    }
    md += "\n";

    if let Some(d) = non_empty(vuln.get("details")) {
        md += &format!("## Details\n\n{d}\n\n");
    }

    let affected = arr(vuln.get("affected"));
    if !affected.is_empty() {
        md += "## Affected Packages\n\n";
        for a in affected {
            let Some(pkg) = a.get("package").filter(|p| p.is_object()) else {
                continue;
            };
            md += &format!(
                "### {}: {}\n\n",
                js(pkg.get("ecosystem")),
                js(pkg.get("name"))
            );
            for range in arr(a.get("ranges")) {
                let events = arr(range.get("events"));
                if events.is_empty() {
                    continue;
                }
                let mut parts: Vec<String> = Vec::new();
                for e in events {
                    for k in ["introduced", "fixed", "last_affected", "limit"] {
                        if let Some(v) = non_empty(e.get(k)) {
                            parts.push(format!("{k}: {v}"));
                        }
                    }
                }
                if !parts.is_empty() {
                    md += &format!("- **{}:** {}\n", js(range.get("type")), parts.join(" → "));
                }
            }
            let versions: Vec<String> =
                arr(a.get("versions")).iter().map(|v| js(Some(v))).collect();
            if !versions.is_empty() {
                let shown = if versions.len() > 10 {
                    format!("{}… ({} total)", versions[..10].join(", "), versions.len())
                } else {
                    versions.join(", ")
                };
                md += &format!("- **Versions:** {shown}\n");
            }
            md += "\n";
        }
    }

    let refs = arr(vuln.get("references"));
    if !refs.is_empty() {
        md += "## References\n\n";
        for r in refs {
            md += &format!("- [{}]({})\n", js(r.get("type")), js(r.get("url")));
        }
        md += "\n";
    }

    let credits = arr(vuln.get("credits"));
    if !credits.is_empty() {
        md += "## Credits\n\n";
        for c in credits {
            let t = non_empty(c.get("type"))
                .map(|t| format!(" ({t})"))
                .unwrap_or_default();
            md += &format!("- {}{t}\n", js(c.get("name")));
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "osv",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via OSV API".into()],
            ..Default::default()
        },
    )))
}
