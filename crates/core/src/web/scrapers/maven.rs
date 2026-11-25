//! Maven Central artifacts via the Solr API (omp `web/scrapers/maven.ts`).
//! Supports search.maven.org/artifact/... and mvnrepository.com/artifact/...

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date_ms,
    format_number, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static ARTIFACT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/artifact/([^/]+)/([^/]+)(?:/([^/]+))?").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "search.maven.org" && host != "mvnrepository.com" && host != "www.mvnrepository.com"
    {
        return Ok(None);
    }
    let Some(m) = ARTIFACT.captures(parsed.path()) else {
        return Ok(None);
    };
    let (group_id, artifact_id) = (m[1].to_string(), m[2].to_string());
    let version = m.get(3).map(|v| v.as_str().to_string());
    let fetched_at = now_iso();

    let api_url = format!(
        "https://search.maven.org/solrsearch/select?q=g:{}+AND+a:{}&wt=json&rows=1",
        urlencoding::encode(&group_id),
        urlencoding::encode(&artifact_id)
    );
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(response) = data.get("response") else {
        return Ok(None);
    };
    if response.get("numFound").and_then(Value::as_f64) == Some(0.0) {
        return Ok(None);
    }
    let Some(doc) = response.get("docs").and_then(|d| d.get(0)) else {
        return Ok(None);
    };
    let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("undefined");
    let (g, a, latest) = (s("g"), s("a"), s("latestVersion"));
    let display_version = version
        .as_deref()
        .filter(|v| !v.is_empty())
        .unwrap_or(latest);

    let mut md = format!("# {g}:{a}\n\n");
    md += &format!("**Group ID:** {g}\n");
    md += &format!("**Artifact ID:** {a}\n");
    md += &format!("**Latest Version:** {latest}");
    if let Some(v) = version.as_deref().filter(|v| *v != latest) {
        md += &format!(" (viewing {v})");
    }
    md += "\n";

    if let Some(p) = doc
        .get("p")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    {
        md += &format!("**Packaging:** {p}\n");
    }
    if let Some(vc) = doc
        .get("versionCount")
        .and_then(Value::as_f64)
        .filter(|v| *v != 0.0)
    {
        md += &format!("**Versions:** {}\n", format_number(vc));
    }
    if let Some(ts) = doc
        .get("timestamp")
        .and_then(Value::as_f64)
        .filter(|v| *v != 0.0)
    {
        md += &format!("**Last Updated:** {}\n", format_iso_date_ms(ts as i64));
    }

    md += "\n## Maven Dependency\n\n```xml\n<dependency>\n";
    md += &format!("    <groupId>{g}</groupId>\n");
    md += &format!("    <artifactId>{a}</artifactId>\n");
    md += &format!("    <version>{display_version}</version>\n");
    md += "</dependency>\n```\n";

    md += "\n## Gradle Dependency\n\n```groovy\n";
    md += &format!("implementation '{g}:{a}:{display_version}'\n");
    md += "```\n";

    md += "\n## Gradle (Kotlin DSL)\n\n```kotlin\n";
    md += &format!("implementation(\"{g}:{a}:{display_version}\")\n");
    md += "```\n";

    if let Some(ec) = doc.get("ec").and_then(Value::as_array) {
        let extensions: Vec<String> = ec
            .iter()
            .filter_map(Value::as_str)
            .filter(|e| !e.is_empty() && *e != "-")
            .map(|e| format!("- {e}"))
            .collect();
        if !extensions.is_empty() {
            md += &format!("\n## Available Extensions\n\n{}\n", extensions.join("\n"));
        }
    }

    md += "\n## Links\n\n";
    md += &format!(
        "- [Maven Central](https://search.maven.org/artifact/{g}/{a}/{display_version}/jar)\n"
    );
    md += &format!(
        "- [MVN Repository](https://mvnrepository.com/artifact/{g}/{a}/{display_version})\n"
    );

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "maven",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Maven Central API".into()],
            ..Default::default()
        },
    )))
}
