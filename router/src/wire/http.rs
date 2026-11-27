//! Shared HTTP: one client, request sending and SSE / NDJSON framing of streaming bodies.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;

use super::{Frame, Request};

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
});

pub(super) fn client() -> &'static reqwest::Client {
    &CLIENT
}

pub(super) async fn send(req: &Request) -> Result<reqwest::Response, String> {
    // Headers first: `json` only sets content-type when missing, while `header` appends, so the other
    // order sent `application/json` twice (the Codex backend rejects that as unsupported).
    let mut b = CLIENT.post(&req.url);
    for (k, v) in &req.headers {
        b = b.header(k, v);
    }
    b.json(&req.body)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))
}

/// Header names are lowercase in `HeaderMap`; non-UTF-8 values are dropped.
pub(super) fn header_map(h: &reqwest::header::HeaderMap) -> BTreeMap<String, String> {
    h.iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect()
}

/// Splits a streaming body into SSE event data (or NDJSON lines).
pub(super) struct Frames {
    body: BoxStream<'static, reqwest::Result<bytes::Bytes>>,
    buf: Vec<u8>,
    ndjson: bool,
    data: String,
    ready: std::collections::VecDeque<Frame>,
    eof: bool,
}

impl Frames {
    pub fn new(resp: reqwest::Response, ndjson: bool) -> Self {
        Self {
            body: resp.bytes_stream().boxed(),
            buf: Vec::new(),
            ndjson,
            data: String::new(),
            ready: Default::default(),
            eof: false,
        }
    }

    pub async fn next(&mut self) -> Option<Result<Frame, String>> {
        loop {
            if let Some(f) = self.ready.pop_front() {
                return Some(Ok(f));
            }
            if self.eof {
                return None;
            }
            match self.body.next().await {
                Some(Ok(bytes)) => self.buf.extend_from_slice(&bytes),
                Some(Err(e)) => return Some(Err(format!("stream read failed: {e}"))),
                None => {
                    self.eof = true;
                    self.buf.push(b'\n');
                }
            }
            while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
                self.buf.drain(..=pos);
                self.line(line.trim_end_matches('\r'));
            }
            if self.eof {
                self.dispatch();
            }
        }
    }

    fn line(&mut self, line: &str) {
        if self.ndjson {
            if !line.trim().is_empty() {
                self.ready.push_back(Frame {
                    data: line.to_string(),
                });
            }
            return;
        }
        // `event:`, `id:` and comment lines carry nothing the payload does not.
        if line.is_empty() {
            self.dispatch();
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }

    fn dispatch(&mut self) {
        if !self.data.is_empty() {
            self.ready.push_back(Frame {
                data: std::mem::take(&mut self.data),
            });
        }
    }
}
