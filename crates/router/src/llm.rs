//! OWNER: RouterCore. genai-backed `Llm`: wire-API -> AdapterKind mapping, message conversion, retries, metrics.

use std::sync::Arc;

use crate::{AuthStore, Catalog, Context, EventStream, Llm, Model, StreamOptions};

pub struct Router {
    pub catalog: Arc<Catalog>,
    pub auth: Arc<AuthStore>,
}

impl Router {
    pub fn new(catalog: Arc<Catalog>, auth: Arc<AuthStore>) -> anyhow::Result<Self> {
        Ok(Self { catalog, auth })
    }
}

impl Llm for Router {
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
        todo!("RouterCore: {model:?} {ctx:?} {opts:?}")
    }
}
