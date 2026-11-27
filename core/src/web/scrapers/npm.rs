//! npm package pages via the registry API (omp `web/scrapers/npm.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/package/(.+?)(?:/|$)").unwrap());
    static SCOPED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/package/(@[^/]+/[^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "www.npmjs.com" && host != "npmjs.com" {
        return Ok(None);
    }
    let path = parsed.path();
    let Some(m) = PKG.captures(path) else {
        return Ok(None);
    };
    let Ok(mut package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    if package_name.starts_with('@')
        && let Some(s) = SCOPED.captures(path)
    {
        let Ok(n) = urlencoding::decode(&s[1]) else {
            return Ok(None);
        };
        package_name = n.into_owned();
    }
    let fetched_at = now_iso();

    let latest_url = format!("https://registry.npmjs.org/{package_name}/latest");
    let downloads_url = format!(
        "https://api.npmjs.org/downloads/point/last-week/{}",
        urlencoding::encode(&package_name)
    );
    let (main_opts, dl_opts) = (
        LoadPageOptions::timeout(timeout),
        LoadPageOptions::timeout(timeout.min(5.0)),
    );
    let (result, downloads) = tokio::join!(
        load_page(&latest_url, &main_opts, &cx.cancel),
        load_page(&downloads_url, &dl_opts, &cx.cancel),
    );
    let (result, downloads) = (result?, downloads?);
    if !result.ok {
        return Ok(None);
    }

    let weekly = if downloads.ok {
        try_parse_json::<Value>(&downloads.content)
            .and_then(|d| d.get("downloads").and_then(Value::as_f64))
    } else {
        None
    };

    let Some(pkg) = try_parse_json::<Value>(&result.content).filter(Value::is_object) else {
        return Ok(None);
    };
    let s = |k: &str| pkg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());

    let mut md = format!("# {}\n\n", s("name").unwrap_or("undefined"));
    if let Some(d) = s("description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Latest:** {}", s("version").unwrap_or("unknown"));
    match pkg.get("license") {
        Some(Value::String(l)) if !l.is_empty() => md += &format!(" · **License:** {l}"),
        Some(l @ Value::Object(_)) => {
            let license = l
                .get("type")
                .map(|t| {
                    t.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| t.to_string())
                })
                .unwrap_or_else(|| "[object Object]".into());
            md += &format!(" · **License:** {license}");
        }
        _ => {}
    }
    md += "\n";
    if let Some(w) = weekly {
        md += &format!("**Weekly Downloads:** {}\n", format_number(w));
    }
    md += "\n";

    if let Some(h) = s("homepage") {
        md += &format!("**Homepage:** {h}\n");
    }
    let repo = match pkg.get("repository") {
        Some(Value::String(r)) => Some(r.as_str()),
        Some(r) => r.get("url").and_then(Value::as_str),
        None => None,
    };
    if let Some(r) = repo.filter(|r| !r.is_empty()) {
        let r = r.strip_prefix("git+").unwrap_or(r);
        md += &format!("**Repository:** {}\n", r.strip_suffix(".git").unwrap_or(r));
    }
    if let Some(k) = pkg
        .get("keywords")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let k: Vec<&str> = k.iter().filter_map(Value::as_str).collect();
        md += &format!("**Keywords:** {}\n", k.join(", "));
    }
    if let Some(m) = pkg
        .get("maintainers")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let m: Vec<&str> = m
            .iter()
            .map(|m| m.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        md += &format!("**Maintainers:** {}\n", m.join(", "));
    }
    if let Some(deps) = pkg
        .get("dependencies")
        .and_then(Value::as_object)
        .filter(|d| !d.is_empty())
    {
        md += "\n## Dependencies\n\n";
        for (dep, version) in deps {
            md += &format!("- {dep}: {}\n", version.as_str().unwrap_or(""));
        }
    }
    if let Some(readme) = s("readme") {
        md += &format!("\n---\n\n## README\n\n{readme}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "npm",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via npm registry".into()],
            ..Default::default()
        },
    )))
}
