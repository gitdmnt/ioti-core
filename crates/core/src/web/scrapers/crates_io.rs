//! crates.io pages via the crates.io API (omp `web/scrapers/crates-io.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    looks_like_html, now_iso, try_parse_json,
};

const USER_AGENT: &str = concat!("harness/", env!("CARGO_PKG_VERSION"));

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static CRATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/crates/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "crates.io" && host != "www.crates.io" {
        return Ok(None);
    }
    let Some(m) = CRATE.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(crate_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!("https://crates.io/api/v1/crates/{crate_name}");
    let opts = LoadPageOptions::timeout(timeout).header("User-Agent", USER_AGENT);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(krate) = data.get("crate").filter(|c| c.is_object()) else {
        return Ok(None);
    };
    let s = |k: &str| {
        krate
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let n = |k: &str| krate.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
    let versions = data.get("versions").and_then(Value::as_array);
    let latest = versions.and_then(|v| v.first());
    let lv = |k: &str| {
        latest
            .and_then(|v| v.get(k))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let max_version = s("max_version").unwrap_or("undefined");

    let mut md = format!("# {}\n\n", s("name").unwrap_or("undefined"));
    if let Some(d) = s("description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Latest:** {max_version}");
    if let Some(l) = lv("license") {
        md += &format!(" · **License:** {l}");
    }
    if let Some(r) = lv("rust_version") {
        md += &format!(" · **MSRV:** {r}");
    }
    md += "\n";
    md += &format!(
        "**Downloads:** {} total · {} recent\n\n",
        format_number(n("downloads")),
        format_number(n("recent_downloads"))
    );

    let repository = s("repository");
    if let Some(r) = repository {
        md += &format!("**Repository:** {r}\n");
    }
    if let Some(h) = s("homepage").filter(|h| Some(*h) != repository) {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(d) = s("documentation") {
        md += &format!("**Docs:** {d}\n");
    }
    let join = |k: &str| {
        krate
            .get(k)
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
    };
    if let Some(k) = join("keywords") {
        md += &format!("**Keywords:** {k}\n");
    }
    if let Some(c) = join("categories") {
        md += &format!("**Categories:** {c}\n");
    }

    if let Some(versions) = versions.filter(|v| !v.is_empty()) {
        md += "\n## Recent Versions\n\n";
        for ver in versions.iter().take(5) {
            let created = ver.get("created_at").and_then(Value::as_str).unwrap_or("");
            let date = created.split('T').next().unwrap_or("");
            md += &format!(
                "- **{}** ({date}) - {} downloads\n",
                ver.get("num")
                    .and_then(Value::as_str)
                    .unwrap_or("undefined"),
                format_number(
                    ver.get("downloads")
                        .and_then(Value::as_f64)
                        .unwrap_or(f64::NAN)
                )
            );
        }
    }

    let docs_rs_url = format!("https://docs.rs/crate/{crate_name}/{max_version}/source/README.md");
    let readme_opts = LoadPageOptions::timeout(timeout.min(5.0));
    let readme = load_page(&docs_rs_url, &readme_opts, &cx.cancel).await?;
    if readme.ok && readme.content.encode_utf16().count() > 100 && !looks_like_html(&readme.content)
    {
        md += &format!("\n---\n\n## README\n\n{}\n", readme.content);
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "crates.io",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via crates.io API".into()],
            ..Default::default()
        },
    )))
}
