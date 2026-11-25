//! OWNER: RouterCore. Bundled catalog (dumped from omp pi-catalog) + user custom models.

use std::path::Path;

use crate::Model;

pub struct Catalog {}

impl Catalog {
    /// Bundled catalog plus custom models persisted at `custom_path` (created on first save).
    pub fn load(custom_path: &Path) -> anyhow::Result<Self> {
        todo!("RouterCore: {custom_path:?}")
    }

    pub fn all(&self) -> Vec<Model> {
        todo!("RouterCore")
    }

    /// `provider/id`
    pub fn get(&self, model_ref: &str) -> Option<Model> {
        todo!("RouterCore: {model_ref}")
    }

    pub fn save_custom(&self, model: Model) -> anyhow::Result<()> {
        todo!("RouterCore: {model:?}")
    }
}
