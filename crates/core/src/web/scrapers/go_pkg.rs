//! pkg.go.dev pages via the module proxy API plus page parsing (omp `web/scrapers/go-pkg.ts`).

use futures::future::BoxFuture;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, html_to_basic_markdown,
    load_page, now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

fn text(el: ElementRef<'_>) -> String {
    el.text().collect::<String>().trim().to_string()
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.host_str() != Some("pkg.go.dev") {
        return Ok(None);
    }
    // Patterns: /module, /module@version, /module@version/subpackage
    let pathname = &parsed.path()[1..];
    if pathname.is_empty() {
        return Ok(None);
    }
    let (module_path, mut version) = match pathname.split_once('@') {
        Some((before, after)) => (
            before.to_string(),
            after.split('/').next().unwrap_or("").to_string(),
        ),
        None => (pathname.to_string(), "latest".to_string()),
    };

    let opts = LoadPageOptions::timeout(timeout);
    let mut module_info: Option<Value> = None;
    let proxy_url = if version == "latest" {
        format!(
            "https://proxy.golang.org/{}/@latest",
            urlencoding::encode(&module_path)
        )
    } else {
        format!(
            "https://proxy.golang.org/{}/@v/{}.info",
            urlencoding::encode(&module_path),
            urlencoding::encode(&version)
        )
    };
    let proxy_result = load_page(&proxy_url, &opts, &cx.cancel).await?;
    if proxy_result.ok {
        module_info = try_parse_json::<Value>(&proxy_result.content).filter(|v| !v.is_null());
        if version == "latest"
            && let Some(info) = &module_info
        {
            version = match info.get("Version") {
                Some(Value::String(v)) => v.clone(),
                Some(v) => v.to_string(),
                None => "undefined".into(),
            };
        }
    }

    let page = load_page(url, &opts, &cx.cancel).await?;
    if !page.ok {
        let status = page
            .status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".into());
        return Ok(Some(build_result(
            &format!("Failed to fetch pkg.go.dev page (status: {status})"),
            ResultOpts {
                url,
                final_url: Some(&page.final_url),
                method: "go-pkg",
                fetched_at: &now_iso(),
                notes: vec!["error".into()],
                content_type: Some("text/plain"),
                ..Default::default()
            },
        )));
    }

    let mut notes = Vec::new();
    let content = render_page(
        &page.content,
        &module_path,
        version,
        module_info.is_some(),
        &mut notes,
    );
    if let Some(info) = &module_info {
        let time = match info.get("Time") {
            Some(Value::String(t)) => t.clone(),
            Some(t) => t.to_string(),
            None => "undefined".into(),
        };
        notes.push(format!("published {time}"));
    }

    Ok(Some(build_result(
        &content,
        ResultOpts {
            url,
            final_url: Some(&page.final_url),
            method: "go-pkg",
            fetched_at: &now_iso(),
            notes,
            ..Default::default()
        },
    )))
}

fn render_page(
    html: &str,
    module_path: &str,
    mut version: String,
    have_module_info: bool,
    notes: &mut Vec<String>,
) -> String {
    let doc = Html::parse_document(html);
    let mut sections: Vec<String> = Vec::new();

    // Actual module path from the breadcrumb.
    let mut actual_module_path = module_path.to_string();
    if let Some(bc) = doc.select(&sel(".go-Breadcrumb")).next()
        && let Some(link) = bc.select(&sel("a[href^='/']")).next()
        && let Some(href) = link.value().attr("href").filter(|h| !h.is_empty())
    {
        actual_module_path = href[1..].split('@').next().unwrap_or("").to_string();
    }

    if !have_module_info && let Some(badge) = doc.select(&sel(".go-Chip")).next() {
        let t = text(badge);
        if t.starts_with('v') {
            version = t;
        }
    }

    let license = doc
        .select(&sel("a[data-test-id='UnitHeader-license']"))
        .next()
        .map(text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown".into());
    let import_path = doc
        .select(&sel("input[data-test-id='UnitHeader-importPath']"))
        .next()
        .and_then(|i| i.value().attr("value"))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| actual_module_path.clone());

    sections.push(format!("# {import_path}"));
    sections.push(String::new());
    sections.push(format!("**Module:** {actual_module_path}"));
    sections.push(format!("**Version:** {version}"));
    sections.push(format!("**License:** {license}"));
    sections.push(String::new());

    if let Some(syn) = doc.select(&sel(".go-Main-headerContent p")).next() {
        let t = text(syn);
        if !t.is_empty() {
            sections.extend(["## Synopsis".into(), String::new(), t, String::new()]);
        }
    }

    if let Some(doc_section) = doc.select(&sel("#section-documentation")).next() {
        sections.push("## Documentation".into());
        sections.push(String::new());
        if let Some(overview) = doc_section.select(&sel(".go-Message")).next() {
            sections.push(html_to_basic_markdown(&overview.inner_html()));
            sections.push(String::new());
        }
        if let Some(content) = doc_section.select(&sel(".Documentation-content")).next() {
            let parts: Vec<String> = content
                .select(&sel("p"))
                .take(3)
                .map(|p| html_to_basic_markdown(&p.inner_html()).trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            if !parts.is_empty() {
                sections.push(parts.join("\n\n"));
                sections.push(String::new());
            }
        }
    }

    if let Some(index) = doc.select(&sel("#section-index")).next()
        && let Some(list) = index.select(&sel(".Documentation-indexList")).next()
    {
        sections.push("## Index".into());
        sections.push(String::new());
        let a = sel("a");
        let exported: Vec<String> = list
            .select(&sel("li"))
            .filter_map(|li| li.select(&a).next())
            .map(text)
            .filter(|n| !n.is_empty())
            .map(|n| format!("- {n}"))
            .collect();
        if !exported.is_empty() {
            sections.push(exported[..exported.len().min(50)].join("\n"));
            if exported.len() > 50 {
                notes.push(format!("showing 50 of {} exports", exported.len()));
                sections.push(format!("\n[…{} exports elided…]", exported.len() - 50));
            }
            sections.push(String::new());
        }
    }

    if let Some(imports_section) = doc.select(&sel("#section-imports")).next()
        && let Some(list) = imports_section.select(&sel(".go-Message")).next()
    {
        sections.push("## Imports".into());
        sections.push(String::new());
        let imports: Vec<String> = list
            .select(&sel("a"))
            .map(text)
            .filter(|i| !i.is_empty())
            .map(|i| format!("- {i}"))
            .collect();
        if !imports.is_empty() {
            sections.push(imports[..imports.len().min(20)].join("\n"));
            if imports.len() > 20 {
                notes.push(format!("showing 20 of {} imports", imports.len()));
                sections.push(format!("\n[…{} imports elided…]", imports.len() - 20));
            }
            sections.push(String::new());
        }
    }

    sections.join("\n")
}
