//! MDN Web Docs (omp `web/scrapers/mdn.ts`) via the `/index.json` document API.

use futures::future::BoxFuture;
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

fn str_of<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v[key].as_str().filter(|s| !s.is_empty())
}

/// Convert MDN body sections to markdown.
fn convert_mdn_body(sections: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for section in sections {
        let value = &section["value"];
        match section["type"].as_str().unwrap_or("") {
            "prose" => {
                if let Some(content) = str_of(value, "content") {
                    let markdown = html_to_basic_markdown(content);
                    if let Some(title) = str_of(value, "title") {
                        let level = if value["isH3"].as_bool() == Some(true) {
                            "###"
                        } else {
                            "##"
                        };
                        parts.push(format!("{level} {title}\n\n{markdown}"));
                    } else {
                        parts.push(markdown);
                    }
                }
            }
            "browser_compatibility" => {
                if let Some(title) = str_of(value, "title") {
                    parts.push(format!(
                        "## {title}\n\n(See browser compatibility data at MDN)"
                    ));
                }
            }
            "specifications" => {
                if let Some(title) = str_of(value, "title") {
                    parts.push(format!("## {title}\n\n(See specifications at MDN)"));
                }
            }
            "code_example" => {
                if let Some(title) = str_of(value, "title") {
                    parts.push(format!("### {title}"));
                }
                if let Some(code) = str_of(value, "code") {
                    let lang = str_of(value, "language").unwrap_or("");
                    parts.push(format!("```{lang}\n{code}\n```"));
                }
            }
            "definition_list" => {
                if let Some(items) = value["items"].as_array() {
                    for item in items {
                        parts.push(format!("**{}**", item["term"].as_str().unwrap_or("")));
                        parts.push(html_to_basic_markdown(
                            item["description"].as_str().unwrap_or(""),
                        ));
                    }
                }
            }
            "table" => {
                if let Some(rows) = value["rows"].as_array()
                    && let Some(first) = rows.first().and_then(Value::as_array)
                {
                    let row_md = |row: &Value| {
                        row.as_array()
                            .map(|cells| {
                                cells
                                    .iter()
                                    .map(|c| html_to_basic_markdown(c.as_str().unwrap_or("")))
                                    .collect::<Vec<_>>()
                                    .join(" | ")
                            })
                            .unwrap_or_default()
                    };
                    let header = row_md(&rows[0]);
                    let separator = vec!["---"; first.len()].join(" | ");
                    parts.push(format!("| {header} |"));
                    parts.push(format!("| {separator} |"));
                    for row in &rows[1..] {
                        parts.push(format!("| {} |", row_md(row)));
                    }
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed
        .host_str()
        .unwrap_or("")
        .contains("developer.mozilla.org")
        || !parsed.path().contains("/docs/")
    {
        return Ok(None);
    }
    let json_url = format!("{}/index.json", url.strip_suffix('/').unwrap_or(url));
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let result = load_page(&json_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let doc = &data["doc"];
    let Some(title) = str_of(doc, "title") else {
        return Ok(None);
    };

    let mut parts = vec![format!("# {title}")];
    if let Some(summary) = str_of(doc, "summary") {
        parts.push(html_to_basic_markdown(summary));
    }
    if let Some(body) = doc["body"].as_array()
        && !body.is_empty()
    {
        parts.push(convert_mdn_body(body));
    }
    let final_url = str_of(doc, "mdn_url").unwrap_or(&result.final_url);
    Ok(Some(build_result(
        &parts.join("\n\n"),
        ResultOpts {
            url,
            final_url: Some(final_url),
            method: "mdn",
            fetched_at: &now_iso(),
            ..Default::default()
        },
    )))
}
