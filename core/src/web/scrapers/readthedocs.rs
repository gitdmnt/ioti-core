//! Read the Docs (omp `web/scrapers/readthedocs.ts`): the page's raw source via its version-matching
//! "Edit" link when available, else the main content converted to markdown.

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, html_to_basic_markdown,
    load_page, now_iso,
};

/// Builders name output files `.html`; a dirhtml page ends in a directory whose name may contain dots.
static OUTPUT_EXTENSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.html?$").unwrap());
static SOURCE_EXTENSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.[^.]+$").unwrap());
/// Directories a docs root lives in (`docs/`, `doc/source/`, …); the root page's index sits directly under them.
static DOCS_ROOT_DIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:docs?|documentation|source|src|content)$").unwrap());

const MAIN_SELECTORS: [&str; 5] = [
    ".document",
    "[role=\"main\"]",
    "main",
    ".rst-content",
    ".body",
];
const STRIP_SELECTOR: &str = ".headerlink, .viewcode-link, nav, .sidebar, footer, .related, .sphinxsidebar, .toctree-wrapper";
const VOID_ELEMENTS: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

struct DocPath {
    /// Decoded path segments without the file extension or a trailing index/README.
    segments: Vec<String>,
    /// The path named an index or README file (or the docs root).
    index: bool,
}

fn doc_path<'s>(segments: impl Iterator<Item = &'s str>, extension: &Regex) -> DocPath {
    static INDEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:index|readme)$").unwrap());
    let mut parts: Vec<String> = segments
        .filter(|s| !s.is_empty())
        .map(|s| {
            urlencoding::decode(s)
                .map(|d| d.into_owned())
                .unwrap_or_else(|_| s.to_string())
        })
        .collect();
    let last = parts.pop().map(|l| extension.replace(&l, "").into_owned());
    let index = last.as_ref().is_none_or(|l| INDEX.is_match(l));
    if !index && let Some(l) = last {
        parts.push(l);
    }
    DocPath {
        segments: parts,
        index,
    }
}

/// A page at docs/a/b builds from a/b.md, a/b/index.rst, …, under any docs root in the repository.
fn source_file_builds_page(source: &DocPath, page: &DocPath) -> bool {
    if page.segments.is_empty() {
        return source.index && source.segments.iter().all(|s| DOCS_ROOT_DIR.is_match(s));
    }
    let Some(offset) = source.segments.len().checked_sub(page.segments.len()) else {
        return false;
    };
    page.segments
        .iter()
        .enumerate()
        .all(|(i, s)| source.segments[offset + i] == *s)
}

fn escape_text(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            c => out.push(c),
        }
    }
}

