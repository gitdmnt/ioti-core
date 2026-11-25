use std::collections::VecDeque;
use std::sync::Mutex;

use futures::stream;

use crate::{
    Content, Context, Event, EventStream, Llm, Message, Model, RequestMetrics, StopReason,
    StreamOptions, Usage,
};

/// Test double: each `stream` call pops the next scripted assistant content and records the context it saw.
#[derive(Default)]
pub struct ScriptedLlm {
    turns: Mutex<VecDeque<Vec<Content>>>,
    pub seen: Mutex<Vec<Context>>,
}

impl ScriptedLlm {
    pub fn new(turns: impl IntoIterator<Item = Vec<Content>>) -> Self {
        Self {
            turns: Mutex::new(turns.into_iter().collect()),
            seen: Mutex::default(),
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
    fn stream(&self, model: &Model, ctx: &Context, _opts: &StreamOptions) -> EventStream {
        self.seen.lock().unwrap().push(ctx.clone());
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
}
