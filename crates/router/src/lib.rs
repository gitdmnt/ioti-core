//! Model router: omp catalog, subscription auth and a hand-written wire layer per provider protocol.

pub mod auth;
pub mod catalog;
pub mod gemini_cli;
pub mod llm;
pub mod quota;
pub mod scripted;
pub mod types;
mod wire;

pub use auth::AuthStore;
pub use catalog::Catalog;
pub use llm::Router;
pub use scripted::ScriptedLlm;
pub use types::*;

use futures::stream::BoxStream;

pub type EventStream = BoxStream<'static, Event>;

/// Everything core needs from a model. `Router` is the real one; `ScriptedLlm` replays canned turns in tests.
pub trait Llm: Send + Sync {
    /// Never fails eagerly: transport/auth errors arrive as a terminal `Event::Error`.
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream;
}
