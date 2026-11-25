//! Artifact Hub packages via the API (omp `web/scrapers/artifacthub.ts`).
//! Supports Helm charts, OLM operators, Falco rules, OPA policies, etc.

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

/// JS template interpolation of a JSON value (missing → "undefined").
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.as_f64().map(|f| f.to_string()).unwrap_or_default(),
        Some(other) => other.to_string(),
    }
}

/// JS truthiness for a JSON number field.
fn truthy_num(v: &Value, k: &str) -> Option<f64> {
    v.get(k)
        .and_then(Value::as_f64)
        .filter(|n| *n != 0.0 && !n.is_nan())
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/packages/([^/]+)/([^/]+)/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "artifacthub.io" && host != "www.artifacthub.io" {
        return Ok(None);
    }
    let Some(m) = PKG.captures(parsed.path()) else {
        return Ok(None);
    };
    let (kind, repo, name) = (&m[1], &m[2], &m[3]);
    let fetched_at = now_iso();

    let api_url = format!("https://artifacthub.io/api/v1/packages/{kind}/{repo}/{name}");
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(pkg) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let s = |v: &Value, k: &str| -> Option<String> {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let truthy = |k: &str| {
        pkg.get(k)
            .is_some_and(|v| v.as_bool().unwrap_or(!v.is_null()))
    };

    let display_name = s(&pkg, "display_name").unwrap_or_else(|| js(pkg.get("name")));
    let kind_label = format_kind_label(kind);

    let mut md = format!("# {display_name}\n\n");
    if let Some(d) = s(&pkg, "description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Type:** {kind_label}");
    md += &format!(" · **Version:** {}", js(pkg.get("version")));
    if let Some(v) = s(&pkg, "app_version") {
        md += &format!(" · **App Version:** {v}");
    }
    if let Some(l) = s(&pkg, "license") {
        md += &format!(" · **License:** {l}");
    }
    md += "\n";

    let mut badges = Vec::new();
    if truthy("official") {
        badges.push("Official".to_string());
    }
    if truthy("signed") {
        badges.push("Signed".to_string());
    }
    if let Some(stars) = truthy_num(&pkg, "stars") {
        badges.push(format!("{} stars", format_number(stars)));
    }
    if !badges.is_empty() {
        md += &format!("**{}**\n", badges.join(" · "));
    }
    md += "\n";

    // omp throws (→ null) when `repository` is missing.
    let Some(repository) = pkg.get("repository").filter(|r| !r.is_null()) else {
        return Ok(None);
    };
    let repo_display = s(repository, "organization_display_name")
        .or_else(|| s(repository, "display_name"))
        .unwrap_or_else(|| js(repository.get("name")));
    md += &format!("**Repository:** {repo_display}");
    if let Some(u) = s(repository, "url") {
        md += &format!(" ([{u}]({u}))");
    }
    md += "\n";

    if let Some(h) = s(&pkg, "home_url") {
        md += &format!("**Homepage:** {h}\n");
    }
    if let Some(k) = pkg
        .get("keywords")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let k: Vec<String> = k.iter().map(|v| js(Some(v))).collect();
        md += &format!("**Keywords:** {}\n", k.join(", "));
    }
    if let Some(ms) = pkg
        .get("maintainers")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let names: Vec<String> = ms
            .iter()
            .map(|m| {
                m.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        md += &format!("**Maintainers:** {}\n", names.join(", "));
    }

    if let Some(sec) = pkg.get("security_report_summary").filter(|v| !v.is_null()) {
        let parts: Vec<String> = ["critical", "high", "medium", "low"]
            .iter()
            .filter_map(|k| truthy_num(sec, k).map(|n| format!("{n} {k}")))
            .collect();
        if !parts.is_empty() {
            md += &format!("**Security:** {}\n", parts.join(", "));
        }
    }

    if let Some(links) = pkg
        .get("links")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Links\n\n";
        for link in links {
            md += &format!("- [{}]({})\n", js(link.get("name")), js(link.get("url")));
        }
    }

    if let Some(install) = s(&pkg, "install") {
        md += &format!("\n## Installation\n\n```bash\n{}\n```\n", install.trim());
    }

    if let Some(vers) = pkg
        .get("available_versions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        md += "\n## Recent Versions\n\n";
        for ver in vers.iter().take(5) {
            let date = ver
                .get("ts")
                .and_then(Value::as_f64)
                .map(|ts| format_iso_date_ms((ts * 1000.0) as i64))
                .unwrap_or_default();
            md += &format!("- **{}** ({date})\n", js(ver.get("version")));
        }
    }

    if let Some(r) = s(&pkg, "readme") {
        md += &format!("\n---\n\n## README\n\n{r}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "artifacthub",
            fetched_at: &fetched_at,
            notes: vec![format!("Fetched via Artifact Hub API ({kind_label})")],
            ..Default::default()
        },
    )))
}

/// Convert kind slug to display label.
fn format_kind_label(kind: &str) -> String {
    let label = match kind {
        "helm" => "Helm Chart",
        "helm-plugin" => "Helm Plugin",
        "falco" => "Falco Rules",
        "opa" => "OPA Policy",
        "olm" => "OLM Operator",
        "tbaction" => "Tinkerbell Action",
        "krew" => "Krew Plugin",
        "tekton" => "Tekton Task",
        "tekton-pipeline" => "Tekton Pipeline",
        "keda" => "KEDA Scaler",
        "coredns" => "CoreDNS Plugin",
        "keptn" => "Keptn Integration",
        "container" => "Container Image",
        "kubewarden" => "Kubewarden Policy",
        "gatekeeper" => "Gatekeeper Policy",
        "kyverno" => "Kyverno Policy",
        "knative-client" => "Knative Client Plugin",
        "backstage" => "Backstage Plugin",
        "argo" => "Argo Template",
        "kubearmor" => "KubeArmor Policy",
        "kcl" => "KCL Module",
        "headlamp" => "Headlamp Plugin",
        "inspektor" => "Inspektor Gadget",
        "meshery-design" => "Meshery Design",
        "opencost-plugin" => "OpenCost Plugin",
        "radius" => "Radius Recipe",
        _ => {
            let mut c = kind.chars();
            return match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect(),
                None => String::new(),
            };
        }
    };
    label.to_string()
}
