//! OWNER: CoreBots. `web_search` and `web_fetch`, ported from omp (`src/web`, `src/tools/fetch.ts`).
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
use std::sync::Arc;

use router::{AuthStore, Catalog, Model};
use tokio_util::sync::CancellationToken;

use crate::{Core, Db};

/// One web tool call: its environment and the caller's cancellation.
#[derive(Clone, Debug)]
pub struct WebCx {
    pub env: WebEnv,
    pub cancel: CancellationToken,
}

/// What the web tools need from the harness: credentials, the model catalog, settings, and the
/// session model (`hosted` search runs through its provider's grounding).
#[derive(Clone)]
pub struct WebEnv {
    pub auth: Arc<AuthStore>,
    pub catalog: Arc<Catalog>,
    pub db: Db,
    /// The model driving the calling thread.
    pub model: Option<Model>,
}

impl WebEnv {
    pub fn new(core: &Core, model: Option<Model>) -> Self {
        Self {
            auth: core.auth.clone(),
            catalog: core.catalog.clone(),
            db: core.db.clone(),
            model,
        }
    }

    /// Credential for a web service (`exa`, `brave`, `jina`, ...): env var, stored API key, then OAuth access token.
    pub async fn credential(&self, provider: &str) -> Option<String> {
        self.auth.credential(provider).await
    }

    /// `settings` row, `None` when unset or undecodable.
    pub fn setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.db.setting(key).ok().flatten()
    }
}

impl fmt::Debug for WebEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebEnv")
            .field("model", &self.model.as_ref().map(router::model_ref))
            .finish_non_exhaustive()
    }
}
