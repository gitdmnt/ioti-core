//! X (Twitter) posts, profiles and searches read through Grok's native `x_search` tool
//! (omp `web/scrapers/twitter.ts`); X blocks direct scraping.

use std::time::Duration;

use futures::future::BoxFuture;
use router::Model;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{Aborted, RenderResult, ResultOpts, build_result, cancellable, now_iso};
use crate::web::search::providers::xai::{
    XAI_SEARCH_MAX_TURNS, XAI_SEARCH_REASONING_EFFORT, parse_xai_answer, request_xai_responses,
};
use crate::web::search::types::{DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS, SearchError};
use crate::web::services::x::{XProfileTab, XTarget, parse_x_url};

/// Search operators narrowing `from:<handle>` to what each profile tab shows.
fn profile_tab_filter(tab: XProfileTab) -> &'static str {
    match tab {
        XProfileTab::Posts => " -filter:replies",
        XProfileTab::Replies => "",
        XProfileTab::Media => " filter:media",
    }
}

fn q(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// omp `prompts/system/x-read.md`, rendered for `target`.
fn render_prompt(target: &XTarget) -> String {
    let mut calls = String::new();
    let mut sections = String::new();
    match target {
        XTarget::Post { id } => {
            calls += &format!("- `x_thread_fetch` with `{{\"post_id\": {}}}`.\n", q(id));
            sections += "- Sections: `## Thread` (parent posts, oldest first; omit when none), `## Post` (the requested post), `## Replies`.\n";
        }
        XTarget::Profile { handle, tab } => {
            let query = format!("from:{handle}{}", profile_tab_filter(*tab));
            calls += &format!(
                "- `x_user_search` with `{{\"query\": {}, \"count\": 1}}`.\n",
                q(handle)
            );
            calls += &format!(
                "- `x_keyword_search` with `{{\"query\": {}, \"mode\": \"Latest\", \"limit\": 10}}`.\n\nMake both calls in the same turn.\n",
                q(&query)
            );
            sections += "- Sections: `## Profile` (every field received: name, handle, id, bio, location, URL, joined, followers, following, post count, verification, avatar URL), then `## Posts`, newest first.\n";
        }
        XTarget::Search { query, latest } => {
            let mode = if *latest { "Latest" } else { "Top" };
            calls += &format!(
                "- `x_keyword_search` with `{{\"query\": {}, \"mode\": {}, \"limit\": 10}}`.\n",
                q(query),
                q(mode)
            );
        }
        XTarget::Users { query } => {
            calls += &format!(
                "- `x_user_search` with `{{\"query\": {}, \"count\": 10}}`.\n",
                q(query)
            );
            sections += "- One `### @handle (Name)` section per account with every profile field received.\n";
        }
        XTarget::Unsupported => {}
    }
    format!(
        "You read X (Twitter) pages for a coding agent that cannot open X itself. Make exactly the X tool calls below, then render what they returned.\n\n\
<calls>\n{calls}\nNo other searches.\n</calls>\n\n\
<format>\n\
Markdown only: no preamble, commentary, or summary.\n\
- Each post: a `### @handle (Name) · <created_at> · https://x.com/<handle>/status/<id>` heading; the text verbatim (line breaks, links, emoji, and typos intact); one line with the metrics received (likes, reposts, replies, quotes, views, bookmarks); media URLs. A quoted post goes in a blockquote under its quoting post.\n\
{sections}\
- Only data the tools returned: omit missing fields; never guess, infer, or fill in from memory.\n\
- A call that failed or returned nothing: say so in one line.\n\
</format>\n"
    )
}

fn unavailable(url: &str, fetched_at: &str, reason: String) -> RenderResult {
    RenderResult {
        url: url.into(),
        final_url: url.into(),
        content_type: "text/plain".into(),
        method: "x-unavailable".into(),
        content: reason,
        fetched_at: fetched_at.into(),
        truncated: false,
        notes: Vec::new(),
    }
}

fn is_xai_grounded(cx: &WebCx, m: &Model) -> bool {
    cx.env.catalog.compat(m).web_search.as_deref() == Some("xai")
}

fn same(a: &Model, b: &Model) -> bool {
    a.provider == b.provider && a.id == b.id
}

/// `model` swapped to its cheaper `web_search_model` on the same provider, when that is grounded.
fn runner_of(cx: &WebCx, model: &Model, grounded: &[Model]) -> Model {
    cx.env
        .catalog
        .compat(model)
        .web_search_model
        .and_then(|id| {
            grounded
                .iter()
                .find(|m| m.provider == model.provider && m.id == id)
                .cloned()
        })
        .unwrap_or_else(|| model.clone())
}

/// xAI models for X reads, in attempt order (omp `xaiModelChain`): xAI-grounded entries of the
/// `web_search_chain` (`web/hosted` = the session model), then the default grounded model swapped
/// to its `web_search_model`. Empty without xAI credentials.
fn xai_model_chain(cx: &WebCx) -> Vec<Model> {
    let grounded: Vec<Model> = cx
        .env
        .catalog
        .all()
        .into_iter()
        .filter(|m| is_xai_grounded(cx, m) && cx.env.auth.has_credentials(m))
        .collect();
    if grounded.is_empty() {
        return Vec::new();
    }
    let in_pool = |m: &Model| grounded.iter().any(|g| same(g, m));
    let entries: Vec<String> = cx.env.setting("web_search_chain").unwrap_or_else(|| {
        crate::web::search::chain::DEFAULT_WEB_SEARCH_CHAIN
            .iter()
            .map(|s| s.to_string())
            .collect()
    });
    let mut chain: Vec<Model> = Vec::new();
    for entry in &entries {
        let model = if entry == "web/hosted" {
            cx.env
                .model
                .as_ref()
                .filter(|m| in_pool(m))
                .map(|m| runner_of(cx, m, &grounded))
        } else if entry.starts_with("web/") {
            None
        } else {
            cx.env.catalog.get(entry).filter(|m| in_pool(m))
        };
        if let Some(m) = model
            && !chain.iter().any(|c| same(c, &m))
        {
            chain.push(m);
        }
    }
    let fallback = cx
        .env
        .model
        .as_ref()
        .filter(|m| in_pool(m))
        .cloned()
        .unwrap_or_else(|| grounded[0].clone());
    let runner = runner_of(cx, &fallback, &grounded);
    if !chain.iter().any(|c| same(c, &runner)) {
        chain.push(runner);
    }
    chain
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        let Some(target) = parse_x_url(url) else {
            return Ok(None);
        };
        let fetched_at = now_iso();
        if target == XTarget::Unsupported {
            return Ok(Some(unavailable(
                url,
                &fetched_at,
                "X blocks automated access, and Grok's X tools only read posts, profiles, post searches, and hashtags.".into(),
            )));
        }
        let models = xai_model_chain(cx);
        if models.is_empty() {
            return Ok(Some(unavailable(
                url,
                &fetched_at,
                "X blocks automated access. Reading X goes through Grok's X tools, which need xAI credentials: log in to `xai-oauth` or set `XAI_API_KEY`.".into(),
            )));
        }

        let system_prompt = render_prompt(&target);
        // Handle filters bind every search, so a profile read cannot drift to other authors.
        let x_search = match &target {
            XTarget::Profile { handle, .. } => {
                json!({ "type": "x_search", "allowed_x_handles": [handle] })
            }
            _ => json!({ "type": "x_search" }),
        };
        let request_timeout =
            Duration::from_secs_f64(timeout.max(DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS as f64));
        let mut failures: Vec<String> = Vec::new();
        for model in &models {
            let body = json!({
                "model": model.id,
                "input": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": url },
                ],
                "tools": [x_search],
                "max_turns": XAI_SEARCH_MAX_TURNS,
                "reasoning": { "effort": XAI_SEARCH_REASONING_EFFORT },
            });
            let call = tokio::time::timeout(
                request_timeout,
                request_xai_responses(model, cx, request_timeout, &body),
            );
            let label = format!("{}/{}", model.provider, model.id);
            match cancellable(&cx.cancel, call).await? {
                Ok(Ok((response, _))) => {
                    let Some(content) = parse_xai_answer(&response) else {
                        failures.push(format!("{label}: no answer"));
                        continue;
                    };
                    let usage = response.pointer("/usage/server_side_tool_usage_details");
                    let count = |k: &str| {
                        usage
                            .and_then(|u| u.get(k))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0)
                    };
                    return Ok(Some(build_result(
                        &content,
                        ResultOpts {
                            url,
                            method: "x-search",
                            fetched_at: &fetched_at,
                            notes: vec![format!(
                                "Read by {label} via x_search ({} posts, {} profiles fetched); the model relays the text",
                                count("x_posts_fetched"),
                                count("x_users_fetched")
                            )],
                            ..Default::default()
                        },
                    )));
                }
                Ok(Err(SearchError::Aborted)) => return Err(Aborted),
                Ok(Err(e)) => {
                    if cx.cancel.is_cancelled() {
                        return Err(Aborted);
                    }
                    failures.push(format!("{label}: {e}"));
                }
                Err(_) => failures.push(format!("{label}: The operation timed out.")),
            }
        }
        Ok(Some(unavailable(
            url,
            &fetched_at,
            format!("Grok's X tools failed for {url}: {}", failures.join("; ")),
        )))
    })
}
