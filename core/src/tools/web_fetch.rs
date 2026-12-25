//! `web_fetch`: read a URL as text/markdown (omp's URL reads, `tools/fetch.ts` `executeReadUrl`). A
//! channel's copy reads public addresses only (`WebFetch::public_only`, `ioti_web::guard`).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use ioti_router::{Content, ToolDef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{parse, web_env};
use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};
use ioti_web::fetch::page::{page_url_output, render_selector};
use ioti_web::fetch::selector::{ParsedSelector, parse_read_url_target};
use ioti_web::fetch::{FETCH_DEFAULT_MAX_LINES, fetch_read_url};
use ioti_web::{WebCx, guard};

pub struct WebFetch {
    core: Arc<Core>,
    /// Refuse internal addresses (loopback, private, link-local, metadata, ...), redirects to them included:
    /// the copy of a conversation with a channel (design-multi-speaker 5.3). The default conversation's reads
    /// anything.
    pub public_only: bool,
}

impl WebFetch {
    pub fn new(core: &Arc<Core>, public_only: bool) -> Self {
        Self {
            core: core.clone(),
            public_only,
        }
    }
}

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
                env: web_env(&self.core, cx.model.clone()),
                cancel: cx.cancel.clone(),
            };
            let read = fetch_read_url(&target.path, raw, &web);
            let read = if self.public_only {
                if let Err(e) = guard::check(&target.path).await {
                    return ToolOutput::error(e.to_string());
                }
                guard::public_only(read).await
            } else {
                read.await
            };
            let entry = match read {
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

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::agent::testutil;

    /// A server on the machine itself, answering every request with a plain-text secret.
    async fn local_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let body = "router admin password: hunter2\n";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
                });
            }
        });
        port
    }

    fn text(out: &ToolOutput) -> String {
        out.content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A channel's web_fetch refuses the machine itself, the LAN and the metadata address; the main
    /// conversation's reads them as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_public_copy_refuses_internal_addresses() {
        let (core, _llm, dir) = testutil::core_only(vec![], 200_000);
        let port = local_server().await;
        let cx = ToolCx {
            thread_id: 1,
            cwd: dir.path().to_path_buf(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        };
        let open = WebFetch::new(&core, false)
            .call(json!({"url": format!("http://127.0.0.1:{port}/")}), &cx)
            .await;
        assert!(
            !open.is_error && text(&open).contains("hunter2"),
            "{open:?}"
        );

        let public = WebFetch::new(&core, true);
        for url in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("http://[::ffff:127.0.0.1]:{port}/"),
            "http://169.254.169.254/latest/meta-data/".into(),
            "http://192.168.0.1/".into(),
            "http://10.0.0.1:8080/".into(),
        ] {
            let out = public.call(json!({ "url": url }), &cx).await;
            assert!(out.is_error, "{url}: {out:?}");
            assert!(text(&out).contains("refused"), "{url}: {out:?}");
            assert!(!text(&out).contains("hunter2"));
        }
    }
}