/// Inner HTML of `el`, leaving out elements `skip` accepts (DOM removal stand-in).
fn inner_html_without<F: Fn(&ElementRef) -> bool>(el: ElementRef, skip: &F, out: &mut String) {
    let raw_text = matches!(el.value().name(), "script" | "style");
    for child in el.children() {
        match child.value() {
            Node::Text(t) => {
                if raw_text {
                    out.push_str(t);
                } else {
                    escape_text(t, out);
                }
            }
            Node::Element(_) => {
                let Some(child_el) = ElementRef::wrap(child) else {
                    continue;
                };
                if skip(&child_el) {
                    continue;
                }
                let e = child_el.value();
                out.push('<');
                out.push_str(e.name());
                for (name, value) in e.attrs() {
                    out.push(' ');
                    out.push_str(name);
                    out.push_str("=\"");
                    out.push_str(&value.replace('&', "&amp;").replace('"', "&quot;"));
                    out.push('"');
                }
                out.push('>');
                if VOID_ELEMENTS.contains(&e.name()) {
                    continue;
                }
                inner_html_without(child_el, skip, out);
                out.push_str("</");
                out.push_str(e.name());
                out.push('>');
            }
            _ => {}
        }
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/[^/]+/([^/]+)/").unwrap());
    static FILE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/(?:blob|raw|edit)/([^/]+)/([^?#]+)").unwrap());
    let Ok(url_obj) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = url_obj.host_str().unwrap_or("");
    if !(host.ends_with(".readthedocs.io")
        || host == "readthedocs.org"
        || host == "www.readthedocs.org")
    {
        return Ok(None);
    }
    let mut notes: Vec<String> = Vec::new();
    let fetched_at = now_iso();

    let result = load_page(url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        let status = result
            .status
            .map_or_else(|| "unknown".to_string(), |s| s.to_string());
        return Ok(Some(RenderResult {
            url: url.to_string(),
            final_url: result.final_url,
            content_type: result.content_type,
            method: "readthedocs".into(),
            content: format!("Failed to fetch Read the Docs page (status: {status})"),
            fetched_at,
            truncated: false,
            notes,
        }));
    }

    // Parse HTML synchronously; `Html` is not Send, so keep it out of awaits.
    let (main_html, source_url) = {
        let doc = Html::parse_document(&result.content);
        let mut main = MAIN_SELECTORS
            .iter()
            .find_map(|s| doc.select(&Selector::parse(s).unwrap()).next());
        if main.is_none() {
            main = doc.select(&Selector::parse("body").unwrap()).next();
            notes.push("Using full body content (no main content div found)".into());
        }
        // Navigation, sidebar and footer elements inside the main content are dropped.
        let strip = Selector::parse(STRIP_SELECTOR).unwrap();
        let removed: HashSet<_> = main
            .map(|m| m.select(&strip).map(|e| e.id()).collect())
            .unwrap_or_default();
        let is_removed = |e: &ElementRef| {
            removed.contains(&e.id()) || e.ancestors().any(|a| removed.contains(&a.id()))
        };

        // The requested docs version is the second path segment (/<lang>/<slug>/...). Only follow
        // an Edit link to raw source when its repo ref matches that version; `latest` and
        // `stable` float, so any ref is acceptable for them.
        let final_path = url::Url::parse(&result.final_url)
            .map(|u| u.path().to_string())
            .unwrap_or_default();
        let version_slug = VERSION.captures(&final_path).map(|c| c[1].to_string());
        let page_path = doc_path(final_path.split('/').skip(3), &OUTPUT_EXTENSION);

        let links = Selector::parse(r#"a[href*="github.com"], a[href*="gitlab.com"]"#).unwrap();
        let mut source_url: Option<String> = None;
        for link in doc.select(&links) {
            if is_removed(&link) {
                continue;
            }
            let Some(href) = link.attr("href") else {
                continue;
            };
            let text = link.text().collect::<String>().to_lowercase();
            if href.is_empty() || !text.contains("edit") {
                continue;
            }
            // A body link can say "edit" too and point at any repository; only the page's own
            // Edit link names the file the page was built from.
            let Some(file) = FILE.captures(href) else {
                continue;
            };
            if !source_file_builds_page(
                &doc_path(file[2].split('/'), &SOURCE_EXTENSION),
                &page_path,
            ) {
                continue;
            }
            let reference = &file[1];
            let ref_matches = version_slug
                .as_deref()
                .is_some_and(|v| v == "latest" || v == "stable" || v == reference);
            if !ref_matches {
                notes.push(format!(
                    "Skipped raw source from {href}: repository ref does not match documentation version {}",
                    version_slug.as_deref().unwrap_or("(unknown)")
                ));
                continue;
            }
            // Convert the edit URL to a raw URL
            source_url = Some(
                href.replacen("/blob/", "/raw/", 1)
                    .replacen("/edit/", "/raw/", 1),
            );
            break;
        }

        let main_html = main.map(|m| {
            let mut out = String::new();
            inner_html_without(m, &|e| removed.contains(&e.id()), &mut out);
            out
        });
        (main_html, source_url)
    };

    let mut content = String::new();
    let mut fetched_raw = false;
    if let Some(source_url) = &source_url {
        let source = load_page(
            source_url,
            &LoadPageOptions::timeout(timeout.min(10.0)),
            &cx.cancel,
        )
        .await?;
        let len = source.content.encode_utf16().count();
        if source.ok && len > 0 && len < 1_000_000 {
            content = source.content;
            fetched_raw = true;
            notes.push(format!("Fetched raw source from {source_url}"));
        }
    }
    if content.is_empty()
        && let Some(html) = &main_html
    {
        content = html_to_basic_markdown(html);
    }
    if content.is_empty() {
        content = "No content extracted from Read the Docs page".into();
        notes.push("Failed to extract content".into());
    }

    Ok(Some(build_result(
        &content,
        ResultOpts {
            url,
            final_url: Some(&result.final_url),
            method: "readthedocs",
            fetched_at: &fetched_at,
            notes,
            content_type: Some(if fetched_raw {
                "text/plain"
            } else {
                "text/html"
            }),
            ..Default::default()
        },
    )))
}
