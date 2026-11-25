//! Open Library works, editions and ISBN lookups via the Open Library API (omp `scrapers/openlibrary.ts`).

use std::sync::LazyLock;

use futures::future::{BoxFuture, join_all};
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

fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn s<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn joined(v: Option<&Value>, limit: usize) -> Option<String> {
    let a = arr(v);
    (!a.is_empty()).then(|| {
        a.iter()
            .take(limit)
            .map(|x| js(Some(x)))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

fn truthy_num(v: Option<&Value>) -> Option<String> {
    v.filter(|n| n.as_f64().is_some_and(|f| f != 0.0))
        .map(|n| js(Some(n)))
}

fn extract_description(desc: Option<&Value>) -> Option<String> {
    match desc? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(_) => s(desc?, "value").map(str::to_string),
        _ => None,
    }
}

fn parse(content: &str) -> Option<Value> {
    try_parse_json::<Value>(content).filter(|v| !v.is_null())
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static WORK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/works/(OL\d+W)").unwrap());
    static EDITION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^/books/(OL\d+M)").unwrap());
    static ISBN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^/isbn/(\d{10}|\d{13})").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("openlibrary.org") {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let path = parsed.path();

    let md = if let Some(m) = WORK.captures(path) {
        fetch_work(&m[1], timeout, cx).await?
    } else if let Some(m) = EDITION.captures(path) {
        fetch_edition(&m[1], timeout, cx).await?
    } else if let Some(m) = ISBN.captures(path) {
        fetch_by_isbn(&m[1], timeout, cx).await?
    } else {
        None
    };
    let Some(md) = md.filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "openlibrary",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Open Library API".into()],
            ..Default::default()
        },
    )))
}

async fn fetch_work(work_id: &str, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let api_url = format!("https://openlibrary.org/works/{work_id}.json");
    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(work) = parse(&result.content) else {
        return Ok(None);
    };

    let mut md = format!("# {}\n\n", js(work.get("title")));
    let authors = arr(work.get("authors"));
    if !authors.is_empty() {
        let keys: Vec<String> = authors
            .iter()
            .map(|a| js(a.pointer("/author/key")))
            .collect();
        let names = fetch_author_names(&keys, timeout, cx).await?;
        if !names.is_empty() {
            md += &format!("**Authors:** {}\n", names.join(", "));
        }
    }
    if let Some(d) = s(&work, "first_publish_date") {
        md += &format!("**First Published:** {d}\n");
    }
    if let Some(c) = arr(work.get("covers")).first() {
        md += &format!(
            "**Cover:** https://covers.openlibrary.org/b/id/{}-L.jpg\n",
            js(Some(c))
        );
    }
    md += &format!("**Open Library:** https://openlibrary.org/works/{work_id}\n\n");
    if let Some(d) = extract_description(work.get("description")) {
        md += &format!("## Description\n\n{d}\n\n");
    }
    if let Some(subjects) = joined(work.get("subjects"), 20) {
        md += &format!("## Subjects\n\n{subjects}\n");
    }
    Ok(Some(md))
}

async fn fetch_edition(
    edition_id: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let api_url = format!("https://openlibrary.org/books/{edition_id}.json");
    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(edition) = parse(&result.content) else {
        return Ok(None);
    };

    let mut md = format!("# {}\n\n", js(edition.get("title")));
    let authors = arr(edition.get("authors"));
    if !authors.is_empty() {
        let keys: Vec<String> = authors.iter().map(|a| js(a.get("key"))).collect();
        let names = fetch_author_names(&keys, timeout, cx).await?;
        if !names.is_empty() {
            md += &format!("**Authors:** {}\n", names.join(", "));
        }
    }
    if let Some(p) = joined(edition.get("publishers"), usize::MAX) {
        md += &format!("**Publishers:** {p}\n");
    }
    if let Some(d) = s(&edition, "publish_date") {
        md += &format!("**Published:** {d}\n");
    }
    if let Some(n) = truthy_num(edition.get("number_of_pages")) {
        md += &format!("**Pages:** {n}\n");
    }
    if let Some(isbn) = arr(edition.get("isbn_13"))
        .iter()
        .chain(arr(edition.get("isbn_10")))
        .next()
    {
        md += &format!("**ISBN:** {}\n", js(Some(isbn)));
    }
    if let Some(c) = arr(edition.get("covers")).first() {
        md += &format!(
            "**Cover:** https://covers.openlibrary.org/b/id/{}-L.jpg\n",
            js(Some(c))
        );
    }
    md += &format!("**Open Library:** https://openlibrary.org/books/{edition_id}\n");
    if let Some(w) = arr(edition.get("works")).first() {
        let key = js(w.get("key")).replacen("/works/", "", 1);
        md += &format!("**Work:** https://openlibrary.org/works/{key}\n");
    }
    md += "\n";
    if let Some(d) = extract_description(edition.get("description")) {
        md += &format!("## Description\n\n{d}\n\n");
    }
    if let Some(subjects) = joined(edition.get("subjects"), 20) {
        md += &format!("## Subjects\n\n{subjects}\n");
    }
    Ok(Some(md))
}

