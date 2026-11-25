//! Open VSX extensions via the API (omp `web/scrapers/open-vsx.ts`).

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
    static EXT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/extension/([^/]+)/([^/]+)(?:/([^/]+))?/?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "open-vsx.org" && host != "www.open-vsx.org" {
        return Ok(None);
    }
    let Some(m) = EXT.captures(parsed.path()) else {
        return Ok(None);
    };
    let decode = |s: &str| urlencoding::decode(s).map(|s| s.into_owned()).ok();
    let (Some(namespace), Some(extension)) = (decode(&m[1]), decode(&m[2])) else {
        return Ok(None);
    };
    let version = match m.get(3) {
        Some(v) => match decode(v.as_str()) {
            Some(v) => Some(v),
            None => return Ok(None),
        },
        None => None,
    };
    let fetched_at = now_iso();
    let base_url = format!(
        "https://open-vsx.org/api/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&extension)
    );
    let api_url = match &version {
        Some(v) => format!("{base_url}/{}", urlencoding::encode(v)),
        None => base_url,
    };

    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let s = |k: &str| {
        data.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };

    let mut readme = None;
    if let Some(readme_url) = data
        .get("files")
        .and_then(|f| f.get("readme"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let r = load_page(
            readme_url,
            &LoadPageOptions::timeout(timeout.min(10.0)),
            &cx.cancel,
        )
        .await?;
        if r.ok {
            readme = Some(r.content);
        }
    }

    let display_name = s("displayName")
        .or(s("name"))
        .map(str::to_string)
        .unwrap_or_else(|| format!("{namespace}/{extension}"));
    let display_namespace = s("namespace").unwrap_or(&namespace);
    let display_version = s("version").or(version.as_deref()).unwrap_or("unknown");
    let num = |k: &str| data.get(k).and_then(Value::as_f64);
    let repository = match data.get("repository") {
        Some(Value::String(r)) => Some(r.as_str()),
        Some(r) => r.get("url").and_then(Value::as_str),
        None => None,
    }
    .filter(|r| !r.is_empty());

    let mut md = format!("# {display_name}\n\n");
    if let Some(d) = s("description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Namespace:** {display_namespace}\n");
    md += &format!("**Extension:** {}\n", s("name").unwrap_or(&extension));
    md += &format!("**Version:** {display_version}");
    if let Some(l) = s("license") {
        md += &format!(" | **License:** {l}");
    }
    md += "\n";
    if let Some(d) = num("downloadCount") {
        md += &format!("**Downloads:** {}\n", format_number(d));
    }
    if let Some(r) = num("averageRating") {
        let suffix = num("reviewCount")
            .map(|n| format!(" ({n} reviews)"))
            .unwrap_or_default();
        md += &format!("**Rating:** {r}{suffix}\n");
    }
    if let Some(r) = repository {
        let r = r.strip_prefix("git+").unwrap_or(r);
        md += &format!("**Repository:** {}\n", r.strip_suffix(".git").unwrap_or(r));
    }
    if let Some(h) = s("homepage") {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(c) = data
        .get("categories")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let c: Vec<&str> = c.iter().filter_map(Value::as_str).collect();
        md += &format!("**Categories:** {}\n", c.join(", "));
    }
    if let Some(r) = readme.filter(|r| !r.is_empty()) {
        md += &format!("\n---\n\n## README\n\n{r}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "open-vsx",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Open VSX API".into()],
            ..Default::default()
        },
    )))
}
