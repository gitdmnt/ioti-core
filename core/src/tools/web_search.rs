//! `web_search` (omp `web/search/index.ts` `WebSearchTool`): runs the search chain in
//! [`ioti_web::search::chain`].

use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde_json::{Value, json};

use super::{parse, web_env};
use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};
use ioti_web::WebCx;
use ioti_web::search::chain::{SearchQueryParams, execute_search, x_search_available};

/// Whether the X operators are advertised, fixed at the process's first check so auth changes
/// do not rewrite the description (and invalidate the prompt cache) mid-session.
static X_SEARCH: OnceLock<bool> = OnceLock::new();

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

pub struct WebSearch {
    core: Arc<Core>,
}

impl WebSearch {
    /// Also decides, at the process's first `web_search`, whether the description advertises X
    /// search (xAI credentials exist). Never decided again: a changed tool description would bust
    /// the prompt cache.
    pub fn new(core: &Arc<Core>) -> Self {
        X_SEARCH.get_or_init(|| x_search_available(&web_env(core, None)));
        Self { core: core.clone() }
    }
}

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
            let wcx = WebCx {
                env: web_env(&self.core, cx.model.clone()),
                cancel: cx.cancel.clone(),
            };
            match execute_search(&params, &wcx).await {
                Ok(text) => ToolOutput::text(text),
                Err(message) => ToolOutput::error(format!("Error: {message}")),
            }
        })
    }
}
