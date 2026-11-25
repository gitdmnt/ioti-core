//! Wikipedia articles via the REST summary and mobile-html APIs (omp `scrapers/wikipedia.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use scraper::{Html, Selector};
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
};

const SKIPPED_SECTIONS: [&str; 5] = [
    "References",
    "External links",
    "See also",
    "Notes",
    "Further reading",
];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn render_sections(html: &str, md: &mut String) {
    static SECTION: LazyLock<Selector> = LazyLock::new(|| Selector::parse("section").unwrap());
    static HEADING: LazyLock<Selector> = LazyLock::new(|| Selector::parse("h2, h3, h4").unwrap());
    static P: LazyLock<Selector> = LazyLock::new(|| Selector::parse("p").unwrap());
    let doc = Html::parse_document(html);
    for section in doc.select(&SECTION) {
        let heading = section.select(&HEADING).next();
        let heading_text = heading
            .map(|h| h.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(t) = &heading_text {
            if SKIPPED_SECTIONS.contains(&t.as_str()) {
                continue;
            }
            let level = if heading.is_some_and(|h| h.value().name() == "h2") {
                "##"
            } else {
                "###"
            };
            *md += &format!("{level} {t}\n\n");
        }
        for p in section.select(&P) {
            let text = p.text().collect::<String>();
            let text = text.trim();
            if text.encode_utf16().count() > 20 {
                *md += &format!("{text}\n\n");
            }
        }
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static HOST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\w+)\.wikipedia\.org$").unwrap());
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/wiki/(.+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let Some(lang) = HOST
        .captures(parsed.host_str().unwrap_or(""))
        .map(|c| c[1].to_string())
    else {
        return Ok(None);
    };
    let Some(raw_title) = TITLE.captures(parsed.path()).map(|c| c[1].to_string()) else {
        return Ok(None);
    };
    let Ok(title) = urlencoding::decode(&raw_title) else {
        return Ok(None);
    };
    let encoded = urlencoding::encode(&title).into_owned();
    let fetched_at = now_iso();

    let api_url = format!("https://{lang}.wikipedia.org/api/rest_v1/page/summary/{encoded}");
    let summary = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    let mut md = String::new();
    if summary.ok {
        // omp's JSON.parse throws on bad JSON, which aborts the whole handler.
        let Ok(s) = serde_json::from_str::<Value>(&summary.content) else {
            return Ok(None);
        };
        let field = |k: &str| match s.get(k) {
            Some(Value::String(v)) => v.clone(),
            Some(Value::Null) | None => "undefined".to_string(),
            Some(v) => v.to_string(),
        };
        md = format!("# {}\n\n", field("title"));
        if let Some(d) = s
            .get("description")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
        {
            md += &format!("*{d}*\n\n");
        }
        md += &format!("{}\n\n---\n\n", field("extract"));
    }

    let content_url =
        format!("https://{lang}.wikipedia.org/api/rest_v1/page/mobile-html/{encoded}");
    let content = load_page(&content_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if content.ok {
        render_sections(&content.content, &mut md);
    }

    if md.is_empty() {
        return Ok(None);
    }
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "wikipedia",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Wikipedia API".into()],
            ..Default::default()
        },
    )))
}
