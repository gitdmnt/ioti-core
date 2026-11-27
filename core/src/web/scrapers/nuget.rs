//! NuGet packages via the registration + search APIs (omp `web/scrapers/nuget.ts`).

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

fn page_items(page: &Value) -> Option<&Vec<Value>> {
    page.get("items").and_then(Value::as_array)
}

fn entry_str<'v>(entry: &'v Value, k: &str) -> Option<&'v str> {
    entry
        .get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^/packages/([^/]+)(?:/([^/]+))?").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "www.nuget.org" && host != "nuget.org" {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let requested_version = match m.get(2) {
        Some(v) => match urlencoding::decode(v.as_str()) {
            Ok(v) => Some(v.into_owned()),
            Err(_) => return Ok(None),
        },
        None => None,
    };
    let fetched_at = now_iso();

    // The download-stats search is independent of the registration walk; start it now.
    let search_url = format!(
        "https://api.nuget.org/v3/query?q=packageid:{}&prerelease=true&take=1",
        urlencoding::encode(&package_name)
    );
    let search_cancel = cx.cancel.clone();
    let search = crate::web::guard::spawn(async move {
        let opts = LoadPageOptions::timeout(timeout.min(5.0));
        load_page(&search_url, &opts, &search_cancel).await
    });

    let api_url = format!(
        "https://api.nuget.org/v3/registration5-gz-semver2/{}/index.json",
        package_name.to_lowercase()
    );
    let opts = LoadPageOptions::timeout(timeout);
    let short_opts = LoadPageOptions::timeout(timeout.min(5.0));
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(index) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(pages) = page_items(&index).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };

    let mut latest_page = pages[pages.len() - 1].clone();
    if page_items(&latest_page).is_none()
        && let Some(id) = entry_str(&latest_page, "@id")
    {
        let page_result = load_page(id, &opts, &cx.cancel).await?;
        if !page_result.ok {
            return Ok(None);
        }
        let Some(fetched) = try_parse_json::<Value>(&page_result.content) else {
            return Ok(None);
        };
        latest_page = fetched;
    }
    let Some(latest_items) = page_items(&latest_page).filter(|i| !i.is_empty()) else {
        return Ok(None);
    };

    let version_of = |item: &Value| {
        item.pointer("/catalogEntry/version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
    };
    let mut target: Option<Value> = None;
    if let Some(requested) = &requested_version {
        let requested = requested.to_lowercase();
        for page in pages {
            let mut fetched_items = None;
            if page_items(page).is_none()
                && let Some(id) = entry_str(page, "@id")
            {
                let page_result = load_page(id, &short_opts, &cx.cancel).await?;
                if page_result.ok
                    && let Some(fetched) = try_parse_json::<Value>(&page_result.content)
                {
                    fetched_items = fetched.get("items").and_then(Value::as_array).cloned();
                }
            }
            let items = page_items(page).or(fetched_items.as_ref());
            if let Some(found) = items.and_then(|i| i.iter().find(|it| version_of(it) == requested))
            {
                target = found.get("catalogEntry").cloned();
                break;
            }
        }
    }
    let Some(entry) = target.or_else(|| {
        latest_items[latest_items.len() - 1]
            .get("catalogEntry")
            .cloned()
    }) else {
        return Ok(None);
    };

    let mut total_downloads = None;
    if let Ok(search_result) = search.await {
        let search_result = search_result?;
        if search_result.ok
            && let Some(data) = try_parse_json::<Value>(&search_result.content)
        {
            total_downloads = data
                .pointer("/data/0/totalDownloads")
                .and_then(Value::as_f64);
        }
    }

    let s = |k: &str| entry_str(&entry, k);
    let mut md = format!(
        "# {}\n\n",
        entry
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("undefined")
    );
    if let Some(d) = s("description") {
        md += &format!("{d}\n\n");
    }
    md += &format!(
        "**Version:** {}",
        entry
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("undefined")
    );
    if let Some(l) = s("licenseExpression") {
        md += &format!(" · **License:** {l}");
    } else if let Some(l) = s("licenseUrl") {
        md += &format!(" · **License:** [View]({l})");
    }
    md += "\n";
    if let Some(n) = total_downloads {
        md += &format!("**Total Downloads:** {}\n", format_number(n));
    }
    if let Some(a) = s("authors") {
        md += &format!("**Authors:** {a}\n");
    }
    if let Some(p) = s("projectUrl") {
        md += &format!("**Project URL:** {p}\n");
    }
    if let Some(tags) = entry
        .get("tags")
        .and_then(Value::as_array)
        .filter(|t| !t.is_empty())
    {
        let tags: Vec<&str> = tags.iter().filter_map(Value::as_str).collect();
        md += &format!("**Tags:** {}\n", tags.join(", "));
    }
    if let Some(p) = s("published") {
        md += &format!("**Published:** {}\n", format_iso_date(p));
    }

    if let Some(groups) = entry.get("dependencyGroups").and_then(Value::as_array) {
        let deps_of = |g: &Value| {
            g.get("dependencies")
                .and_then(Value::as_array)
                .filter(|d| !d.is_empty())
                .cloned()
        };
        if groups.iter().any(|g| deps_of(g).is_some()) {
            md += "\n## Dependencies\n\n";
            for group in groups {
                let Some(deps) = deps_of(group) else {
                    continue;
                };
                let framework = entry_str(group, "targetFramework").unwrap_or("All Frameworks");
                md += &format!("### {framework}\n\n");
                for dep in &deps {
                    md += &format!(
                        "- {} ({})\n",
                        dep.get("id").and_then(Value::as_str).unwrap_or("undefined"),
                        dep.get("range")
                            .and_then(Value::as_str)
                            .unwrap_or("undefined")
                    );
                }
                md += "\n";
            }
        }
    }

    if latest_items.len() > 1 {
        md += "## Recent Versions\n\n";
        for item in latest_items.iter().rev().take(5) {
            let e = item.get("catalogEntry");
            let published = e
                .and_then(|e| e.get("published"))
                .and_then(Value::as_str)
                .map(format_iso_date)
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "unknown".into());
            let version = e
                .and_then(|e| e.get("version"))
                .and_then(Value::as_str)
                .unwrap_or("undefined");
            md += &format!("- **{version}** ({published})\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "nuget",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via NuGet API".into()],
            ..Default::default()
        },
    )))
}
