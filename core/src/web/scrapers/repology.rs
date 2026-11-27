//! Repology cross-distro package versions via its API (omp `web/scrapers/repology.ts`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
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

fn status_indicator(status: &str) -> &'static str {
    match status {
        "newest" => "✅",
        "devel" => "🚧",
        "unique" => "🔵",
        "outdated" => "🔴",
        "legacy" => "⚠\u{FE0F}",
        "rolling" => "🔄",
        _ => "➖",
    }
}

const REPO_NAMES: [(&str, &str); 29] = [
    ("arch", "Arch Linux"),
    ("aur", "AUR"),
    ("debian_unstable", "Debian Unstable"),
    ("debian_stable", "Debian Stable"),
    ("ubuntu_24_04", "Ubuntu 24.04"),
    ("ubuntu_22_04", "Ubuntu 22.04"),
    ("fedora_rawhide", "Fedora Rawhide"),
    ("fedora_40", "Fedora 40"),
    ("gentoo", "Gentoo"),
    ("nix_unstable", "Nixpkgs Unstable"),
    ("nix_stable", "Nixpkgs Stable"),
    ("homebrew", "Homebrew"),
    ("macports", "MacPorts"),
    ("alpine_edge", "Alpine Edge"),
    ("freebsd", "FreeBSD"),
    ("openbsd", "OpenBSD"),
    ("void_x86_64", "Void Linux"),
    ("opensuse_tumbleweed", "openSUSE Tumbleweed"),
    ("msys2_mingw", "MSYS2"),
    ("chocolatey", "Chocolatey"),
    ("winget", "Winget"),
    ("scoop", "Scoop"),
    ("conda_main", "Conda"),
    ("pypi", "PyPI"),
    ("crates_io", "Crates.io"),
    ("npm", "npm"),
    ("rubygems", "RubyGems"),
    ("cpan", "CPAN"),
    ("hackage", "Hackage"),
];

/// Display name for a repository id: exact map hit, then prefix hit, else title-cased words.
fn prettify_repo(repo: &str) -> String {
    if let Some((_, v)) = REPO_NAMES.iter().find(|(k, _)| *k == repo) {
        return (*v).into();
    }
    if let Some((_, v)) = REPO_NAMES.iter().find(|(k, _)| repo.starts_with(k)) {
        return (*v).into();
    }
    repo.split('_')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join(" ")
}

const STATUS_ORDER: [&str; 10] = [
    "newest",
    "unique",
    "devel",
    "rolling",
    "outdated",
    "legacy",
    "noscheme",
    "incorrect",
    "untrusted",
    "ignored",
];

/// Approximation of JS `localeCompare` (case-insensitive first, then code points).
fn locale_compare(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PROJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/project/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "repology.org" && host != "www.repology.org" {
        return Ok(None);
    }
    let Some(m) = PROJECT.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(package_name) = urlencoding::decode(&m[1]).map(|s| s.into_owned()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!(
        "https://repology.org/api/v1/project/{}",
        urlencoding::encode(&package_name)
    );
    let opts = LoadPageOptions::timeout(timeout)
        .header("Accept", "application/json")
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
        );
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(packages) = data.as_array().filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    let str_of = |p: &Value, k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();

    let mut newest: Vec<String> = Vec::new();
    let mut summary: Option<String> = None;
    let mut licenses: Vec<String> = Vec::new();
    let mut categories: Vec<String> = Vec::new();
    for pkg in packages {
        let status = str_of(pkg, "status");
        if status == "newest" || status == "unique" {
            let v = str_of(pkg, "version");
            if !newest.contains(&v) {
                newest.push(v);
            }
        }
        if summary.is_none()
            && let Some(s) = pkg
                .get("summary")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            summary = Some(s.to_string());
        }
        let strs = |k: &str| -> Vec<String> {
            pkg.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        let pl = strs("licenses");
        if !pl.is_empty() && licenses.is_empty() {
            licenses = pl;
        }
        for cat in strs("categories") {
            if !categories.contains(&cat) {
                categories.push(cat);
            }
        }
    }
    if newest.is_empty() {
        newest.push(str_of(&packages[0], "version"));
    }

    let mut status_counts: HashMap<String, usize> = HashMap::new();
    for pkg in packages {
        *status_counts.entry(str_of(pkg, "status")).or_default() += 1;
    }

    let mut md = format!("# {package_name}\n\n");
    if let Some(s) = &summary {
        md += &format!("{s}\n\n");
    }
    let joined = newest.join(", ");
    md += &format!(
        "**Newest Version:** {}\n",
        if joined.is_empty() {
            "unknown"
        } else {
            &joined
        }
    );
    md += &format!("**Repositories:** {}\n", packages.len());
    if !licenses.is_empty() {
        md += &format!("**License:** {}\n", licenses.join(", "));
    }
    if !categories.is_empty() {
        md += &format!("**Categories:** {}\n", categories.join(", "));
    }
    md += "\n";

    md += "## Version Status Summary\n\n";
    for status in STATUS_ORDER {
        if let Some(n) = status_counts.get(status).filter(|n| **n > 0) {
            md += &format!("- {} **{status}**: {n} repos\n", status_indicator(status));
        }
    }
    md += "\n";

    let priority = |s: &str| STATUS_ORDER.iter().position(|x| *x == s).unwrap_or(10);
    let mut sorted: Vec<&Value> = packages.iter().collect();
    sorted.sort_by(|a, b| {
        priority(&str_of(a, "status"))
            .cmp(&priority(&str_of(b, "status")))
            .then_with(|| locale_compare(&str_of(a, "repo"), &str_of(b, "repo")))
    });

    md += "## Package Versions by Repository\n\n";
    md += "| Repository | Version | Status |\n";
    md += "|------------|---------|--------|\n";
    let mut shown: HashSet<String> = HashSet::new();
    let mut count = 0;
    for pkg in sorted {
        let repo = str_of(pkg, "repo");
        let subrepo = str_of(pkg, "subrepo");
        let key = if subrepo.is_empty() {
            repo.clone()
        } else {
            format!("{repo}/{subrepo}")
        };
        if !shown.insert(key) {
            continue;
        }
        let orig = str_of(pkg, "origversion");
        let version = if orig.is_empty() {
            str_of(pkg, "version")
        } else {
            orig
        };
        let status = str_of(pkg, "status");
        md += &format!(
            "| {} | `{version}` | {} {status} |\n",
            prettify_repo(&repo),
            status_indicator(&status)
        );
        count += 1;
        if count >= 15 {
            break;
        }
    }
    if packages.len() > 15 {
        md += &format!("\n[…{} repositories elided…]\n", packages.len() - 15);
    }
    md += &format!("\n---\n\n[View on Repology]({url})\n");

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "repology",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Repology API".into()],
            ..Default::default()
        },
    )))
}
