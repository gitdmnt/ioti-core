//! OWNER: CoreBots. The engine of `web_search` and `web_fetch`, ported from omp (`src/web`, `src/tools/fetch.ts`).
//!
//! `search` runs the configured engine chain with fallback; `fetch` renders a URL through the
//! site-specific `scrapers`, then generic content negotiation and reader backends.

pub mod fetch;
pub mod guard;
pub mod http;
pub mod markit;
pub mod scrapers;
pub mod search;
pub mod services;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use ioti_router::{AuthStore, Catalog, Model};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// One web tool call: its environment and the caller's cancellation.
#[derive(Clone, Debug)]
pub struct WebCx {
    pub env: WebEnv,
    pub cancel: CancellationToken,
}

/// Looks up a setting by key: its JSON value, `None` when unset or unreadable.
pub type Settings = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

/// What the web tools need from the host: credentials, the model catalog, settings, the cache
/// directory, and the session model (`hosted` search runs through its provider's grounding).
#[derive(Clone)]
pub struct WebEnv {
    pub auth: Arc<AuthStore>,
    pub catalog: Arc<Catalog>,
    pub settings: Settings,
    /// Where on-disk caches (docs.rs rustdoc JSON) go, as `<dir>/webcache`; `None` = the system temp dir.
    pub cache_dir: Option<PathBuf>,
    /// The model driving the calling thread.
    pub model: Option<Model>,
}

impl WebEnv {
    /// Credential for a web service (`exa`, `brave`, `jina`, ...): env var, stored API key, then OAuth access token.
    pub async fn credential(&self, provider: &str) -> Option<String> {
        self.auth.credential(provider).await
    }

    /// Setting `key`, `None` when unset or undecodable.
    pub fn setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        serde_json::from_value((self.settings)(key)?).ok()
    }
}

impl fmt::Debug for WebEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebEnv")
            .field("model", &self.model.as_ref().map(ioti_router::model_ref))
            .finish_non_exhaustive()
    }
}
