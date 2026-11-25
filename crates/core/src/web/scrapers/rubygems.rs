//! RubyGems gems via the API (omp `web/scrapers/rubygems.ts`).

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

/// JS template interpolation of a JSON value (missing → "undefined").
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.as_f64().map(|f| f.to_string()).unwrap_or_default(),
        Some(other) => other.to_string(),
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static GEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/gems/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "rubygems.org" && host != "www.rubygems.org" {
        return Ok(None);
    }
    let Some(m) = GEM.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(gem_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!(
        "https://rubygems.org/api/v1/gems/{}.json",
        urlencoding::encode(&gem_name)
    );
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(gem) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let s = |k: &str| gem.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());

    let mut md = format!("# {}\n\n", js(gem.get("name")));
    if let Some(i) = s("info") {
        md += &format!("{i}\n\n");
    }
    md += &format!("**Version:** {}", js(gem.get("version")));
    if let Some(l) = gem
        .get("licenses")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let l: Vec<String> = l.iter().map(|v| js(Some(v))).collect();
        md += &format!(" · **License:** {}", l.join(", "));
    }
    md += "\n";

    let downloads = gem
        .get("downloads")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    md += &format!("**Total Downloads:** {}", format_number(downloads));
    if let Some(vd) = gem
        .get("version_downloads")
        .and_then(Value::as_f64)
        .filter(|n| *n != 0.0)
    {
        md += &format!(" · **Version Downloads:** {}", format_number(vd));
    }
    md += "\n\n";

    if let Some(h) = s("homepage_uri") {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(src) = s("source_code_uri") {
        md += &format!("**Source Code:** {src}\n");
    }
    if let Some(d) = s("documentation_uri") {
        md += &format!("**Documentation:** {d}\n");
    }
    if let Some(a) = s("authors") {
        md += &format!("**Authors:** {a}\n");
    }

    for (key, title) in [("runtime", "Runtime"), ("development", "Development")] {
        if let Some(deps) = gem
            .get("dependencies")
            .and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            md += &format!("\n## {title} Dependencies\n\n");
            for dep in deps {
                md += &format!(
                    "- {} {}\n",
                    js(dep.get("name")),
                    js(dep.get("requirements"))
                );
            }
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "rubygems",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via RubyGems API".into()],
            ..Default::default()
        },
    )))
}
