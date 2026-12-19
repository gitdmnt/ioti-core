//! Persisted, provider-neutral types. Core stores these as JSON; wire formats never leave this crate.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// One entry of the bundled catalog (dumped from omp `pi-catalog`) or a user-defined custom model.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Model {
    pub provider: String,
    pub id: String,
    pub name: String,
    /// omp wire API id, e.g. "openai-completions", "anthropic-messages", "antigravity-acp".
    pub api: String,
    pub base_url: String,
    pub reasoning: bool,
    /// "text", "image", "audio".
    pub input: Vec<String>,
    /// USD per million tokens.
    pub cost: ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// None = chat; "image" = an image generation model (`Router::generate_image`, never a chat model);
    /// "judge" = a judge-only model (`Router::judge`: typed questions in, typed answers out, no text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

impl Model {
    /// Image generation model (the `image` role), not a chat model.
    pub fn is_image(&self) -> bool {
        self.kind.as_deref() == Some("image")
    }

    /// Judge-only model (System One, e.g. TypeSafe Jev): only the `judge` role takes it.
    pub fn is_judge(&self) -> bool {
        self.kind.as_deref() == Some("judge")
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// One `Llm::generate_image` call.
#[derive(Clone, Debug, Default)]
pub struct ImageRequest {
    pub prompt: String,
    /// `WIDTHxHEIGHT`, an aspect ratio like `16:9`, or None/"auto" for the provider default. Providers
    /// without pixel sizes get the nearest aspect ratio.
    pub size: Option<String>,
    /// OpenAI Images `quality` (low, medium, high, xhigh, max, auto); other providers ignore it.
    pub quality: Option<String>,
    /// Images to generate (1 to 10).
    pub count: u32,
    pub cancel: Option<CancellationToken>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedImage {
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct ImageResult {
    pub images: Vec<GeneratedImage>,
    /// Text the model returned besides the images (Gemini, hosted refusals).
    pub text: Option<String>,
    /// Token usage and cost at the image model's catalog rates.
    pub usage: Usage,
    /// Image model the provider reports having run (the Codex backend picks its own).
    pub model: Option<String>,
    pub metrics: RequestMetrics,
}

/// `provider/id` reference stored in bots, issues and stats.
pub fn model_ref(m: &Model) -> String {
    format!("{}/{}", m.provider, m.id)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default)]
        redacted: bool,
    },
    Image {
        mime_type: String,
        /// base64
        data: String,
    },
    /// Audio as read from a file (`read`); wires that take none get `AUDIO_OMITTED` instead.
    Audio {
        mime_type: String,
        /// base64
        data: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// USD. A null amount means the price or usage needed to calculate it is unknown.
    pub cost: Cost,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(from = "StoredCost", into = "StoredCost")]
pub struct Cost {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub total: Option<f64>,
}

#[derive(Serialize, Deserialize)]
struct StoredCost {
    #[serde(default)]
    version: u8,
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    total: Option<f64>,
}

impl From<Cost> for StoredCost {
    fn from(c: Cost) -> Self {
        Self {
            version: 1,
            input: c.input,
            output: c.output,
            cache_read: c.cache_read,
            cache_write: c.cache_write,
            total: c.total,
        }
    }
}

impl From<StoredCost> for Cost {
    fn from(c: StoredCost) -> Self {
        if c.version != 1 {
            return Self::default();
        }
        Self {
            input: c.input,
            output: c.output,
            cache_read: c.cache_read,
            cache_write: c.cache_write,
            total: c.total,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User {
        content: Vec<Content>,
        timestamp: i64,
    },
    Assistant {
        content: Vec<Content>,
        provider: String,
        model: String,
        api: String,
        usage: Usage,
        stop_reason: StopReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        timestamp: i64,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        content: Vec<Content>,
        is_error: bool,
        timestamp: i64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema object.
    pub parameters: Value,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheTtl {
    /// ~5 minutes
    Short,
    /// ~1 hour
    Long,
}

/// A system prompt section. Core freezes these per compaction epoch; `cache` marks a cache breakpoint after it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SystemBlock {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheTtl>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Context {
    pub system: Vec<SystemBlock>,
    pub messages: Vec<Message>,
    /// Must be sorted by name by the caller; providers serialize them first, so order changes bust the cache.
    pub tools: Vec<ToolDef>,
}

/// Reasoning effort, least to most intensive (omp's ladder). Stored as its lowercase name, so the
/// older `low`, `medium` and `high` values read unchanged. A model may serve only some levels; the
/// router clamps a request to them (`thinking::clamp`). `Off` asks the provider to turn thinking off
/// (omp's `off`), unlike an unset effort, which sends nothing.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 7] = [
        Effort::Off,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }

    pub fn parse(s: &str) -> Option<Effort> {
        Effort::ALL.into_iter().find(|e| e.as_str() == s)
    }
}

#[derive(Clone, Debug, Default)]
pub struct StreamOptions {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning: Option<Effort>,
    /// Sent as OpenAI `prompt_cache_key` / session affinity where supported.
    pub session_id: Option<String>,
    /// TTL for the trailing breakpoint on the last message (Anthropic). None = no message breakpoint.
    pub message_cache: Option<CacheTtl>,
    /// Text sent as one extra user message at the very end of every request and never stored in the
    /// history (omp's per-call context). It stays close to the newest turn however long the thread grows,
    /// and sits after the message cache breakpoint, so it never breaks the cached prefix.
    pub tail_reminder: Option<String>,
    pub cancel: Option<CancellationToken>,
}

/// Transport facts for stats. Numbers only.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RequestMetrics {
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub http_status: Option<u16>,
    pub retries: u32,
    /// Normalized rate-limit headers (e.g. "requests-remaining" -> "42").
    #[serde(default)]
    pub rate_limit: BTreeMap<String, String>,
    /// Subscription windows from the response headers (Claude 5h/weekly, Codex primary/secondary).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota: Vec<crate::quota::QuotaWindow>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Start,
    TextDelta {
        index: usize,
        delta: String,
    },
    ThinkingDelta {
        index: usize,
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallDelta {
        index: usize,
        delta: String,
    },
    ToolCallEnd {
        index: usize,
        id: String,
        name: String,
        arguments: Value,
    },
    /// `message` is always `Message::Assistant`.
    Done {
        message: Message,
        metrics: RequestMetrics,
    },
    /// `message` is `Message::Assistant` with `stop_reason` Error or Aborted and `error` set.
    Error {
        message: Message,
        metrics: RequestMetrics,
    },
}

#[cfg(test)]
mod cost_tests {
    use super::*;

    #[test]
    fn old_costs_are_unknown_and_new_costs_round_trip() {
        let old = r#"{"input":0.0,"output":1.0,"cache_read":0.0,"cache_write":0.0,"total":1.0}"#;
        assert_eq!(serde_json::from_str::<Cost>(old).unwrap(), Cost::default());
        let cost = Cost {
            total: Some(0.0),
            ..Cost::default()
        };
        let json = serde_json::to_string(&cost).unwrap();
        assert_eq!(serde_json::from_str::<Cost>(&json).unwrap(), cost);
    }
}
