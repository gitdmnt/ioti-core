//! Chocolatey packages via the NuGet v2 OData API (omp `web/scrapers/chocolatey.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date,
    format_number, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

#[derive(Default)]
struct Package {
    id: String,
    version: String,
    title: Option<String>,
    description: Option<String>,
    summary: Option<String>,
    authors: Option<String>,
    project_url: Option<String>,
    package_source_url: Option<String>,
    tags: Option<String>,
    download_count: Option<f64>,
    version_download_count: Option<f64>,
    published: Option<String>,
    license_url: Option<String>,
    release_notes: Option<String>,
    dependencies: Option<String>,
}

fn extract_xml_field(xml: &str, field: &str) -> Option<String> {
    let re = Regex::new(&format!(r"(?i)<d:{field}[^>]*>([\s\S]*?)</d:{field}>")).ok()?;
    re.captures(xml).map(|c| c[1].trim().to_string())
}

/// JS `Number.parseInt(value, 10)` on a leading integer.
fn parse_int(value: &str) -> Option<f64> {
    static INT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[+-]?\d+").unwrap());
    INT.find(value).and_then(|m| m.as_str().trim().parse().ok())
}

fn from_json(entry: &Value) -> Package {
    let s = |k: &str| entry.get(k).and_then(Value::as_str).map(str::to_string);
    Package {
        id: s("Id").unwrap_or_default(),
        version: s("Version").unwrap_or_default(),
        title: s("Title"),
        description: s("Description"),
        summary: s("Summary"),
        authors: s("Authors"),
        project_url: s("ProjectUrl"),
        package_source_url: s("PackageSourceUrl"),
        tags: s("Tags"),
        download_count: entry.get("DownloadCount").and_then(Value::as_f64),
        version_download_count: entry.get("VersionDownloadCount").and_then(Value::as_f64),
        published: s("Published"),
        license_url: s("LicenseUrl"),
        release_notes: s("ReleaseNotes"),
        dependencies: s("Dependencies"),
    }
}

fn from_xml(xml: &str, id: String) -> Package {
    let f = |k: &str| extract_xml_field(xml, k).filter(|s| !s.is_empty());
    Package {
        id,
        version: f("Version").unwrap_or_default(),
        title: f("Title"),
        description: f("Description"),
        summary: f("Summary"),
        authors: f("Authors"),
        project_url: f("ProjectUrl"),
        package_source_url: f("PackageSourceUrl"),
        tags: f("Tags"),
        download_count: f("DownloadCount").and_then(|v| parse_int(&v)),
        version_download_count: f("VersionDownloadCount").and_then(|v| parse_int(&v)),
        published: f("Published"),
        license_url: f("LicenseUrl"),
        release_notes: f("ReleaseNotes"),
        dependencies: f("Dependencies"),
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/packages/([^/]+)(?:/([^/]+))?").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("chocolatey.org") {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let specific_version = match m.get(2) {
        Some(v) => match urlencoding::decode(v.as_str()) {
            Ok(v) => Some(v.into_owned()),
            Err(_) => return Ok(None),
        },
        None => None,
    };
    let fetched_at = now_iso();

    let mut api_url = format!(
        "https://community.chocolatey.org/api/v2/Packages()?$filter=Id%20eq%20'{}'",
        urlencoding::encode(&package_name)
    );
    match &specific_version {
        Some(v) => api_url += &format!("%20and%20Version%20eq%20'{}'", urlencoding::encode(v)),
        None => api_url += "&$orderby=Version%20desc&$top=1",
    }

    let opts =
        LoadPageOptions::timeout(timeout).header("Accept", "application/atom+xml, application/xml");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;

    let fallback = |reason: &str, note: &str| {
        let md = format!(
            "# {package_name}\n\nChocolatey package metadata {reason}.\n\n---\n**Install:** `choco install {package_name}`\n"
        );
        Some(build_result(
            &md,
            ResultOpts {
                url,
                method: "chocolatey",
                fetched_at: &fetched_at,
                notes: vec![note.into()],
                ..Default::default()
            },
        ))
    };

    if !result.ok {
        return Ok(fallback(
            "is currently unavailable",
            "Chocolatey API request failed",
        ));
    }

    let json_entry = try_parse_json::<Value>(&result.content)
        .and_then(|d| d.pointer("/d/results/0").filter(|v| !v.is_null()).cloned());
    let pkg = match json_entry {
        Some(entry) => from_json(&entry),
        None => match extract_xml_field(&result.content, "Id").filter(|s| !s.is_empty()) {
            Some(id) => from_xml(&result.content, id),
            None => {
                return Ok(fallback(
                    "could not be parsed",
                    "Chocolatey API response parsing failed",
                ));
            }
        },
    };
    let nz = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());

    let mut md = format!("# {}\n\n", nz(&pkg.title).unwrap_or_else(|| pkg.id.clone()));
    if let Some(s) = nz(&pkg.summary) {
        md += &format!("{s}\n\n");
    } else if let Some(d) = nz(&pkg.description) {
        let first = d.split("\n\n").next().unwrap_or("");
        md += &format!("{first}\n\n");
    }

    md += &format!("**Version:** {}", pkg.version);
    if let Some(a) = nz(&pkg.authors) {
        md += &format!(" · **Authors:** {a}");
    }
    md += "\n";

    if let Some(dc) = pkg.download_count {
        md += &format!("**Total Downloads:** {}", format_number(dc));
        if let Some(vdc) = pkg.version_download_count {
            md += &format!(" · **Version Downloads:** {}", format_number(vdc));
        }
        md += "\n";
    }

    if let Some(p) = nz(&pkg.published) {
        let published = format_iso_date(&p);
        if !published.is_empty() {
            md += &format!("**Published:** {published}\n");
        }
    }
    md += "\n";

    if let Some(u) = nz(&pkg.project_url) {
        md += &format!("**Project URL:** {u}\n");
    }
    if let Some(u) = nz(&pkg.package_source_url) {
        md += &format!("**Source:** {u}\n");
    }
    if let Some(u) = nz(&pkg.license_url) {
        md += &format!("**License:** {u}\n");
    }
    if let Some(tags) = nz(&pkg.tags) {
        let tags: Vec<&str> = tags.split_whitespace().collect();
        if !tags.is_empty() {
            md += &format!("**Tags:** {}\n", tags.join(", "));
        }
    }

    if let Some(d) = nz(&pkg.description)
        && Some(&d) != pkg.summary.as_ref()
    {
        md += &format!("\n## Description\n\n{d}\n");
    }
    if let Some(r) = nz(&pkg.release_notes) {
        md += &format!("\n## Release Notes\n\n{r}\n");
    }
    if let Some(deps) = nz(&pkg.dependencies) {
        let deps: Vec<&str> = deps.split('|').filter(|d| !d.trim().is_empty()).collect();
        if !deps.is_empty() {
            md += "\n## Dependencies\n\n";
            for dep in deps {
                let mut parts = dep.split(':');
                let id = parts.next().unwrap_or("");
                let version = parts.next().filter(|v| !v.is_empty());
                if !id.is_empty() {
                    match version {
                        Some(v) => md += &format!("- {id}: {v}\n"),
                        None => md += &format!("- {id}\n"),
                    }
                }
            }
        }
    }

    md += &format!("\n---\n**Install:** `choco install {package_name}`\n");

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "chocolatey",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Chocolatey NuGet API".into()],
            ..Default::default()
        },
    )))
}
