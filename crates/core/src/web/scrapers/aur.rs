//! AUR (Arch User Repository) packages via the RPC API (omp `web/scrapers/aur.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date_ms,
    format_number, load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// JS template interpolation of a JSON field (`undefined` when missing).
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn date_of_secs(v: Option<&Value>) -> String {
    v.and_then(Value::as_f64)
        .map(|s| format_iso_date_ms((s * 1000.0) as i64))
        .unwrap_or_default()
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/packages/([^/?#]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("aur.archlinux.org") {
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
        "https://aur.archlinux.org/rpc/?v=5&type=info&arg={}",
        urlencoding::encode(&package_name)
    );
    let opts = LoadPageOptions::timeout(timeout);
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if data.get("resultcount").and_then(Value::as_f64) == Some(0.0) {
        return Ok(None);
    }
    let Some(pkg) = data
        .get("results")
        .and_then(|r| r.get(0))
        .filter(|p| !p.is_null())
    else {
        return Ok(None);
    };
    let s = |k: &str| pkg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let list = |k: &str| -> Vec<String> {
        pkg.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| js(Some(v))).collect())
            .unwrap_or_default()
    };

    let name = js(pkg.get("Name"));
    let mut md = format!("# {name}\n\n");
    if let Some(d) = s("Description") {
        md += &format!("{d}\n\n");
    }

    md += &format!("**Version:** {}", js(pkg.get("Version")));
    if let Some(ood) = pkg
        .get("OutOfDate")
        .and_then(Value::as_f64)
        .filter(|n| *n != 0.0)
    {
        md += &format!(
            " (flagged out-of-date: {})",
            format_iso_date_ms((ood * 1000.0) as i64)
        );
    }
    md += "\n";

    match s("Maintainer") {
        Some(m) => md += &format!("**Maintainer:** [{m}](https://aur.archlinux.org/account/{m})\n"),
        None => md += "**Maintainer:** Orphaned\n",
    }

    let votes = pkg
        .get("NumVotes")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    let popularity = pkg.get("Popularity").and_then(Value::as_f64).unwrap_or(0.0);
    md += &format!(
        "**Votes:** {} · **Popularity:** {popularity:.2}\n",
        format_number(votes)
    );

    md += &format!(
        "**Last Updated:** {} · **First Submitted:** {}\n",
        date_of_secs(pkg.get("LastModified")),
        date_of_secs(pkg.get("FirstSubmitted"))
    );

    let license = list("License");
    if !license.is_empty() {
        md += &format!("**License:** {}\n", license.join(", "));
    }
    if let Some(u) = s("URL") {
        md += &format!("**Upstream:** {u}\n");
    }
    let keywords = list("Keywords");
    if !keywords.is_empty() {
        md += &format!("**Keywords:** {}\n", keywords.join(", "));
    }

    let sections: [(&str, &str, bool); 7] = [
        ("Depends", "Dependencies", true),
        ("MakeDepends", "Make Dependencies", true),
        ("OptDepends", "Optional Dependencies", false),
        ("CheckDepends", "Check Dependencies", false),
        ("Provides", "Provides", false),
        ("Conflicts", "Conflicts", false),
        ("Replaces", "Replaces", false),
    ];
    for (key, title, counted) in sections {
        let items = list(key);
        if items.is_empty() {
            continue;
        }
        if counted {
            md += &format!("\n## {title} ({})\n\n", items.len());
        } else {
            md += &format!("\n## {title}\n\n");
        }
        for item in &items {
            md += &format!("- {item}\n");
        }
    }

    let base = js(pkg.get("PackageBase"));
    md += "\n---\n\n## Installation\n\n";
    md += "```bash\n";
    md += "# Using an AUR helper (e.g., yay, paru)\n";
    md += &format!("yay -S {name}\n\n");
    md += "# Manual installation\n";
    md += &format!("git clone https://aur.archlinux.org/{base}.git\n");
    md += &format!("cd {base}\n");
    md += "makepkg -si\n";
    md += "```\n";

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "aur",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via AUR RPC API".into()],
            ..Default::default()
        },
    )))
}
