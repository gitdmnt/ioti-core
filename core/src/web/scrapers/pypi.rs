//! PyPI project pages via the JSON API (omp `web/scrapers/pypi.ts`).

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
    static PROJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/project/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "pypi.org" && host != "www.pypi.org" {
        return Ok(None);
    }
    let Some(m) = PROJECT.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!("https://pypi.org/pypi/{package_name}/json");
    let downloads_url = format!("https://pypistats.org/api/packages/{package_name}/recent");
    let (main_opts, dl_opts) = (
        LoadPageOptions::timeout(timeout),
        LoadPageOptions::timeout(timeout.min(5.0)),
    );
    let (result, downloads) = tokio::join!(
        load_page(&api_url, &main_opts, &cx.cancel),
        load_page(&downloads_url, &dl_opts, &cx.cancel),
    );
    let (result, downloads) = (result?, downloads?);
    if !result.ok {
        return Ok(None);
    }

    let weekly = if downloads.ok {
        try_parse_json::<Value>(&downloads.content)
            .and_then(|d| d.pointer("/data/last_week").and_then(Value::as_f64))
    } else {
        None
    };

    let Some(pkg) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(info) = pkg.get("info").filter(|i| i.is_object()) else {
        return Ok(None);
    };
    let s = |k: &str| {
        info.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };

    let mut md = format!("# {}\n\n", s("name").unwrap_or("undefined"));
    if let Some(v) = s("summary") {
        md += &format!("{v}\n\n");
    }
    md += &format!("**Latest:** {}", s("version").unwrap_or("undefined"));
    if let Some(l) = s("license") {
        md += &format!(" · **License:** {l}");
    }
    md += "\n";
    if let Some(w) = weekly {
        md += &format!("**Weekly Downloads:** {}\n", format_number(w));
    }
    md += "\n";

    if let Some(a) = s("author") {
        md += &format!("**Author:** {a}");
        if let Some(e) = s("author_email") {
            md += &format!(" <{e}>");
        }
        md += "\n";
    }
    if let Some(p) = s("requires_python") {
        md += &format!("**Python:** {p}\n");
    }
    if let Some(h) = s("home_page") {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(urls) = info
        .get("project_urls")
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty())
    {
        md += "\n**Project URLs:**\n";
        for (label, u) in urls {
            let u = u
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| u.to_string());
            md += &format!("- {label}: {u}\n");
        }
    }
    if let Some(k) = s("keywords") {
        md += &format!("\n**Keywords:** {k}\n");
    }
    if let Some(deps) = pkg
        .get("requires_dist")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Dependencies\n\n";
        for dep in deps {
            md += &format!("- {}\n", dep.as_str().unwrap_or(""));
        }
    }
    if let Some(d) = s("description") {
        md += &format!("\n---\n\n## Description\n\n{d}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "pypi",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via PyPI JSON API".into()],
            ..Default::default()
        },
    )))
}
