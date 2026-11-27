//! IETF RFCs via the RFC Editor JSON metadata and plain text (omp `scrapers/rfc.ts`).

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

fn extract_rfc_number(host: &str, path: &str) -> Option<String> {
    static EDITOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)/rfc/rfc(\d+)(?:\.(?:html|txt|pdf))?$").unwrap());
    static TRACKER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)/doc/(?:html/)?rfc(\d+)/?$").unwrap());
    static TOOLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)/html/rfc(\d+)$").unwrap());
    let re: &Regex = match host {
        "www.rfc-editor.org" | "rfc-editor.org" => &EDITOR,
        "datatracker.ietf.org" => &TRACKER,
        "tools.ietf.org" => &TOOLS,
        _ => return None,
    };
    re.captures(path).map(|c| c[1].to_string())
}

/// Drop form-feed page breaks (plus the 3 header lines after them) and `[Page N]` footers.
fn clean_rfc_text(text: &str) -> String {
    static FOOTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\[Page \d+\]\s*$").unwrap());
    static BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{4,}").unwrap());
    let mut cleaned: Vec<&str> = Vec::new();
    let mut skip_next = 0;
    for line in text.split('\n') {
        if skip_next > 0 {
            skip_next -= 1;
            continue;
        }
        if line.contains('\x0c') {
            skip_next = 3;
            continue;
        }
        if FOOTER.is_match(line) {
            continue;
        }
        cleaned.push(line);
    }
    BLANKS
        .replace_all(&cleaned.join("\n"), "\n\n\n")
        .into_owned()
}

fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let Some(rfc) = extract_rfc_number(parsed.host_str().unwrap_or(""), parsed.path()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let mut notes: Vec<String> = Vec::new();

    let metadata_url = format!("https://www.rfc-editor.org/rfc/rfc{rfc}.json");
    let text_url = format!("https://www.rfc-editor.org/rfc/rfc{rfc}.txt");
    let meta_opts = LoadPageOptions::timeout(timeout.min(10.0));
    let text_opts = LoadPageOptions::timeout(timeout);
    let (meta_result, text_result) = tokio::join!(
        load_page(&metadata_url, &meta_opts, &cx.cancel),
        load_page(&text_url, &text_opts, &cx.cancel)
    );
    let (meta_result, text_result) = (meta_result?, text_result?);
    if !text_result.ok {
        return Ok(None);
    }

    let metadata = if meta_result.ok {
        try_parse_json::<Value>(&meta_result.content).filter(|v| !v.is_null())
    } else {
        None
    };
    if metadata.is_some() {
        notes.push("Metadata from RFC Editor JSON API".into());
    }

    let mut md = String::new();
    if let Some(meta) = &metadata {
        let field = |k: &str| {
            meta.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let list = |k: &str| -> Option<String> {
            let a = meta.get(k)?.as_array().filter(|a| !a.is_empty())?;
            Some(a.iter().map(|v| js(Some(v))).collect::<Vec<_>>().join(", "))
        };
        md += &format!("# RFC {rfc}: {}\n\n", js(meta.get("title")));
        if let Some(authors) = meta
            .get("authors")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let list: Vec<String> = authors
                .iter()
                .map(|a| {
                    let name = js(a.get("name"));
                    match a
                        .get("affiliation")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        Some(aff) => format!("{name} ({aff})"),
                        None => name,
                    }
                })
                .collect();
            md += &format!("**Authors:** {}\n", list.join(", "));
        }
        for (k, label) in [
            ("pub_date", "Published"),
            ("current_status", "Status"),
            ("stream", "Stream"),
            ("area", "Area"),
            ("wg_acronym", "Working Group"),
        ] {
            if let Some(v) = field(k) {
                md += &format!("**{label}:** {v}\n");
            }
        }
        if let Some(p) = meta
            .get("page_count")
            .filter(|v| v.as_f64().is_some_and(|n| n != 0.0))
        {
            md += &format!("**Pages:** {}\n", js(Some(p)));
        }
        for (k, label) in [
            ("obsoletes", "Obsoletes"),
            ("obsoleted_by", "Obsoleted by"),
            ("updates", "Updates"),
            ("updated_by", "Updated by"),
            ("keywords", "Keywords"),
        ] {
            if let Some(v) = list(k) {
                md += &format!("**{label}:** {v}\n");
            }
        }
        if let Some(e) = field("errata_url") {
            md += &format!("**Errata:** {e}\n");
        }
        md += "\n";
        if let Some(a) = field("abstract") {
            md += &format!("## Abstract\n\n{a}\n\n");
        }
        md += "---\n\n";
    } else {
        md += &format!("# RFC {rfc}\n\n");
        notes.push("Metadata not available, showing plain text only".into());
    }

    md += "## Full Text\n\n```\n";
    md += &clean_rfc_text(&text_result.content);
    md += "\n```\n";

    if notes.is_empty() {
        notes.push("Fetched from RFC Editor".into());
    }
    let final_url = format!("https://www.rfc-editor.org/rfc/rfc{rfc}");
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(&final_url),
            method: "rfc",
            fetched_at: &fetched_at,
            notes,
            truncated: text_result.truncated,
            ..Default::default()
        },
    )))
}
