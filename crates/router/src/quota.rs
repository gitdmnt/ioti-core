//! OWNER: RouterAuth. Subscription quota windows (Claude, Codex, Copilot, Gemini, xAI).

use serde::{Deserialize, Serialize};

use crate::AuthStore;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuotaWindow {
    pub provider: String,
    /// e.g. "5h", "weekly", "monthly-premium"
    pub window: String,
    pub used_fraction: f64,
    /// unix ms
    pub resets_at: Option<i64>,
}

/// Windows for every logged-in subscription; providers without a quota API are skipped.
pub async fn fetch_all(auth: &AuthStore) -> Vec<QuotaWindow> {
    let _ = auth;
    todo!("RouterAuth")
}
