//! `web_fetch`: read a URL as text/markdown (omp's URL reads, `tools/fetch.ts` `executeReadUrl`).

use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use router::{Content, ToolDef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::web::WebCx;
use crate::web::fetch::page::{page_url_output, render_selector};
use crate::web::fetch::selector::{ParsedSelector, parse_read_url_target};
use crate::web::fetch::{FETCH_DEFAULT_MAX_LINES, fetch_read_url};

pub struct WebFetch;

#[derive(Deserialize)]
struct WebFetchArgs {
    url: String,
    #[serde(default)]
    raw: bool,
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": {
                "type": "string",
                "description": "http(s) URL, optionally followed by a line selector: `:50`, `:50-200`, `:50+150`, `:-60`, `:5-16,960-973`, `:raw`, `:raw:2-4`."
            },
            "raw": {
                "type": "boolean",
                "description": "Return the response body verbatim (same as the `:raw` selector). Default false."
            }
        },
        "required": ["url"]
    })
}

const DESCRIPTION: &str = "Read a web page as text. Use for static web content.\n\n\
Put line ranges in `url`, never a separate parameter:\n\
- `https://example.com/docs:450-455` reads lines 450-455; `https://example.com/docs:-5` reads the last 5.\n\
- Include the selector on every ranged call; repeating a bare URL does not advance through the page.\n\n\
URL suffixes:\n\
- :50 or :50- starts at line 50; :50-200 inclusive; :50+150 counts lines; :-60 last 60.\n\
- Commas join ranges (:5-16,960-973) or individual lines (:19,59).\n\
- A single non-raw range also shows 1 line before and 3 after (:50-80 shows 49-83).\n\
- :raw returns the original body (e.g. HTML) verbatim; combine :2-4:raw or :raw:2-4 for exactly those lines.\n\
- Beside :raw a bare number is that one line (:17:raw), :17-:raw runs on.\n\
- A bare host:port reads as a selector; add a trailing slash (`https://example.com:8080/`).\n\n\
Output: a header (URL, Content-Type, Method, Notes) and the reader rendering as markdown; JSON is pretty-printed, \
feeds are summarized; PDF/office documents and EPUB are converted to text, notebooks shown as editable cells, \
SQLite databases as table lists, archives as their root listing, and images are returned inline. A bare URL shows the first 300 lines; \
the full output is saved to a file the notice names, readable with `read`.";

/// Save the full read output under the thread's spill dir; its path, or `None` when unavailable.
fn write_artifact(cx: &ToolCx, output: &str) -> Option<String> {
    let dir = cx.spill_dir.as_ref()?;
    std::fs::create_dir_all(dir).ok()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = dir.join(format!("web_fetch-{nanos:x}.txt"));
    std::fs::write(&path, output).ok()?;
    Some(path.display().to_string())
}

impl Tool for WebFetch {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "web_fetch".into(),
            description: DESCRIPTION.into(),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: WebFetchArgs = match parse("web_fetch", args, &schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let Some(env) = cx.web.clone() else {
                return ToolOutput::error("web tools are unavailable in this context");
            };
            let input = a.url.trim();
            // A bare host (`example.com/docs:5`) reads as https.
            let target = match parse_read_url_target(input) {
                Ok(Some(t)) => Some(t),
                Ok(None) => match parse_read_url_target(&format!("https://{input}")) {
                    Ok(t) => t,
                    Err(e) => return ToolOutput::error(e),
                },
                Err(e) => return ToolOutput::error(e),
            };
            let Some(target) = target else {
                return ToolOutput::error(format!(
                    "`{input}` is not a URL. Pass an http(s) URL such as `https://example.com/page`."
                ));
            };
            let raw = a.raw || target.sel.is_raw();
            let web = WebCx {
                env,
                cancel: cx.cancel.clone(),
            };
            let entry = match fetch_read_url(&target.path, raw, &web).await {
                Ok(e) => e,
                Err(e) => return ToolOutput::error(e.to_string()),
            };
            let text = match target.sel {
                ParsedSelector::Lines { ranges, .. } => {
                    return ToolOutput::text(render_selector(
                        &entry.content,
                        &ParsedSelector::Lines { ranges, raw },
                    ));
                }
                ParsedSelector::Tail { count, .. } => {
                    return ToolOutput::text(render_selector(
                        &entry.content,
                        &ParsedSelector::Tail { count, raw },
                    ));
                }
                ParsedSelector::None | ParsedSelector::Raw => {
                    page_url_output(&entry.output, FETCH_DEFAULT_MAX_LINES, || {
                        write_artifact(cx, &entry.output)
                    })
                }
            };
            let mut out = ToolOutput::text(text);
            if let Some(image) = entry.image {
                out.content.push(Content::Image {
                    mime_type: image.mime_type,
                    data: image.data,
                });
            }
            out
        })
    }
}
