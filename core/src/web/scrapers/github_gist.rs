//! GitHub Gist URLs via the GitHub API (omp `web/scrapers/github-gist.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use super::github::fetch_github_api;
use crate::web::WebCx;
use crate::web::http::{Aborted, RenderResult, ResultOpts, build_result, now_iso};

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        let Ok(parsed) = url::Url::parse(url) else {
            return Ok(None);
        };
        if parsed.host_str() != Some("gist.github.com") {
            return Ok(None);
        }
        // The gist id is the last path segment (`/user/id` or `/id`).
        let Some(gist_id) = parsed.path().split('/').rfind(|p| !p.is_empty()) else {
            return Ok(None);
        };
        if !gist_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let fetched_at = now_iso();
        let Some(gist) = fetch_github_api(&format!("/gists/{gist_id}"), timeout, cx).await? else {
            return Ok(None);
        };
        let Some(files) = gist.get("files").and_then(Value::as_object) else {
            return Ok(None);
        };
        let owner = gist
            .get("owner")
            .and_then(|o| o.get("login"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("anonymous");

        let mut md = format!("# Gist by {owner}\n\n");
        if let Some(d) = gist
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            md += &format!("{d}\n\n");
        }
        md += &format!(
            "**Created:** {} · **Updated:** {}\n",
            s(&gist, "created_at"),
            s(&gist, "updated_at")
        );
        md += &format!("**Files:** {}\n\n", files.len());
        for file in files.values() {
            let lang = s(file, "language").to_lowercase();
            md += &format!("---\n\n## {}\n\n", s(file, "filename"));
            md += &format!("```{lang}\n{}\n```\n\n", s(file, "content"));
        }
        Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                method: "github-gist",
                fetched_at: &fetched_at,
                notes: vec!["Fetched via GitHub API".into()],
                ..Default::default()
            },
        )))
    })
}
