//! cheat.sh / cht.sh cheatsheets (omp `web/scrapers/cheatsh.ts`): plain text from
//! `https://cheat.sh/{topic}?T` (`T` strips ANSI colors).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
};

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

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static CODE_KW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(if|for|while|def|func|fn|let|const|var)\b").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "cheat.sh" && host != "cht.sh" {
        return Ok(None);
    }
    let topic = &parsed.path()[1..];
    if topic.is_empty() || topic == "/" {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let api_url = format!("https://cheat.sh/{}?T", encode_uri_component(topic));
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "text/plain");
    let result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !result.ok || result.content.trim().is_empty() {
        return Ok(None);
    }
    let Ok(decoded_topic) = urlencoding::decode(topic) else {
        return Ok(None);
    };
    let mut md = format!("# cheat.sh/{decoded_topic}\n\n");
    let content = result.content.trim();
    let has_code_indicators = content.split('\n').any(|line| {
        line.starts_with('$')
            || line.starts_with('#')
            || line.contains("()")
            || line.contains("=>")
            || CODE_KW.is_match(line)
    });
    if has_code_indicators || decoded_topic.contains('/') {
        let lang = decoded_topic
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("bash");
        md.push_str(&format!("```{lang}\n{content}\n```\n"));
    } else {
        md.push_str(&format!("```\n{content}\n```\n"));
    }
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "cheat.sh",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via cheat.sh".into()],
            ..Default::default()
        },
    )))
}
