//! Homebrew formula and cask pages via the formulae.brew.sh API (omp `web/scrapers/brew.ts`).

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

/// Sum of the 30-day install counts, if present.
fn install_count(item: &Value) -> Option<f64> {
    let counts = item.pointer("/analytics/install/30d")?.as_object()?;
    Some(counts.values().filter_map(Value::as_f64).sum())
}

fn str_of<'v>(v: &'v Value, k: &str) -> Option<&'v str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn list_section(md: &mut String, title: &str, items: Option<&Value>) {
    if let Some(items) = items.and_then(Value::as_array).filter(|a| !a.is_empty()) {
        *md += &format!("\n## {title}\n\n");
        for item in items {
            *md += &format!("- {}\n", item.as_str().unwrap_or(""));
        }
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static FORMULA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/formula/([^/]+)/?$").unwrap());
    static CASK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/cask/([^/]+)/?$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("formulae.brew.sh") {
        return Ok(None);
    }
    let path = parsed.path();
    let (is_formula, raw) = if let Some(m) = FORMULA.captures(path) {
        (true, m[1].to_string())
    } else if let Some(m) = CASK.captures(path) {
        (false, m[1].to_string())
    } else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let Ok(name) = urlencoding::decode(&raw) else {
        return Ok(None);
    };
    let kind = if is_formula { "formula" } else { "cask" };
    let api_url = format!(
        "https://formulae.brew.sh/api/{kind}/{}.json",
        urlencoding::encode(&name)
    );
    let opts = LoadPageOptions::timeout(timeout);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(item) = try_parse_json::<Value>(&result.content).filter(Value::is_object) else {
        return Ok(None);
    };

    let mut md;
    if is_formula {
        let fname = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("undefined");
        md = format!("# {}\n\n", str_of(&item, "full_name").unwrap_or(fname));
        if let Some(d) = str_of(&item, "desc") {
            md += &format!("{d}\n\n");
        }
        let stable = item
            .pointer("/versions/stable")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        md += &format!("**Version:** {}", stable.unwrap_or("unknown"));
        if let Some(l) = str_of(&item, "license") {
            md += &format!(" · **License:** {l}");
        }
        md += "\n";
        if let Some(n) = install_count(&item) {
            md += &format!("**Installs (30d):** {}\n", format_number(n));
        }
        md += "\n";
        md += &format!("```bash\nbrew install {fname}\n```\n\n");
        if let Some(h) = str_of(&item, "homepage") {
            md += &format!("**Homepage:** {h}\n");
        }
        list_section(&mut md, "Dependencies", item.get("dependencies"));
        list_section(
            &mut md,
            "Build Dependencies",
            item.get("build_dependencies"),
        );
        list_section(&mut md, "Conflicts With", item.get("conflicts_with"));
        if let Some(c) = str_of(&item, "caveats") {
            md += &format!("\n## Caveats\n\n{c}\n");
        }
    } else {
        let token = item
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("undefined");
        let display = item
            .pointer("/name/0")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(token);
        md = format!("# {display}\n\n");
        if let Some(d) = str_of(&item, "desc") {
            md += &format!("{d}\n\n");
        }
        md += &format!(
            "**Version:** {}\n",
            str_of(&item, "version").unwrap_or("unknown")
        );
        if let Some(n) = install_count(&item) {
            md += &format!("**Installs (30d):** {}\n", format_number(n));
        }
        md += "\n";
        md += &format!("```bash\nbrew install --cask {token}\n```\n\n");
        if let Some(h) = str_of(&item, "homepage") {
            md += &format!("**Homepage:** {h}\n");
        }
        list_section(
            &mut md,
            "Conflicts With",
            item.pointer("/conflicts_with/cask"),
        );
        if let Some(c) = str_of(&item, "caveats") {
            md += &format!("\n## Caveats\n\n{c}\n");
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "brew",
            fetched_at: &fetched_at,
            notes: vec![format!("Fetched via Homebrew {kind} API")],
            ..Default::default()
        },
    )))
}
