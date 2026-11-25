//! Terraform Registry modules and providers via the registry API (omp `web/scrapers/terraform.ts`).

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

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static MODULE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/modules/([^/]+)/([^/]+)/([^/]+)").unwrap());
    static PROVIDER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/providers/([^/]+)/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed
        .host_str()
        .unwrap_or("")
        .contains("registry.terraform.io")
    {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let path = parsed.path();
    if let Some(m) = MODULE.captures(path) {
        return handle_module(url, &m[1], &m[2], &m[3], timeout, cx, &fetched_at).await;
    }
    if let Some(m) = PROVIDER.captures(path) {
        return handle_provider(url, &m[1], &m[2], timeout, cx, &fetched_at).await;
    }
    Ok(None)
}

/// JS template interpolation of a JSON field (`undefined` when missing).
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn non_empty<'v>(v: &'v Value, k: &str) -> Option<&'v str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// JS `new Date(s).toLocaleDateString()` in the en-US default locale (`M/D/YYYY`, local time).
fn locale_date(s: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%-m/%-d/%Y")
                .to_string()
        })
        .unwrap_or_else(|_| "Invalid Date".into())
}

fn downloads(v: &Value) -> String {
    format_number(
        v.get("downloads")
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN),
    )
}

async fn fetch_json(api_url: &str, timeout: f64, cx: &WebCx) -> Result<Option<Value>, Aborted> {
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    Ok(try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()))
}

fn finish(url: &str, md: &str, fetched_at: &str) -> Option<RenderResult> {
    Some(build_result(
        md,
        ResultOpts {
            url,
            method: "terraform",
            fetched_at,
            notes: vec!["Fetched via Terraform Registry API".into()],
            ..Default::default()
        },
    ))
}

async fn handle_module(
    url: &str,
    namespace: &str,
    name: &str,
    provider: &str,
    timeout: f64,
    cx: &WebCx,
    fetched_at: &str,
) -> Result<Option<RenderResult>, Aborted> {
    let api_url = format!("https://registry.terraform.io/v1/modules/{namespace}/{name}/{provider}");
    let Some(m) = fetch_json(&api_url, timeout, cx).await? else {
        return Ok(None);
    };
    let (ns, nm, pv, ver) = (
        js(m.get("namespace")),
        js(m.get("name")),
        js(m.get("provider")),
        js(m.get("version")),
    );

    let mut md = format!("# {ns}/{nm}/{pv}\n\n");
    if let Some(d) = non_empty(&m, "description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Version:** {ver}");
    if m.get("verified").and_then(Value::as_bool) == Some(true) {
        md += " ✓ Verified";
    }
    md += "\n";
    md += &format!("**Downloads:** {}\n", downloads(&m));
    if let Some(p) = non_empty(&m, "published_at") {
        md += &format!("**Published:** {}\n", locale_date(p));
    }
    if let Some(s) = non_empty(&m, "source") {
        md += &format!("**Source:** {s}\n");
    }
    md += "\n";

    md += &format!(
        "## Usage\n\n```hcl\nmodule \"{nm}\" {{\n  source  = \"{ns}/{nm}/{pv}\"\n  version = \"{ver}\"\n}}\n```\n\n"
    );

    let root = m.get("root");
    let inputs = arr(root.and_then(|r| r.get("inputs")));
    if !inputs.is_empty() {
        md += &format!("## Inputs ({})\n\n", inputs.len());
        md += "| Name | Type | Required | Description |\n";
        md += "|------|------|----------|-------------|\n";
        for input in inputs.iter().take(30) {
            let required = match input.get("required") {
                Some(Value::Null) | None => input.get("default").is_none(),
                Some(Value::Bool(b)) => *b,
                Some(_) => true,
            };
            let ty = match input.get("type") {
                None | Some(Value::Null) => "any".to_string(),
                v => js(v),
            };
            let desc = input
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc = truncate(&desc.replace('|', "\\|").replace('\n', " "), 80);
            md += &format!(
                "| {} | `{ty}` | {} | {desc} |\n",
                js(input.get("name")),
                if required { "Yes" } else { "No" }
            );
        }
        if inputs.len() > 30 {
            md += &format!("\n[…{} inputs elided…]\n", inputs.len() - 30);
        }
        md += "\n";
    }

    let outputs = arr(root.and_then(|r| r.get("outputs")));
    if !outputs.is_empty() {
        md += &format!("## Outputs ({})\n\n", outputs.len());
        for output in outputs.iter().take(20) {
            md += &format!("- **{}**", js(output.get("name")));
            if let Some(d) = non_empty(output, "description") {
                md += &format!(": {}", truncate(&d.replace('\n', " "), 100));
            }
            md += "\n";
        }
        if outputs.len() > 20 {
            md += &format!("\n[…{} outputs elided…]\n", outputs.len() - 20);
        }
        md += "\n";
    }

    let deps = arr(root.and_then(|r| r.get("dependencies")));
    if !deps.is_empty() {
        md += &format!("## Dependencies ({})\n\n", deps.len());
        for dep in deps.iter().take(15) {
            md += &format!("- **{}**: {}", js(dep.get("name")), js(dep.get("source")));
            if let Some(v) = non_empty(dep, "version") {
                md += &format!(" ({v})");
            }
            md += "\n";
        }
        if deps.len() > 15 {
            md += &format!("\n[…{} dependencies elided…]\n", deps.len() - 15);
        }
        md += "\n";
    }

    let resources = arr(root.and_then(|r| r.get("resources")));
    if !resources.is_empty() {
        md += &format!("## Resources ({})\n\n", resources.len());
        for res in resources.iter().take(20) {
            md += &format!("- `{}` ({})\n", js(res.get("type")), js(res.get("name")));
        }
        if resources.len() > 20 {
            md += &format!("\n[…{} resources elided…]\n", resources.len() - 20);
        }
        md += "\n";
    }

    let subs = arr(m.get("submodules"));
    if !subs.is_empty() {
        md += &format!("## Submodules ({})\n\n", subs.len());
        for sub in subs.iter().take(10) {
            md += &format!("- **{}**: `{}`\n", js(sub.get("name")), js(sub.get("path")));
        }
        if subs.len() > 10 {
            md += &format!("\n[…{} submodules elided…]\n", subs.len() - 10);
        }
    }

    Ok(finish(url, &md, fetched_at))
}

