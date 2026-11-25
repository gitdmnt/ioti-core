//! Search provider contract (omp `web/search/providers/base.ts`, `provider.ts`).

use std::time::Duration;

use futures::future::BoxFuture;
use router::Model;

use super::query::StructuredQuery;
use super::types::{Recency, SearchError, SearchResponse};
use crate::web::WebCx;

/// Shared parameters passed to providers.
pub struct SearchParams<'a> {
    pub query: &'a str,
    /// Structured view of `query`. Providers SHOULD map constraints onto native API parameters or
    /// engine query syntax and stay lenient otherwise: the pipeline post-filters every response.
    pub parsed: &'a StructuredQuery,
    pub limit: Option<u32>,
    /// Pure time filter. Providers without temporal filtering MUST ignore it silently.
    pub recency: Option<Recency>,
    pub system_prompt: &'a str,
    /// Hard timeout for this provider's search transport.
    pub timeout: Duration,
    pub max_output_tokens: Option<u32>,
    pub num_search_results: Option<u32>,
    pub temperature: Option<f64>,
    /// The catalog model that chose a grounding backend (`None` for pure engines).
    pub model: Option<&'a Model>,
    /// Whether the candidate came from an explicit chain entry.
    pub explicit: bool,
    /// Credentials (`cx.env.credential`, `cx.env.auth.resolve`), settings, cancellation.
    pub cx: &'a WebCx,
}

pub trait SearchProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;

    /// Whether the provider has what it needs right now; `false` skips it in the automatic chain.
    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool>;

    /// Whether to run when explicitly selected even if `is_available` rejects it for the auto chain
    /// (e.g. Perplexity's anonymous endpoint). Defaults to `is_available`.
    fn is_explicitly_available<'a>(
        &'a self,
        cx: &'a WebCx,
        model: Option<&'a Model>,
    ) -> BoxFuture<'a, bool> {
        self.is_available(cx, model)
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>>;
}
