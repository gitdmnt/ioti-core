//! `web_search` (omp `web/search/index.ts` `WebSearchTool`): runs the search chain in
//! [`web::search::chain`].

use std::sync::OnceLock;

use futures::future::BoxFuture;
use router::ToolDef;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use web::WebCx;
use web::search::chain::{SearchQueryParams, execute_search, x_search_available};

use crate::web::WebEnv;

/// Whether the X operators are advertised, fixed at the process's first check so auth changes
/// do not rewrite the description (and invalidate the prompt cache) mid-session.
static X_SEARCH: OnceLock<bool> = OnceLock::new();

/// Decide once, at startup, whether the description advertises X search (xAI credentials exist).
/// Never decided mid-session: a changed tool description would bust the prompt cache.
pub fn init_x_search(env: &WebEnv) -> bool {
    *X_SEARCH.get_or_init(|| x_search_available(&env.0))
}

/// omp `prompts/tools/web-search.md` rendered.
fn description(x_search: bool) -> String {
    let mut lines = vec![
        "Known URLs/programmatic data → `read`.",
        "Query: site: or -site:, after: or before: YYYY-MM-DD, inurl:, intitle:, filetype:, \"phrase\", -term, OR.",
    ];
    if x_search {
        lines.push(
            "X posts/reactions → site:x.com, site:x.com/<handle>, or from:<handle>; -from:<handle> excludes.",
        );
    }
    lines.push("Hacker News stories/comments → site:news.ycombinator.com.");
    lines.push("Prefer primary sources; MUST link citations.");
    lines.join("\n")
}

pub struct WebSearch;

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string" },
            "recency": { "type": "string", "enum": ["day", "week", "month", "year"] },
            "limit": { "type": "number" },
            "max_tokens": { "type": "number" },
            "temperature": { "type": "number" },
            "num_search_results": { "type": "number" }
        },
        "required": ["query"]
    })
}

impl Tool for WebSearch {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "web_search".into(),
            description: description(X_SEARCH.get().copied().unwrap_or(false)),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let params: SearchQueryParams = match parse("web_search", args, &schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let Some(crate::web::WebEnv(env)) = cx.web.clone() else {
                return ToolOutput::error("web tools are unavailable in this context");
            };
            let wcx = WebCx {
                env,
                cancel: cx.cancel.clone(),
            };
            match execute_search(&params, &wcx).await {
                Ok(text) => ToolOutput::text(text),
                Err(message) => ToolOutput::error(format!("Error: {message}")),
            }
        })
    }
}
