use std::collections::VecDeque;
use std::sync::Mutex;

use futures::future::BoxFuture;
use futures::stream;

use crate::{
    Content, Context, Event, EventStream, GeneratedImage, ImageRequest, ImageResult, Llm, Message,
    Model, RequestMetrics, StopReason, StreamOptions, Usage,
};

/// What `ScriptedLlm::generate_image` returns for every image: PNG magic plus a marker.
pub const SCRIPTED_IMAGE: &[u8] = b"\x89PNG\r\n\x1a\nscripted";

/// Test double: each `stream` call pops the next scripted assistant content and records the context (and
/// options) it saw.
#[derive(Default)]
pub struct ScriptedLlm {
    turns: Mutex<VecDeque<Vec<Content>>>,
    pub seen: Mutex<Vec<Context>>,
    /// The options of each `stream` call, parallel to `seen`.
    pub seen_opts: Mutex<Vec<StreamOptions>>,
    /// Prompts of `generate_image` calls.
    pub image_prompts: Mutex<Vec<String>>,
}

impl ScriptedLlm {
    pub fn new(turns: impl IntoIterator<Item = Vec<Content>>) -> Self {
        Self {
            turns: Mutex::new(turns.into_iter().collect()),
            seen: Mutex::default(),
            seen_opts: Mutex::default(),
            image_prompts: Mutex::default(),
        }
    }

    pub fn text(s: &str) -> Vec<Content> {
        vec![Content::Text { text: s.into() }]
    }

    pub fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<Content> {
        vec![Content::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }]
    }
}

impl Llm for ScriptedLlm {
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
        self.seen.lock().unwrap().push(ctx.clone());
        self.seen_opts.lock().unwrap().push(opts.clone());
        let content = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("ScriptedLlm: no scripted turn left");
        let stop_reason = if content
            .iter()
            .any(|c| matches!(c, Content::ToolCall { .. }))
        {
            StopReason::ToolUse
        } else {
            StopReason::Stop
        };
        let message = Message::Assistant {
            content,
            provider: model.provider.clone(),
            model: model.id.clone(),
            api: model.api.clone(),
            usage: Usage::default(),
            stop_reason,
            error: None,
            timestamp: 0,
        };
        Box::pin(stream::iter([
            Event::Start,
            Event::Done {
                message,
                metrics: RequestMetrics::default(),
            },
        ]))
    }

    fn generate_image<'a>(
        &'a self,
        model: &'a Model,
        req: &'a ImageRequest,
    ) -> BoxFuture<'a, anyhow::Result<ImageResult>> {
        self.image_prompts.lock().unwrap().push(req.prompt.clone());
        let image = GeneratedImage {
            mime_type: "image/png".into(),
            data: SCRIPTED_IMAGE.to_vec(),
        };
        let out = ImageResult {
            images: vec![image; req.count.max(1) as usize],
            model: Some(model.id.clone()),
            ..Default::default()
        };
        Box::pin(async move { Ok(out) })
    }
}
