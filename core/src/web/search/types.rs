//! Search response types (omp `web-search-types.ts`, `web/search/types.ts`).

use std::fmt;

use serde::Serialize;

/// Default hard timeout for each provider transport, seconds.
pub const DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS: u64 = 60;
/// Maximum configurable hard timeout, seconds.
pub const MAX_WEB_SEARCH_TIMEOUT_SECONDS: u64 = 300;

/// `(id, label)` of every search implementation: `web/*` engines and the chat-model groundings.
pub const SEARCH_PROVIDER_LABELS: &[(&str, &str)] = &[
    ("parallel", "Parallel"),
    ("perplexity", "Perplexity"),
    ("gemini", "Gemini"),
    ("anthropic", "Anthropic"),
    ("codex", "OpenAI Codex"),
    ("openai", "OpenAI API"),
    ("xai", "xAI"),
    ("openrouter", "OpenRouter"),
    ("zai", "Z.AI"),
    ("exa", "Exa"),
    ("tinyfish", "TinyFish"),
    ("keenable", "Keenable"),
    ("sofya", "Sofya"),
    ("jina", "Jina"),
    ("kagi", "Kagi"),
    ("tavily", "Tavily"),
    ("firecrawl", "Firecrawl"),
    ("brave", "Brave"),
    ("deepseek", "DeepSeek"),
    ("kimi", "Kimi"),
    ("synthetic", "Synthetic"),
    ("ollama", "Ollama"),
    ("searxng", "SearXNG"),
    ("startpage", "Startpage"),
    ("duckduckgo", "DuckDuckGo"),
    ("ecosia", "Ecosia"),
    ("google", "Google"),
    ("mojeek", "Mojeek"),
    ("public", "Public Web"),
    ("hackernews", "Hacker News"),
];

/// Label for a provider id; unknown ids fall back to the id.
pub fn provider_label(id: &str) -> &str {
    SEARCH_PROVIDER_LABELS
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(id, |(_, l)| l)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Recency {
    Day,
    Week,
    Month,
    Year,
}

impl Recency {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    pub fn days(self) -> i64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
            Self::Year => 365,
        }
    }
}

/// One search result.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SearchSource {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
    /// ISO date string or relative ("2d ago").
    pub published_date: Option<String>,
    /// Age in seconds, for uniform formatting.
    pub age_seconds: Option<i64>,
    pub author: Option<String>,
}

/// Citation with text reference (LLM-mediated providers).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SearchCitation {
    pub url: String,
    pub title: String,
    pub cited_text: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SearchUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Anthropic: web search requests made.
    pub search_requests: Option<u64>,
    /// Perplexity: combined token count.
    pub total_tokens: Option<u64>,
}

/// Unified response across providers.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SearchResponse {
    /// Provider id, or "none".
    pub provider: String,
    /// Synthesized answer text (LLM-mediated providers).
    pub answer: Option<String>,
    pub sources: Vec<SearchSource>,
    pub citations: Vec<SearchCitation>,
    /// Intermediate search queries (anthropic, ...).
    pub search_queries: Vec<String>,
    /// Follow-up question suggestions.
    pub related_questions: Vec<String>,
    pub usage: Option<SearchUsage>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    /// e.g. "oauth", "api-key".
    pub auth_mode: Option<String>,
}

/// Provider failure with an optional HTTP-style status (204 marks a sourceless answer).
#[derive(Clone, Debug, PartialEq)]
pub struct SearchProviderError {
    pub provider: String,
    pub message: String,
    pub status: Option<u16>,
}

impl SearchProviderError {
    pub fn new(provider: &str, message: impl Into<String>, status: Option<u16>) -> Self {
        Self {
            provider: provider.to_string(),
            message: message.into(),
            status,
        }
    }
}

impl fmt::Display for SearchProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SearchProviderError {}

/// Why one provider attempt failed.
#[derive(Clone, Debug, PartialEq)]
pub enum SearchError {
    /// The caller cancelled; the chain stops.
    Aborted,
    Provider(SearchProviderError),
    /// Any other failure (transport, decoding), message only.
    Other(String),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aborted => f.write_str("Operation aborted"),
            Self::Provider(e) => e.fmt(f),
            Self::Other(m) => f.write_str(m),
        }
    }
}

impl From<SearchProviderError> for SearchError {
    fn from(e: SearchProviderError) -> Self {
        Self::Provider(e)
    }
}

impl From<crate::web::http::Aborted> for SearchError {
    fn from(_: crate::web::http::Aborted) -> Self {
        Self::Aborted
    }
}

impl From<reqwest::Error> for SearchError {
    fn from(e: reqwest::Error) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<serde_json::Error> for SearchError {
    fn from(e: serde_json::Error) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<anyhow::Error> for SearchError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(format!("{e:#}"))
    }
}
