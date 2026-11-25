//! OWNER: RouterAuth. API keys (env + stored) and subscription OAuth credentials with refresh.

use std::collections::BTreeMap;
use std::path::Path;

use crate::Model;

pub struct AuthStore {}

/// What RouterCore needs to authenticate one request.
#[derive(Clone, Debug, Default)]
pub struct ResolvedAuth {
    /// Provider API key (sent the provider's native way, e.g. `x-api-key` for Anthropic).
    pub api_key: Option<String>,
    /// OAuth access token sent as `Authorization: Bearer`.
    pub bearer: Option<String>,
    /// Extra headers required by the credential (e.g. Claude OAuth beta, Codex account id, Copilot editor headers).
    pub headers: BTreeMap<String, String>,
    /// Endpoint override required by the credential (e.g. Copilot enterprise host, Codex backend).
    pub base_url: Option<String>,
}

impl AuthStore {
    /// Credentials file inside the app data dir (0600).
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        todo!("RouterAuth: {path:?}")
    }

    /// Refreshes expired OAuth tokens. Errors name the provider and the fix (e.g. "log in to Claude again").
    pub async fn resolve(&self, model: &Model) -> anyhow::Result<ResolvedAuth> {
        todo!("RouterAuth: {model:?}")
    }
}
