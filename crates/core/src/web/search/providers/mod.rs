//! Search engines and grounding backends. Each module defines `pub struct Provider` implementing
//! [`SearchProvider`].

mod anthropic;
mod brave;
pub mod browser_headers;
pub mod browser_page;
mod codex;
mod deepseek;
mod duckduckgo;
mod ecosia;
mod exa;
mod firecrawl;
mod gemini;
mod google;
mod hackernews;
mod jina;
mod kagi;
mod keenable;
mod kimi;
mod mojeek;
mod ollama;
mod openai;
mod openrouter;
pub mod parallel;
mod perplexity;
pub mod perplexity_auth;
mod public;
mod searxng;
mod sofya;
mod startpage;
mod synthetic;
mod tavily;
mod tinyfish;
pub mod utils;
pub mod xai;
mod zai;

use super::provider::SearchProvider;

/// Pure search engines (omp `web/<id>` catalog models), in omp's registry order.
pub const ENGINE_IDS: &[&str] = &[
    "perplexity",
    "zai",
    "exa",
    "tinyfish",
    "keenable",
    "sofya",
    "jina",
    "kagi",
    "tavily",
    "firecrawl",
    "brave",
    "deepseek",
    "kimi",
    "parallel",
    "synthetic",
    "ollama",
    "searxng",
    "duckduckgo",
    "google",
    "ecosia",
    "startpage",
    "mojeek",
    "public",
    "hackernews",
];

/// Pure search engine by id.
pub fn engine(id: &str) -> Option<&'static dyn SearchProvider> {
    Some(match id {
        "perplexity" => &perplexity::Provider,
        "zai" => &zai::Provider,
        "exa" => &exa::Provider,
        "tinyfish" => &tinyfish::Provider,
        "keenable" => &keenable::Provider,
        "sofya" => &sofya::Provider,
        "jina" => &jina::Provider,
        "kagi" => &kagi::Provider,
        "tavily" => &tavily::Provider,
        "firecrawl" => &firecrawl::Provider,
        "brave" => &brave::Provider,
        "deepseek" => &deepseek::Provider,
        "kimi" => &kimi::Provider,
        "parallel" => &parallel::Provider,
        "synthetic" => &synthetic::Provider,
        "ollama" => &ollama::Provider,
        "searxng" => &searxng::Provider,
        "duckduckgo" => &duckduckgo::Provider,
        "google" => &google::Provider,
        "ecosia" => &ecosia::Provider,
        "startpage" => &startpage::Provider,
        "mojeek" => &mojeek::Provider,
        "public" => &public::Provider,
        "hackernews" => &hackernews::Provider,
        _ => return None,
    })
}

/// Grounding backend a chat model declares (`Compat::web_search`).
pub fn grounded(grounding: &str) -> Option<&'static dyn SearchProvider> {
    Some(match grounding {
        "gemini" => &gemini::Provider,
        "anthropic" => &anthropic::Provider,
        "codex" => &codex::Provider,
        "xai" => &xai::Provider,
        "openrouter" => &openrouter::Provider,
        "openai" => &openai::Provider,
        _ => return None,
    })
}
