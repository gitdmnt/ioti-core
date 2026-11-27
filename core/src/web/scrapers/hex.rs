//! Hex.pm (Elixir package registry) pages via the API (omp `web/scrapers/hex.ts`).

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

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/packages/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "hex.pm" && host != "www.hex.pm" {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!("https://hex.pm/api/packages/{package_name}");
    let opts = LoadPageOptions::timeout(timeout);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let s = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let meta = data.get("meta");

    let mut md = format!(
        "# {}\n\n",
        s(&data, "name").unwrap_or_else(|| "undefined".into())
    );
    if let Some(d) = meta.and_then(|m| s(m, "description")) {
        md += &format!("{d}\n\n");
    }
    let version = s(&data, "latest_stable_version")
        .or_else(|| s(&data, "latest_version"))
        .unwrap_or_else(|| "unknown".into());
    md += &format!("**Latest:** {version}");
    if let Some(l) = meta
        .and_then(|m| m.get("licenses"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let l: Vec<&str> = l.iter().filter_map(Value::as_str).collect();
        md += &format!(" · **License:** {}", l.join(", "));
    }
    md += "\n";

    let dl = |k: &str| {
        data.get("downloads")
            .and_then(|d| d.get(k))
            .and_then(Value::as_f64)
            .filter(|n| *n != 0.0)
    };
    if let Some(all) = dl("all") {
        md += &format!("**Total Downloads:** {}", format_number(all));
        if let Some(w) = dl("week") {
            md += &format!(" · **This Week:** {}", format_number(w));
        }
        md += "\n";
    }
    md += "\n";

    if let Some(links) = meta
        .and_then(|m| m.get("links"))
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty())
    {
        md += "## Links\n\n";
        for (k, v) in links {
            let v = v
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string());
            md += &format!("- **{k}:** {v}\n");
        }
        md += "\n";
    }

    if let Some(releases) = data
        .get("releases")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let releases_url = format!("https://hex.pm/api/packages/{package_name}/releases/{version}");
        let rel_opts = LoadPageOptions::timeout(timeout.min(5.0));
        let release_result = load_page(&releases_url, &rel_opts, &cx.cancel).await?;
        if release_result.ok
            && let Some(reqs) = try_parse_json::<Value>(&release_result.content)
                .and_then(|r| r.get("requirements").and_then(Value::as_object).cloned())
                .filter(|o| !o.is_empty())
        {
            md += &format!("## Dependencies ({version})\n\n");
            for (dep, info) in &reqs {
                let optional = if info
                    .get("optional")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    " (optional)"
                } else {
                    ""
                };
                let requirement = info
                    .get("requirement")
                    .and_then(Value::as_str)
                    .unwrap_or("undefined");
                md += &format!("- {dep}: {requirement}{optional}\n");
            }
            md += "\n";
        }

        md += "## Recent Releases\n\n";
        for release in releases.iter().take(10) {
            let date = format_iso_date(
                release
                    .get("inserted_at")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let v = release
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("undefined");
            md += &format!("- **{v}** ({date})\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "hex",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Hex.pm API".into()],
            ..Default::default()
        },
    )))
}