async fn handle_provider(
    url: &str,
    namespace: &str,
    ty: &str,
    timeout: f64,
    cx: &WebCx,
    fetched_at: &str,
) -> Result<Option<RenderResult>, Aborted> {
    let api_url = format!("https://registry.terraform.io/v1/providers/{namespace}/{ty}");
    let Some(p) = fetch_json(&api_url, timeout, cx).await? else {
        return Ok(None);
    };
    let (ns, nm, ver) = (
        js(p.get("namespace")),
        js(p.get("name")),
        js(p.get("version")),
    );

    let mut md = format!("# {ns}/{nm}\n\n");
    if let Some(d) = non_empty(&p, "description") {
        md += &format!("{d}\n\n");
    }
    md += &format!("**Version:** {ver}\n");
    if let Some(t) = non_empty(&p, "tier") {
        md += &format!("**Tier:** {t}\n");
    }
    md += &format!("**Downloads:** {}\n", downloads(&p));
    if let Some(d) = non_empty(&p, "published_at") {
        md += &format!("**Published:** {}\n", locale_date(d));
    }
    if let Some(s) = non_empty(&p, "source") {
        md += &format!("**Source:** {s}\n");
    }
    md += "\n";

    md += &format!(
        "## Usage\n\n```hcl\nterraform {{\n  required_providers {{\n    {nm} = {{\n      source  = \"{ns}/{nm}\"\n      version = \"~> {ver}\"\n    }}\n  }}\n}}\n\nprovider \"{nm}\" {{\n  # Configuration options\n}}\n```\n\n"
    );

    let docs = arr(p.get("docs"));
    if !docs.is_empty() {
        // Insertion-ordered grouping (JS Map).
        let mut categories: Vec<(String, Vec<&Value>)> = Vec::new();
        for doc in docs {
            let cat = non_empty(doc, "category").unwrap_or("other").to_string();
            match categories.iter_mut().find(|(c, _)| *c == cat) {
                Some((_, list)) => list.push(doc),
                None => categories.push((cat, vec![doc])),
            }
        }
        md += "## Documentation\n\n";
        for (category, docs) in &categories {
            let mut chars = category.chars();
            let title = chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default();
            md += &format!("### {title} ({})\n\n", docs.len());
            for doc in docs.iter().take(15) {
                md += &format!(
                    "- [{}](https://registry.terraform.io/providers/{namespace}/{ty}/latest/docs/{}/{})\n",
                    js(doc.get("title")),
                    js(doc.get("category")),
                    js(doc.get("slug"))
                );
            }
            if docs.len() > 15 {
                md += &format!("\n[…{} documents elided…]\n", docs.len() - 15);
            }
            md += "\n";
        }
    }

    Ok(finish(url, &md, fetched_at))
}
