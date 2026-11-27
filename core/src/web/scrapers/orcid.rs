//! ORCID researcher profiles via the ORCID Public API (omp `scrapers/orcid.ts`).

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

const MAX_WORKS: usize = 50;

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn ptr<'v>(v: Option<&'v Value>, path: &str) -> Option<&'v Value> {
    v?.pointer(path).filter(|v| !v.is_null())
}

/// Trimmed non-empty string at `path`.
fn text(v: Option<&Value>, path: &str) -> Option<String> {
    ptr(v, path)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn format_name(name: Option<&Value>) -> Option<String> {
    if let Some(c) = text(name, "/credit-name/value") {
        return Some(c);
    }
    match (
        text(name, "/given-names/value"),
        text(name, "/family-name/value"),
    ) {
        (Some(g), Some(f)) => Some(format!("{g} {f}")),
        (g, f) => g.or(f),
    }
}

fn format_date(date: Option<&Value>) -> Option<String> {
    let raw = |p: &str| {
        ptr(date, p)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let year = raw("/year/value")?;
    let pad = |s: &str| format!("{s:0>2}");
    match (raw("/month/value"), raw("/day/value")) {
        (Some(m), Some(d)) => Some(format!("{year}-{}-{}", pad(m), pad(d))),
        (Some(m), None) => Some(format!("{year}-{}", pad(m))),
        _ => Some(year.to_string()),
    }
}

fn collect_affiliations<'v>(container: Option<&'v Value>, key: &str) -> Vec<&'v Value> {
    let mut out: Vec<&Value> = Vec::new();
    let Some(container) = container.filter(|c| c.is_object()) else {
        return out;
    };
    if let Some(direct) = container.get(key).and_then(Value::as_array) {
        out.extend(direct.iter());
    }
    for group in container
        .get("affiliation-group")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for summary in group
            .get("summaries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(e) = summary.get(key).filter(|e| !e.is_null()) {
                out.push(e);
            }
        }
    }
    out
}

fn format_affiliation(summary: &Value) -> Option<String> {
    let s = Some(summary);
    let organization = text(s, "/organization/name");
    let role = text(s, "/role-title");
    let department = text(s, "/department-name");
    let location_parts: Vec<&str> = ["city", "region", "country"]
        .iter()
        .filter_map(|k| {
            ptr(s, &format!("/organization/address/{k}"))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        })
        .collect();
    let location = (!location_parts.is_empty()).then(|| location_parts.join(", "));
    let start = format_date(summary.get("start-date"));
    let end = format_date(summary.get("end-date"));
    let dates = match (&start, &end) {
        (Some(s), Some(e)) => Some(format!("{s} - {e}")),
        (Some(s), None) => Some(format!("{s} - Present")),
        (None, Some(e)) => Some(format!("Until {e}")),
        (None, None) => None,
    };

    let label = organization
        .clone()
        .or(role.clone())
        .or(department.clone())?;
    let mut details: Vec<String> = Vec::new();
    if organization.is_some()
        && let Some(r) = &role
    {
        details.push(r.clone());
    }
    if organization.is_none()
        && role.is_some()
        && let Some(d) = &department
    {
        details.push(d.clone());
    }
    if organization.is_some()
        && let Some(d) = &department
    {
        details.push(format!("Dept: {d}"));
    }
    if let Some(l) = location {
        details.push(format!("Location: {l}"));
    }
    if let Some(d) = dates {
        details.push(format!("Dates: {d}"));
    }
    if details.is_empty() {
        return Some(label);
    }
    Some(format!("{label} ({})", details.join("; ")))
}

fn collect_work_titles(container: Option<&Value>) -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for group in ptr(container, "/group")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for summary in group
            .get("work-summary")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(title) = text(Some(summary), "/title/title/value") else {
                continue;
            };
            if !seen.insert(title.clone()) {
                continue;
            }
            titles.push(title);
            if titles.len() >= MAX_WORKS {
                return titles;
            }
        }
    }
    titles
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static ORCID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/(\d{4}-\d{4}-\d{4}-\d{3}[\dXx])(?:/|$)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "orcid.org" && host != "www.orcid.org" {
        return Ok(None);
    }
    let Some(orcid) = ORCID.captures(parsed.path()).map(|c| c[1].to_string()) else {
        return Ok(None);
    };

    let fetched_at = now_iso();
    let api_url = format!("https://pub.orcid.org/v3.0/{orcid}/record");
    let result = load_page(
        &api_url,
        &LoadPageOptions::timeout(timeout).header("Accept", "application/json"),
        &cx.cancel,
    )
    .await?;
    if !result.ok || result.content.is_empty() {
        return Ok(None);
    }
    let Some(record) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };

    let person_name = format_name(ptr(Some(&record), "/person/name"));
    let biography = text(Some(&record), "/person/biography/content");
    let activities = record.get("activities-summary");
    let employments = collect_affiliations(ptr(activities, "/employments"), "employment-summary");
    let educations = collect_affiliations(ptr(activities, "/educations"), "education-summary");
    let works = collect_work_titles(ptr(activities, "/works"));

    let mut md = format!(
        "# {}\n\n",
        person_name.as_deref().unwrap_or("ORCID Profile")
    );
    md += &format!("**ORCID:** {orcid}\n");
    md += &format!("**ORCID Profile:** https://orcid.org/{orcid}\n\n");
    md += "## Biography\n\n";
    match &biography {
        Some(b) => md += &format!("{b}\n\n"),
        None => md += "No biography available.\n\n",
    }

    md += "## Affiliations\n\n";
    let mut has_affiliations = false;
    for (title, list) in [("Employment", &employments), ("Education", &educations)] {
        if list.is_empty() {
            continue;
        }
        has_affiliations = true;
        md += &format!("### {title}\n\n");
        for s in list {
            if let Some(line) = format_affiliation(s) {
                md += &format!("- {line}\n");
            }
        }
        md += "\n";
    }
    if !has_affiliations {
        md += "No affiliations available.\n\n";
    }

    md += "## Works\n\n";
    if works.is_empty() {
        md += "No works available.\n";
    } else {
        for t in &works {
            md += &format!("- {t}\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "orcid-api",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via ORCID Public API".into()],
            ..Default::default()
        },
    )))
}
