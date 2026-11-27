//! OWNER: CoreBots. The `web` crate under its old path, and its environment built from `Core`.
//!
//! Transitional (design-crate-split S1): the newtype keeps `ToolCx::web` and the callers outside
//! `tools/` and `agent.rs` unchanged until `ToolCx::web` becomes `ToolCx::model`.

use std::path::Path;
use std::sync::Arc;

use router::Model;
pub use web::*;

use crate::Core;

/// The `web` crate's environment for one thread.
#[derive(Clone, Debug)]
pub struct WebEnv(pub web::WebEnv);

impl WebEnv {
    pub fn new(core: &Core, model: Option<Model>) -> Self {
        Self(env(core, model))
    }
}

/// Credentials and catalog of `core`, settings from its DB, the cache next to the DB file.
pub fn env(core: &Core, model: Option<Model>) -> web::WebEnv {
    let db = core.db.clone();
    let db_path = core
        .db
        .with(|conn| Ok(conn.path().map(str::to_string)))
        .ok()
        .flatten()
        .filter(|p| !p.is_empty());
    web::WebEnv {
        auth: core.auth.clone(),
        catalog: core.catalog.clone(),
        settings: Arc::new(move |key| db.setting(key).ok().flatten()),
        cache_dir: db_path
            .as_deref()
            .and_then(|p| Path::new(p).parent())
            .map(Path::to_path_buf),
        model,
    }
}
