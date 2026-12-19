//! Model router: omp catalog, subscription auth and a hand-written wire layer per provider protocol.

mod antigravity_cli;
mod antigravity_cli_binary;
pub mod auth;
pub mod catalog;
pub mod judge;
pub mod llm;
pub mod quota;
pub mod scripted;
pub mod thinking;
pub mod types;
mod wire;

pub use auth::AuthStore;
pub use catalog::Catalog;
pub use llm::Router;
pub use scripted::ScriptedLlm;
pub use types::*;
/// Audio input: which models take which formats, the omitted-audio note, the providers' size limits.
pub use wire::audio::{AUDIO_OMITTED, accepts_audio, check_audio_size};
/// URL and full header set a model's request goes to (web search groundings reuse the router's transport).
pub use wire::endpoint::{Endpoint as WireEndpoint, target as wire_endpoint};
/// Mime type of image bytes from their magic number (png, jpeg, gif, webp).
pub use wire::images::sniff as sniff_image;

use futures::future::BoxFuture;
use futures::stream::BoxStream;

/// Reads an environment variable.
pub fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

pub type EventStream = BoxStream<'static, Event>;

/// Everything core needs from a model. `Router` is the real one; `ScriptedLlm` replays canned turns in tests.
pub trait Llm: Send + Sync {
    /// Never fails eagerly: transport/auth errors arrive as a terminal `Event::Error`.
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream;

    /// Generates images with an image model (`Model::is_image`). Backends without it fail.
    fn generate_image<'a>(
        &'a self,
        model: &'a Model,
        _req: &'a ImageRequest,
    ) -> BoxFuture<'a, anyhow::Result<ImageResult>> {
        Box::pin(async move {
            anyhow::bail!("image generation is not available for {}", model_ref(model))
        })
    }

    /// Answers typed questions with a judge-only model (`Model::is_judge`). Backends without it fail.
    fn judge<'a>(
        &'a self,
        model: &'a Model,
        _req: &'a judge::JudgeRequest,
    ) -> BoxFuture<'a, anyhow::Result<judge::JudgeResult>> {
        Box::pin(async move { anyhow::bail!("judging is not available for {}", model_ref(model)) })
    }
}
