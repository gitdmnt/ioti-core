//! searchcode.com (omp `web/scrapers/searchcode.ts`): code result views and search pages via its API.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

const VALID_HOSTS: [&str; 2] = ["searchcode.com", "www.searchcode.com"];
const MAX_RESULTS: usize = 10;

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// JS `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// JS `Number.parseInt(s, 10)`; `None` for NaN.
fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start();
    let (sign, rest) = match t.as_bytes().first() {
        Some(b'-') => (-1, &t[1..]),
        Some(b'+') => (1, &t[1..]),
        _ => (1, t),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().ok().map(|n| n * sign)
}

/// JS template interpolation of a JSON value.
fn js(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::Null => "undefined".into(),
        other => other.to_string(),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// First truthy of the given fields, interpolated.
fn first_truthy(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().map(|k| &v[*k]).find(|x| truthy(x)).map(js)
}

fn parse_line_numbers(lines: &Value) -> Option<Vec<i64>> {
    static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[,\s]+").unwrap());
    let parsed: Vec<i64> = match lines {
        Value::Number(n) => return n.as_f64().map(|f| vec![f as i64]),
        Value::String(s) => SEP
            .split(s)
            .filter(|p| !p.is_empty())
            .filter_map(parse_int)
            .collect(),
        Value::Array(a) => a.iter().filter_map(|p| parse_int(&js(p))).collect(),
        _ => return None,
    };
    (!parsed.is_empty()).then_some(parsed)
}

fn format_line_numbers(lines: Option<&[i64]>) -> Option<String> {
    let lines = lines.filter(|l| !l.is_empty())?;
    if lines.len() <= 10 {
        return Some(
            lines
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    let min = lines.iter().min()?;
    let max = lines.iter().max()?;
    Some(format!("{min}-{max} ({} lines)", lines.len()))
}

fn format_code_block(code: &Value, language: &Value, lines: Option<&[i64]>) -> Option<String> {
    let code = code.as_str().filter(|s| !s.is_empty())?;
    let code_lines: Vec<&str> = code
        .trim_end()
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let fence = language
        .as_str()
        .map(|l| l.trim().to_lowercase())
        .unwrap_or_default();
    let display: Vec<String> = match lines {
        Some(nums) if nums.len() == code_lines.len() => code_lines
            .iter()
            .zip(nums)
            .map(|(l, n)| format!("{n}: {l}"))
            .collect(),
        _ => code_lines.iter().map(|l| l.to_string()).collect(),
    };
    Some(format!("\n\n```{fence}\n{}\n```\n", display.join("\n")))
}

/// Metadata lines shared by result views and search results.
fn push_meta(md: &mut String, data: &Value, formatted_lines: Option<&str>) {
    for (key, label) in [
        ("repo", "Repository"),
        ("language", "Language"),
        ("filename", "File"),
        ("location", "Location"),
    ] {
        if truthy(&data[key]) {
            md.push_str(&format!("**{label}:** {}\n", js(&data[key])));
        }
    }
    if let Some(lines) = formatted_lines {
        md.push_str(&format!("**Lines:** {lines}\n"));
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static VIEW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/codesearch/view/([^/?#]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !VALID_HOSTS.contains(&parsed.host_str().unwrap_or("")) {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let done = |md: &str| {
        Some(build_result(
            md,
            ResultOpts {
                url,
                method: "searchcode",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via searchcode API".into()],
                ..Default::default()
            },
        ))
    };

    if let Some(m) = VIEW.captures(parsed.path()) {
        let id = &m[1];
        let api_url = format!(
            "https://searchcode.com/api/result/{}/",
            encode_uri_component(id)
        );
        let result = load_page(&api_url, &opts, &cx.cancel).await?;
        if !result.ok {
            return Ok(None);
        }
        let Some(data) = try_parse_json::<Value>(&result.content).filter(truthy) else {
            return Ok(None);
        };
        let filename = first_truthy(&data, &["filename", "location"])
            .unwrap_or_else(|| format!("Result {id}"));
        let line_numbers = parse_line_numbers(&data["lines"]);
        let formatted = format_line_numbers(line_numbers.as_deref());
        let view_url = first_truthy(&data, &["url"])
            .unwrap_or_else(|| format!("https://searchcode.com/codesearch/view/{id}"));
        let snippet = format_code_block(&data["code"], &data["language"], line_numbers.as_deref());

        let mut md = format!("# {filename}\n\n");
        md.push_str("## Description\n\n");
        md.push_str("Code snippet from searchcode.com.\n\n");
        md.push_str("## Metadata\n\n");
        push_meta(&mut md, &data, formatted.as_deref());
        md.push_str(&format!("**Result ID:** {id}\n"));
        md.push_str(&format!("**URL:** {view_url}\n"));
        md.push_str("\n## Snippet");
        match snippet {
            Some(block) => md.push_str(&block),
            None => md.push_str("\n\n_No snippet available._\n"),
        }
        return Ok(done(&md));
    }

    let param = |name: &str| {
        parsed
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let path = parsed.path();
    let is_search_page = path == "/" || path == "/codesearch" || path == "/codesearch/";
    let Some(query) = param("q").filter(|q| !q.is_empty()) else {
        return Ok(None);
    };
    if !is_search_page {
        return Ok(None);
    }
    let page_raw = param("p").or_else(|| param("page"));
    let page = page_raw
        .filter(|p| !p.is_empty())
        .and_then(|p| parse_int(&p))
        .filter(|n| *n >= 0)
        .unwrap_or(0);
    let api_url = format!(
        "https://searchcode.com/api/codesearch_I/?q={}&p={page}",
        encode_uri_component(&query)
    );
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(truthy) else {
        return Ok(None);
    };
    let results: &[Value] = data["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let total = data["total"]
        .as_f64()
        .or_else(|| data["total_results"].as_f64());

    let mut md = String::from("# Searchcode Results\n\n");
    md.push_str("## Description\n\n");
    md.push_str(&format!(
        "Search results for `{query}` on searchcode.com.\n\n"
    ));
    md.push_str("## Metadata\n\n");
    md.push_str(&format!("**Query:** `{query}`\n"));
    md.push_str(&format!("**Page:** {page}\n"));
    if let Some(total) = total {
        md.push_str(&format!("**Total Results:** {}\n", format_number(total)));
    }
    md.push_str(&format!("**Result Count:** {}\n", results.len()));
    if data["nextpage"].is_number() {
        md.push_str(&format!("**Next Page:** {}\n", js(&data["nextpage"])));
    }
    md.push_str("\n## Results\n\n");

    if results.is_empty() {
        md.push_str("_No results found._\n");
    } else {
        for item in results.iter().take(MAX_RESULTS) {
            let id = (!item["id"].is_null()).then(|| js(&item["id"]));
            let filename =
                first_truthy(item, &["filename", "location"]).unwrap_or_else(|| "Result".into());
            let line_numbers = parse_line_numbers(&item["lines"]);
            let formatted = format_line_numbers(line_numbers.as_deref());
            let view_url = first_truthy(item, &["url"]).or_else(|| {
                id.as_ref()
                    .filter(|i| !i.is_empty())
                    .map(|i| format!("https://searchcode.com/codesearch/view/{i}"))
            });
            let snippet =
                format_code_block(&item["code"], &item["language"], line_numbers.as_deref());

            md.push_str(&format!("### {filename}\n\n"));
            push_meta(&mut md, item, formatted.as_deref());
            if let Some(v) = view_url {
                md.push_str(&format!("**URL:** {v}\n"));
            }
            if let Some(block) = snippet {
                md.push_str(&format!("{block}\n"));
            }
            md.push('\n');
        }
        if results.len() > MAX_RESULTS {
            md.push_str(&format!("\n_Only showing first {MAX_RESULTS} results._\n"));
        }
    }
    Ok(done(&md))
}