async fn fetch_by_isbn(isbn: &str, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let api_url =
        format!("https://openlibrary.org/api/books?bibkeys=ISBN:{isbn}&format=json&jscmd=data");
    let opts = LoadPageOptions::timeout(timeout);
    let mut result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok {
        result = load_page(&api_url, &opts, &cx.cancel).await?;
    }
    if !result.ok {
        return Ok(Some(format!(
            "# Open Library Book\n\n**ISBN:** {isbn}\n\nBook details are currently unavailable from the Open Library books API.\n"
        )));
    }
    let Some(data) = parse(&result.content) else {
        return Ok(None);
    };

    let Some(book) = data.get(format!("ISBN:{isbn}")).filter(|b| b.is_object()) else {
        // The search endpoint still returns docs when api/books misses a key.
        let search_url = format!(
            "https://openlibrary.org/search.json?isbn={}&limit=1",
            urlencoding::encode(isbn)
        );
        let search = load_page(&search_url, &opts, &cx.cancel).await?;
        if !search.ok {
            return Ok(Some(format!(
                "# Open Library Book\n\n**ISBN:** {isbn}\n\nBook details are currently unavailable from the Open Library search API.\n"
            )));
        }
        let search_data = parse(&search.content);
        let doc = search_data.as_ref().and_then(|d| d.pointer("/docs/0"));
        let Some((doc, title)) = doc.and_then(|d| s(d, "title").map(|t| (d, t))) else {
            return Ok(Some(format!(
                "# Open Library Book\n\n**ISBN:** {isbn}\n\nBook details are currently unavailable from Open Library.\n"
            )));
        };
        let mut md = format!("# {title}\n\n");
        if let Some(a) = joined(doc.get("author_name"), usize::MAX) {
            md += &format!("**Authors:** {a}\n");
        }
        if let Some(y) = truthy_num(doc.get("first_publish_year")) {
            md += &format!("**First Published:** {y}\n");
        }
        md += &format!("**ISBN:** {isbn}\n");
        if let Some(k) = s(doc, "key") {
            md += &format!("**Open Library:** https://openlibrary.org{k}\n");
        }
        return Ok(Some(md));
    };

    let mut md = format!("# {}\n\n", js(book.get("title")));
    let names = |k: &str| {
        let a = arr(book.get(k));
        (!a.is_empty()).then(|| {
            a.iter()
                .map(|x| js(x.get("name")))
                .collect::<Vec<_>>()
                .join(", ")
        })
    };
    if let Some(a) = names("authors") {
        md += &format!("**Authors:** {a}\n");
    }
    if let Some(p) = names("publishers") {
        md += &format!("**Publishers:** {p}\n");
    }
    if let Some(d) = s(book, "publish_date") {
        md += &format!("**Published:** {d}\n");
    }
    if let Some(n) = truthy_num(book.get("number_of_pages")) {
        md += &format!("**Pages:** {n}\n");
    }
    md += &format!("**ISBN:** {isbn}\n");
    if let Some(cover) = book.get("cover")
        && let Some(c) = s(cover, "large").or_else(|| s(cover, "medium"))
    {
        md += &format!("**Cover:** {c}\n");
    }
    if let Some(u) = s(book, "url") {
        md += &format!("**Open Library:** {u}\n");
    }
    md += "\n";
    let subjects = arr(book.get("subjects"));
    if !subjects.is_empty() {
        let list: Vec<String> = subjects
            .iter()
            .take(20)
            .map(|x| js(x.get("name")))
            .collect();
        md += &format!("## Subjects\n\n{}\n", list.join(", "));
    }
    Ok(Some(md))
}

/// Names of the first five authors, fetched in parallel; failures are skipped.
async fn fetch_author_names(
    keys: &[String],
    timeout: f64,
    cx: &WebCx,
) -> Result<Vec<String>, Aborted> {
    let opts = LoadPageOptions::timeout(timeout.min(5.0));
    let requests = keys.iter().take(5).map(|key| {
        let author_key = if key.starts_with("/authors/") {
            key.clone()
        } else {
            format!("/authors/{key}")
        };
        let api_url = format!("https://openlibrary.org{author_key}.json");
        let opts = &opts;
        async move {
            let result = load_page(&api_url, opts, &cx.cancel).await?;
            Ok::<_, Aborted>(
                result
                    .ok
                    .then(|| parse(&result.content))
                    .flatten()
                    .and_then(|a| s(&a, "name").map(str::to_string)),
            )
        }
    });
    let mut names = Vec::new();
    for r in join_all(requests).await {
        if let Some(n) = r? {
            names.push(n);
        }
    }
    Ok(names)
}
