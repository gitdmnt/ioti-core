//! MetaCPAN modules and releases via fastapi.metacpan.org (omp `web/scrapers/metacpan.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date_ms,
    load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static POD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/pod/(.+?)(?:/|$)").unwrap());
    static RELEASE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/release/([^/]+)/([^/]+)").unwrap());
    static SIMPLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/release/([^/]+)$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "metacpan.org" && host != "www.metacpan.org" {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let path = parsed.path();
    let decode = |s: &str| urlencoding::decode(s).ok().map(|s| s.into_owned());

    if let Some(m) = POD.captures(path) {
        let Some(module) = decode(&m[1]) else {
            return Ok(None);
        };
        return fetch_module(url, &module, timeout, &fetched_at, cx).await;
    }
    let dist = RELEASE
        .captures(path)
        .map(|m| m[2].to_string())
        .or_else(|| SIMPLE.captures(path).map(|m| m[1].to_string()));
    if let Some(d) = dist {
        let Some(d) = decode(&d) else {
            return Ok(None);
        };
        return fetch_release(url, &d, timeout, &fetched_at, cx).await;
    }
    Ok(None)
}

fn finish(url: &str, md: &str, fetched_at: &str) -> Option<RenderResult> {
    Some(build_result(
        md,
        ResultOpts {
            url,
            method: "metacpan",
            fetched_at,
            notes: vec!["Fetched via MetaCPAN API".into()],
            ..Default::default()
        },
    ))
}

async fn fetch_module(
    url: &str,
    module_name: &str,
    timeout: f64,
    fetched_at: &str,
    cx: &WebCx,
) -> Result<Option<RenderResult>, Aborted> {
    let api_url = format!("https://fastapi.metacpan.org/v1/module/{module_name}");
    let opts = LoadPageOptions::timeout(timeout);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(module) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };

    let release_url = format!(
        "https://fastapi.metacpan.org/v1/release/{}",
        js(module.get("distribution"))
    );
    let opts = LoadPageOptions::timeout(timeout.min(5.0));
    let release_result = load_page(&release_url, &opts, &cx.cancel).await?;
    let release = if release_result.ok {
        try_parse_json::<Value>(&release_result.content).filter(|v| !v.is_null())
    } else {
        None
    };

    Ok(finish(
        url,
        &format_module(&module, release.as_ref()),
        fetched_at,
    ))
}

async fn fetch_release(
    url: &str,
    distribution: &str,
    timeout: f64,
    fetched_at: &str,
    cx: &WebCx,
) -> Result<Option<RenderResult>, Aborted> {
    let api_url = format!("https://fastapi.metacpan.org/v1/release/{distribution}");
    let opts = LoadPageOptions::timeout(timeout);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(release) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    Ok(finish(url, &format_release(&release), fetched_at))
}

/// JS template interpolation of a JSON field (`undefined` when missing).
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn non_empty<'v>(v: Option<&'v Value>, k: &str) -> Option<&'v str> {
    v?.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn push_license(md: &mut String, release: &Value) {
    if let Some(l) = release
        .get("license")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let l: Vec<String> = l.iter().map(|v| js(Some(v))).collect();
        *md += &format!("**License:** {}\n", l.join(", "));
    }
}

fn push_resources(md: &mut String, release: &Value) {
    let resources = release.get("metadata").and_then(|m| m.get("resources"));
    let repo = resources.and_then(|r| r.get("repository"));
    if let Some(r) = non_empty(repo, "web").or_else(|| non_empty(repo, "url")) {
        *md += &format!("**Repository:** {r}\n");
    }
    if let Some(h) = non_empty(resources, "homepage") {
        *md += &format!("**Homepage:** {h}\n");
    }
    if let Some(b) = non_empty(resources.and_then(|r| r.get("bugtracker")), "web") {
        *md += &format!("**Issues:** {b}\n");
    }
}

fn push_runtime_deps(md: &mut String, release: &Value) {
    let Some(deps) = release.get("dependency").and_then(Value::as_array) else {
        return;
    };
    let field = |d: &Value, k: &str| d.get(k).and_then(Value::as_str).map(str::to_string);
    let runtime: Vec<&Value> = deps
        .iter()
        .filter(|d| {
            field(d, "phase").as_deref() == Some("runtime")
                && field(d, "relationship").as_deref() == Some("requires")
                && field(d, "module").as_deref() != Some("perl")
        })
        .collect();
    if runtime.is_empty() {
        return;
    }
    *md += "\n## Dependencies\n\n";
    for dep in runtime.iter().take(20) {
        *md += &format!("- **{}**", js(dep.get("module")));
        if let Some(v) = non_empty(Some(dep), "version").filter(|v| *v != "0") {
            *md += &format!(" >= {v}");
        }
        *md += "\n";
    }
    if runtime.len() > 20 {
        *md += &format!("\n[…{} dependencies elided…]\n", runtime.len() - 20);
    }
}

fn format_module(module: &Value, release: Option<&Value>) -> String {
    let name = js(module.get("name"));
    let author = js(module.get("author"));
    let mut md = format!("# {name}\n\n");
    if let Some(a) = non_empty(Some(module), "abstract") {
        md += &format!("{a}\n\n");
    }
    md += &format!("**Version:** {}", js(module.get("version")));
    md += &format!(" · **Distribution:** {}", js(module.get("distribution")));
    md += &format!(" · **Author:** [{author}](https://metacpan.org/author/{author})\n");

    if let Some(release) = release {
        push_license(&mut md, release);
        push_resources(&mut md, release);
        push_runtime_deps(&mut md, release);
    }

    md += &format!("\n## Installation\n\n```bash\ncpanm {name}\n```\n");
    md
}

fn format_release(release: &Value) -> String {
    let dist = js(release.get("distribution"));
    let author = js(release.get("author"));
    let mut md = format!("# {dist}\n\n");
    if let Some(a) = non_empty(Some(release), "abstract") {
        md += &format!("{a}\n\n");
    }
    md += &format!("**Version:** {}", js(release.get("version")));
    md += &format!(" · **Author:** [{author}](https://metacpan.org/author/{author})\n");

    push_license(&mut md, release);
    if let Some(mtime) = release
        .get("stat")
        .and_then(|s| s.get("mtime"))
        .and_then(Value::as_f64)
        .filter(|n| *n != 0.0)
    {
        md += &format!(
            "**Released:** {}\n",
            format_iso_date_ms((mtime * 1000.0) as i64)
        );
    }
    push_resources(&mut md, release);
    push_runtime_deps(&mut md, release);

    md += &format!("\n## Installation\n\n```bash\ncpanm {dist}\n```\n");
    md
}
