//! Packagist (PHP) package pages via the JSON API (omp `web/scrapers/packagist.ts`).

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

fn str_of<'v>(v: &'v Value, k: &str) -> Option<&'v str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn num_of(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64).filter(|n| *n != 0.0)
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/packages/([^/]+)/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "packagist.org" && host != "www.packagist.org" {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let (Ok(vendor), Ok(package_name)) = (urlencoding::decode(&m[1]), urlencoding::decode(&m[2]))
    else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!("https://packagist.org/packages/{vendor}/{package_name}.json");
    let opts = LoadPageOptions::timeout(timeout);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(pkg) = data.get("package").filter(|p| p.is_object()) else {
        return Ok(None);
    };

    // Latest stable version (newest `time`), else dev-master/dev-main/first.
    let mut latest: Option<&Value> = None;
    let mut latest_key = String::new();
    if let Some(versions) = pkg.get("versions").and_then(Value::as_object) {
        for (key, ver) in versions {
            if key == "dev-master" || key == "dev-main" || key.contains("-dev") {
                continue;
            }
            let newer = match (latest, str_of(ver, "time")) {
                (None, _) => true,
                (Some(l), Some(t)) => str_of(l, "time").is_some_and(|lt| t > lt),
                _ => false,
            };
            if newer {
                latest = Some(ver);
                latest_key = key.clone();
            }
        }
        if latest.is_none() {
            latest = versions
                .get("dev-master")
                .filter(|v| !v.is_null())
                .or_else(|| versions.get("dev-main").filter(|v| !v.is_null()))
                .or_else(|| versions.values().next());
            latest_key = latest
                .and_then(|v| str_of(v, "version"))
                .unwrap_or("")
                .to_string();
        }
    }

    let mut md = format!(
        "# {}\n\n",
        pkg.get("name")
            .and_then(Value::as_str)
            .unwrap_or("undefined")
    );
    if let Some(d) = str_of(pkg, "description") {
        md += &format!("{d}\n\n");
    }
    md += &format!(
        "**Latest:** {}",
        if latest_key.is_empty() {
            "unknown"
        } else {
            &latest_key
        }
    );
    if let Some(l) = latest
        .and_then(|v| v.get("license"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let l: Vec<&str> = l.iter().filter_map(Value::as_str).collect();
        md += &format!(" · **License:** {}", l.join(", "));
    }
    if let Some(t) = str_of(pkg, "type") {
        md += &format!(" · **Type:** {t}");
    }
    md += "\n";

    if let Some(dl) = pkg.get("downloads").filter(|d| d.is_object()) {
        let n = |k: &str| dl.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        md += &format!(
            "**Downloads:** {} total · {}/month\n",
            format_number(n("total")),
            format_number(n("monthly"))
        );
    }
    if let Some(f) = num_of(pkg, "favers") {
        md += &format!("**Stars:** {}\n", format_number(f));
    }
    md += "\n";

    if let Some(authors) = latest
        .and_then(|v| v.get("authors"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let list: Vec<String> = authors
            .iter()
            .map(|a| {
                let name = a.get("name").and_then(Value::as_str).unwrap_or("undefined");
                match str_of(a, "email") {
                    Some(e) => format!("{name} <{e}>"),
                    None => name.to_string(),
                }
            })
            .collect();
        md += &format!("**Authors:** {}\n", list.join(", "));
    }
    if let Some(ms) = pkg
        .get("maintainers")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let names: Vec<&str> = ms
            .iter()
            .map(|m| m.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        md += &format!("**Maintainers:** {}\n", names.join(", "));
    }

    if let Some(h) = latest.and_then(|v| str_of(v, "homepage")) {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(r) = str_of(pkg, "repository") {
        md += &format!("**Repository:** {r}\n");
    } else if let Some(u) = latest
        .and_then(|v| v.get("source"))
        .and_then(|s| str_of(s, "url"))
    {
        md += &format!("**Repository:** {}\n", u.strip_suffix(".git").unwrap_or(u));
    }

    let (stars, forks) = (num_of(pkg, "github_stars"), num_of(pkg, "github_forks"));
    if stars.is_some() || forks.is_some() {
        let mut stats = Vec::new();
        if let Some(s) = stars {
            stats.push(format!("{} stars", format_number(s)));
        }
        if let Some(f) = forks {
            stats.push(format!("{} forks", format_number(f)));
        }
        if let Some(i) = pkg
            .get("github_open_issues")
            .filter(|v| v.as_f64().is_some_and(|n| n != 0.0))
        {
            stats.push(format!("{i} open issues"));
        }
        md += &format!("**GitHub:** {}\n", stats.join(" · "));
    }

    for (key, title) in [
        ("require", "Requirements"),
        ("require-dev", "Dev Requirements"),
    ] {
        if let Some(deps) = latest
            .and_then(|v| v.get(key))
            .and_then(Value::as_object)
            .filter(|o| !o.is_empty())
        {
            md += &format!("\n## {title}\n\n");
            for (dep, version) in deps {
                let version = version
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| version.to_string());
                md += &format!("- {dep}: {version}\n");
            }
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "packagist",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Packagist API".into()],
            ..Default::default()
        },
    )))
}
