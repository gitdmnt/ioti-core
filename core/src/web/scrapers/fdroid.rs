//! F-Droid package pages via the API (omp `web/scrapers/fdroid.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, localized_text,
    now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn str_of<'v>(v: &'v Value, k: &str) -> Option<&'v str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn normalize_author(data: &Value) -> Option<&str> {
    if let Some(a) = str_of(data, "authorName") {
        return Some(a);
    }
    match data.get("author") {
        Some(Value::String(a)) => return Some(a),
        Some(a @ Value::Object(_)) => {
            if let Some(n) = a.get("name").and_then(Value::as_str) {
                return Some(n);
            }
        }
        _ => {}
    }
    str_of(data, "authorEmail")
}

fn normalize_author_email(data: &Value) -> Option<&str> {
    if let Some(e) = str_of(data, "authorEmail") {
        return Some(e);
    }
    data.get("author")
        .filter(|a| a.is_object())?
        .get("email")
        .and_then(Value::as_str)
}

fn collect_anti_features(data: &Value) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    let mut add = |list: Option<&Value>| {
        for f in list.and_then(Value::as_array).into_iter().flatten() {
            let f = f
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| f.to_string());
            if !values.contains(&f) {
                values.push(f);
            }
        }
    };
    add(data.get("antiFeatures"));
    for pkg in data
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        add(pkg.get("antiFeatures"));
    }
    values
}

fn resolve_suggested_version(data: &Value) -> Option<&str> {
    if let Some(v) = str_of(data, "suggestedVersionName") {
        return Some(v);
    }
    let packages = data.get("packages").and_then(Value::as_array);
    if let Some(code) = data
        .get("suggestedVersionCode")
        .filter(|c| c.as_f64().is_some_and(|n| n != 0.0))
        && let Some(name) = packages
            .and_then(|p| {
                p.iter()
                    .find(|p| p.get("versionCode").and_then(Value::as_f64) == code.as_f64())
            })
            .and_then(|p| str_of(p, "versionName"))
    {
        return Some(name);
    }
    packages?
        .first()?
        .get("versionName")
        .and_then(Value::as_str)
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/(?:en/)?packages/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "f-droid.org" && host != "www.f-droid.org" {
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
        "https://f-droid.org/api/v1/packages/{}",
        urlencoding::encode(&package_name)
    );
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };

    let loc = |k: &str| data.get(k).and_then(|v| localized_text(v, None));
    let display_name = loc("name").unwrap_or_else(|| package_name.clone());
    let summary = loc("summary").filter(|s| !s.is_empty());
    let description = loc("description").filter(|s| !s.is_empty());
    let author = normalize_author(&data).filter(|s| !s.is_empty());
    let author_email = normalize_author_email(&data).filter(|s| !s.is_empty());
    let anti_features = collect_anti_features(&data);
    let latest_version = resolve_suggested_version(&data).filter(|s| !s.is_empty());

    let mut md = format!("# {display_name}\n\n");
    if let Some(s) = summary {
        md += &format!("{s}\n\n");
    }
    md += &format!("**Package:** {package_name}");
    if let Some(v) = latest_version {
        md += &format!(" · **Latest:** {v}");
    }
    if let Some(l) = str_of(&data, "license") {
        md += &format!(" · **License:** {l}");
    }
    md += "\n";
    if let Some(a) = author {
        md += &format!("**Author:** {a}");
        if let Some(e) = author_email.filter(|e| *e != a) {
            md += &format!(" <{e}>");
        }
        md += "\n";
    }
    if let Some(s) = str_of(&data, "sourceCode") {
        md += &format!("**Source Code:** {s}\n");
    }
    if let Some(c) = data
        .get("categories")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let c: Vec<&str> = c.iter().filter_map(Value::as_str).collect();
        md += &format!("**Categories:** {}\n", c.join(", "));
    }
    if !anti_features.is_empty() {
        md += &format!("**Anti-Features:** {}\n", anti_features.join(", "));
    }
    if let Some(d) = description {
        md += &format!("\n## Description\n\n{d}\n");
    }
    if let Some(pkgs) = data
        .get("packages")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Version History\n\n";
        for v in pkgs.iter().take(10) {
            let label = v
                .get("versionName")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let code = match v.get("versionCode") {
                Some(c) if c.as_f64().is_some_and(|n| n != 0.0) => format!(" ({c})"),
                _ => String::new(),
            };
            md += &format!("- {label}{code}\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "fdroid",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via F-Droid API".into()],
            ..Default::default()
        },
    )))
}
