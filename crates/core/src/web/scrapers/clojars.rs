//! Clojars artifacts via the Clojars API (omp `web/scrapers/clojars.ts`).

use futures::future::BoxFuture;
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

/// omp `asString`: trimmed non-empty string.
fn as_string(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn format_licenses(licenses: Option<&Value>) -> Vec<String> {
    let Some(licenses) = licenses.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for license in licenses {
        match license {
            Value::String(s) => {
                if !s.trim().is_empty() {
                    out.push(s.trim().to_string());
                }
            }
            Value::Object(_) => {
                match (
                    as_string(license.get("name")),
                    as_string(license.get("url")),
                ) {
                    (Some(n), Some(u)) => out.push(format!("{n} ({u})")),
                    (Some(n), None) => out.push(n),
                    (None, Some(u)) => out.push(u),
                    (None, None) => {}
                }
            }
            _ => {}
        }
    }
    out
}

fn format_dependencies(deps: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<String>, name: Option<String>, version: Option<String>| match (
        name, version,
    ) {
        (Some(n), Some(v)) => out.push(format!("{n}: {v}")),
        (Some(n), None) => out.push(n),
        _ => {}
    };
    match deps {
        Some(Value::Array(deps)) => {
            for dep in deps {
                match dep {
                    Value::String(s) => {
                        if !s.trim().is_empty() {
                            out.push(s.trim().to_string());
                        }
                    }
                    Value::Array(a) => push(&mut out, as_string(a.first()), as_string(a.get(1))),
                    Value::Object(_) => {
                        let name = as_string(dep.get("name"))
                            .or_else(|| as_string(dep.get("artifact")))
                            .or_else(|| as_string(dep.get("jar_name")));
                        push(&mut out, name, as_string(dep.get("version")));
                    }
                    _ => {}
                }
            }
        }
        Some(Value::Object(map)) => {
            for (name, version) in map {
                if let Some(v) = as_string(Some(version)) {
                    out.push(format!("{name}: {v}"));
                } else if !name.trim().is_empty() {
                    out.push(name.clone());
                }
            }
        }
        _ => {}
    }
    out
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "clojars.org" && host != "www.clojars.org" {
        return Ok(None);
    }
    let path = parsed.path().trim_matches('/');
    if path.is_empty() {
        return Ok(None);
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() || segments.len() > 2 {
        return Ok(None);
    }
    let group_from_url = if segments.len() == 2 {
        let Ok(g) = urlencoding::decode(segments[0]) else {
            return Ok(None);
        };
        Some(g.into_owned())
    } else {
        None
    };
    let Ok(artifact_from_url) = urlencoding::decode(segments[segments.len() - 1]) else {
        return Ok(None);
    };
    let artifact_from_url = artifact_from_url.into_owned();

    let api_url = match &group_from_url {
        Some(g) => format!(
            "https://clojars.org/api/artifacts/{}/{}",
            urlencoding::encode(g),
            urlencoding::encode(&artifact_from_url)
        ),
        None => format!(
            "https://clojars.org/api/artifacts/{}",
            urlencoding::encode(&artifact_from_url)
        ),
    };
    let fetched_at = now_iso();

    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(payload) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let data = match &payload {
        Value::Array(a) => a.first(),
        other => Some(other),
    };
    let Some(data) = data.filter(|d| d.is_object()) else {
        return Ok(None);
    };
    let f = |k: &str| as_string(data.get(k));
    let num = |k: &str| data.get(k).and_then(Value::as_f64);

    let group_name = f("group_name").or_else(|| f("group")).or(group_from_url);
    let artifact_name = f("jar_name")
        .or_else(|| f("artifact"))
        .or_else(|| f("name"))
        .unwrap_or(artifact_from_url);
    let version = f("latest_version").or_else(|| f("version"));
    let description = f("description").or_else(|| f("summary"));
    let downloads = num("downloads")
        .or_else(|| num("downloads_total"))
        .or_else(|| num("total_downloads"));
    let homepage = f("homepage").or_else(|| f("url"));
    let licenses = format_licenses(data.get("licenses"));
    let deps = match data.get("dependencies") {
        Some(Value::Null) | None => data.get("deps"),
        d => d,
    };
    let dependencies = format_dependencies(deps);

    let display_name = match &group_name {
        Some(g) if !artifact_name.is_empty() && *g != artifact_name => {
            format!("{g}/{artifact_name}")
        }
        _ => artifact_name.clone(),
    };

    let mut md = format!("# {display_name}\n\n");
    if let Some(d) = &description {
        md += &format!("{d}\n\n");
    }
    if let Some(g) = &group_name {
        md += &format!("**Group:** {g}\n");
    }
    if !artifact_name.is_empty() {
        md += &format!("**Artifact:** {artifact_name}\n");
    }
    if let Some(v) = &version {
        md += &format!("**Latest:** {v}\n");
    }
    if let Some(d) = downloads {
        md += &format!("**Downloads:** {}\n", format_number(d));
    }
    if let Some(h) = &homepage {
        md += &format!("**Homepage:** {h}\n");
    }
    if !licenses.is_empty() {
        md += &format!("**Licenses:** {}\n", licenses.join(", "));
    }
    if !dependencies.is_empty() {
        md += "\n## Dependencies\n\n";
        for dep in &dependencies {
            md += &format!("- {dep}\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "clojars",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Clojars API".into()],
            ..Default::default()
        },
    )))
}
