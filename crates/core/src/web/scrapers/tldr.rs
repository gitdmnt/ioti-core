//! tldr-pages (omp `web/scrapers/tldr.ts`): `tldr.sh/{command}` → raw page markdown.

use futures::future::BoxFuture;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
};

const TLDR_BASE: &str = "https://raw.githubusercontent.com/tldr-pages/tldr/main/pages";
const PLATFORMS: [&str; 3] = ["common", "linux", "osx"];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host != "tldr.sh" && host != "tldr.ostera.io" {
        return Ok(None);
    }
    let path = parsed.path();
    let command = path.strip_prefix('/').unwrap_or(path);
    let command = command.strip_suffix(".md").unwrap_or(command);
    if command.is_empty() || command.contains('/') {
        return Ok(None);
    }
    let fetched_at = now_iso();
    for platform in PLATFORMS {
        let raw_url = format!("{TLDR_BASE}/{platform}/{command}.md");
        let result = load_page(&raw_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
        if result.ok && !result.content.trim().is_empty() {
            return Ok(Some(build_result(
                &result.content,
                ResultOpts {
                    url,
                    final_url: Some(&raw_url),
                    method: "tldr",
                    fetched_at: &fetched_at,
                    notes: vec![format!("Fetched from tldr-pages ({platform})")],
                    ..Default::default()
                },
            )));
        }
    }
    Ok(None)
}
