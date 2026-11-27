//! pub.dev package pages via the API (omp `web/scrapers/pub-dev.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number,
    html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// JS template interpolation of a JSON scalar.
fn js(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map(|f| f.to_string()).unwrap_or_default(),
        other => other.to_string(),
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/packages/([^/]+)").unwrap());
    static README: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<div[^>]*class="[^"]*markdown-body[^"]*"[^>]*>([\s\S]*?)</div>"#).unwrap()
    });
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "pub.dev" && host != "www.pub.dev" {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!(
        "https://pub.dev/api/packages/{}",
        urlencoding::encode(&package_name)
    );
    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(Value::is_object) else {
        return Ok(None);
    };
    let Some(latest) = data.get("latest").filter(|v| v.is_object()) else {
        return Ok(None);
    };
    let Some(pubspec) = latest.get("pubspec").filter(|v| v.is_object()) else {
        return Ok(None);
    };
    let ps = |k: &str| {
        pubspec
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let version = latest
        .get("version")
        .map(js)
        .unwrap_or_else(|| "undefined".into());

    let mut md = format!(
        "# {}\n\n",
        data.get("name")
            .map(js)
            .unwrap_or_else(|| "undefined".into())
    );
    if let Some(d) = ps("description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Latest:** {version}");
    if let Some(p) = data
        .get("publisherId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        md += &format!(" · **Publisher:** {p}");
    }
    md += "\n";

    if let Some(score) = data
        .get("metrics")
        .and_then(|m| m.get("score"))
        .filter(|s| !s.is_null())
    {
        let get = |k: &str| score.get(k).filter(|v| !v.is_null());
        if let Some(likes) = get("likeCount") {
            md += &format!(
                "**Likes:** {}",
                format_number(likes.as_f64().unwrap_or(f64::NAN))
            );
        }
        if let (Some(p), Some(mx)) = (get("grantedPoints"), get("maxPoints")) {
            md += &format!(" · **Pub Points:** {}/{}", js(p), js(mx));
        }
        if let Some(pop) = get("popularityScore").and_then(Value::as_f64) {
            md += &format!(" · **Popularity:** {}%", (pop * 100.0).round());
        }
        md += "\n";
    }
    md += "\n";

    if let Some(h) = ps("homepage") {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(r) = ps("repository") {
        md += &format!("**Repository:** {r}\n");
    }
    if let Some(d) = ps("documentation") {
        md += &format!("**Documentation:** {d}\n");
    }
    if let Some(env) = pubspec.get("environment").and_then(Value::as_object) {
        let constraints: Vec<String> = env.iter().map(|(k, v)| format!("{k}: {}", js(v))).collect();
        if !constraints.is_empty() {
            md += &format!("**SDK:** {}\n", constraints.join(", "));
        }
    }
    md += "\n";

    if let Some(deps) = pubspec.get("dependencies").and_then(Value::as_object)
        && !deps.is_empty()
    {
        md += &format!("## Dependencies ({})\n\n", deps.len());
        for (dep, constraint) in deps.iter().take(20) {
            let c = match constraint {
                Value::String(s) => s.as_str(),
                Value::Object(_) | Value::Array(_) | Value::Null => "complex",
                _ => "",
            };
            md += &format!("- {dep}");
            if !c.is_empty() {
                md += &format!(": {c}");
            }
            md += "\n";
        }
        if deps.len() > 20 {
            md += &format!("\n[…{} dependencies elided…]\n", deps.len() - 20);
        }
        md += "\n";
    }

    let readme_url = format!(
        "https://pub.dev/packages/{}/versions/{}/readme",
        urlencoding::encode(&package_name),
        urlencoding::encode(&version)
    );
    let readme_result = load_page(
        &readme_url,
        &LoadPageOptions::timeout(timeout.min(10.0)),
        &cx.cancel,
    )
    .await?;
    if readme_result.ok
        && let Some(m) = README.captures(&readme_result.content)
    {
        let readme = html_to_basic_markdown(&m[1]);
        if readme.chars().count() > 100 {
            md += &format!("## README\n\n{readme}\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "pub.dev",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via pub.dev API".into()],
            ..Default::default()
        },
    )))
}
