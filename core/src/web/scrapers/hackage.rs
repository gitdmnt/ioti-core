//! Hackage (Haskell package registry) via its JSON API and cabal files (omp `web/scrapers/hackage.ts`).

use std::cmp::Ordering;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn extract_cabal_field(content: &str, field: &str) -> Option<String> {
    let re = Regex::new(&format!(r"(?im)^{}:\s*(.*)$", regex::escape(field))).ok()?;
    re.captures(content).map(|m| m[1].trim().to_string())
}

fn extract_cabal_description(content: &str) -> Option<String> {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^description:\s*").unwrap());
    let lines: Vec<&str> = content.split('\n').collect();
    let start = lines
        .iter()
        .position(|l| l.to_lowercase().starts_with("description:"))?;
    let mut chunks = vec![PREFIX.replace(lines[start], "").trim().to_string()];
    for line in &lines[start + 1..] {
        if !line.starts_with("  ") {
            break;
        }
        chunks.push(line.trim().to_string());
    }
    Some(chunks.join("\n").trim().to_string()).filter(|d| !d.is_empty())
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn compare_digits(a: &str, b: &str) -> Ordering {
    let na = a.trim_start_matches('0');
    let nb = b.trim_start_matches('0');
    let (na, nb) = (
        if na.is_empty() { "0" } else { na },
        if nb.is_empty() { "0" } else { nb },
    );
    na.len().cmp(&nb.len()).then_with(|| na.cmp(nb))
}

fn parse_version(v: &str) -> (Vec<&str>, Option<Vec<&str>>) {
    let t = v.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t);
    let t = t.split_once('+').map_or(t, |(a, _)| a);
    match t.split_once('-') {
        None => (t.split('.').collect(), None),
        Some((core, pre)) => (core.split('.').collect(), Some(pre.split('.').collect())),
    }
}

/// pi-utils `compareVersions`: numeric core segments, then SemVer prerelease ordering.
fn compare_versions(a: &str, b: &str) -> Ordering {
    let (ca, pa) = parse_version(a);
    let (cb, pb) = parse_version(b);
    for i in 0..ca.len().max(cb.len()) {
        let sa = ca.get(i).copied().filter(|s| is_digits(s)).unwrap_or("0");
        let sb = cb.get(i).copied().filter(|s| is_digits(s)).unwrap_or("0");
        let r = compare_digits(sa, sb);
        if r != Ordering::Equal {
            return r;
        }
    }
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            for i in 0..a.len().max(b.len()) {
                let (Some(ia), Some(ib)) = (a.get(i), b.get(i)) else {
                    return if a.get(i).is_none() {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    };
                };
                let (an, bn) = (is_digits(ia), is_digits(ib));
                if an && bn {
                    let r = compare_digits(ia, ib);
                    if r != Ordering::Equal {
                        return r;
                    }
                } else if an != bn {
                    return if an {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    };
                } else if ia != ib {
                    return ia.cmp(ib);
                }
            }
            Ordering::Equal
        }
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/package/([^/]+)(?:/|$)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("hackage.haskell.org") {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_id) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let enc = urlencoding::encode(&package_id);

    let version_url = format!("https://hackage.haskell.org/package/{enc}.json");
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let version_result = load_page(&version_url, &opts, &cx.cancel).await?;
    if !version_result.ok {
        return Ok(None);
    }
    let Some(version_map) = try_parse_json::<Value>(&version_result.content) else {
        return Ok(None);
    };
    let Some(map) = version_map.as_object() else {
        return Ok(None);
    };
    let mut versions: Vec<&str> = map.keys().map(String::as_str).collect();
    versions.sort_by(|a, b| compare_versions(a, b));
    let Some(latest) = versions.last().copied() else {
        return Ok(None);
    };

    let cabal_url = format!("https://hackage.haskell.org/package/{enc}-{latest}/{enc}.cabal");
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "text/plain");
    let cabal = load_page(&cabal_url, &opts, &cx.cancel).await?;
    if !cabal.ok {
        return Ok(None);
    }
    let c = &cabal.content;
    let field = |f: &str| extract_cabal_field(c, f).filter(|s| !s.is_empty());

    let mut md = format!(
        "# {}\n\n",
        field("name").unwrap_or_else(|| package_id.clone())
    );
    if let Some(s) = field("synopsis") {
        md += &format!("{s}\n\n");
    }
    md += &format!(
        "**Version:** {}",
        field("version").unwrap_or_else(|| latest.to_string())
    );
    if let Some(l) = field("license") {
        md += &format!(" · **License:** {l}");
    }
    md += "\n";
    for (key, label) in [
        ("author", "Author"),
        ("maintainer", "Maintainer"),
        ("category", "Category"),
        ("stability", "Stability"),
        ("homepage", "Homepage"),
        ("bug-reports", "Bug Reports"),
    ] {
        if let Some(v) = field(key) {
            md += &format!("**{label}:** {v}\n");
        }
    }
    if let Some(d) = extract_cabal_description(c) {
        md += &format!("\n## Description\n\n{d}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "hackage",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Hackage API".into()],
            ..Default::default()
        },
    )))
}
