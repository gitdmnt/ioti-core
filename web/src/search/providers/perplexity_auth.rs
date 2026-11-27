//! Perplexity credential discovery (omp `providers/perplexity-auth.ts`).

use base64::Engine;
use ioti_router::auth::CredentialSource;

use crate::WebEnv;

pub const PERPLEXITY_CHAT_BASE_URL: &str = "https://api.perplexity.ai";
pub const PERPLEXITY_RESPONSES_BASE_URL: &str = "https://api.perplexity.ai/v1";
pub const OAUTH_EXPIRY_BUFFER_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiConfig {
    pub api_key: String,
    pub use_responses: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PerplexityAuth {
    ApiKey(ApiConfig),
    /// Session bearer (the Perplexity session JWT).
    Oauth(String),
    Cookies(String),
    Anonymous,
}

/// Configured credential origins for `perplexity` (omp `keys.source`).
fn sources(env: &WebEnv) -> Vec<CredentialSource> {
    env.auth
        .status()
        .into_iter()
        .filter(|s| s.provider == "perplexity")
        .map(|s| s.source)
        .collect()
}

/// Whether any Perplexity credential is configured (omp `keys.source("perplexity") !== undefined`).
pub fn has_credential_source(env: &WebEnv) -> bool {
    !sources(env).is_empty()
}

/// The direct API-key endpoint. OpenRouter keys are never borrowed. When the active credential is
/// an OAuth session its token is a session JWT, not an api.perplexity.ai key: sending it to the
/// direct API would 401 and mask the real failure, so the ask-endpoint method covers it instead.
async fn get_api_config(env: &WebEnv) -> Option<ApiConfig> {
    if sources(env).contains(&CredentialSource::Oauth) {
        return None;
    }
    let api_key = env.credential("perplexity").await?;
    Some(ApiConfig {
        api_key,
        use_responses: ioti_router::env_var("PI_PERPLEXITY_RESPONSES").as_deref() == Some("1"),
    })
}

/// A Perplexity JWT's `exp` claim in ms; `None` without one (sessions are effectively non-expiring).
pub fn jwt_expiry_ms(token: &str) -> Option<i64> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts[1].is_empty() {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .ok()?;
    let decoded: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let exp = decoded.get("exp")?.as_f64().filter(|e| e.is_finite())?;
    Some((exp * 1000.0) as i64)
}

/// All available auth methods in priority order: cookies, OAuth session, API key, else anonymous.
pub async fn get_available_auth_methods(env: &WebEnv) -> Vec<PerplexityAuth> {
    let mut methods = Vec::new();

    if let Some(cookies) = ioti_router::env_var("PERPLEXITY_COOKIES")
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
    {
        methods.push(PerplexityAuth::Cookies(cookies));
    }

    // OAuth access is the stored credential only when no API key or env var shadows it.
    let src = sources(env);
    if src.contains(&CredentialSource::Oauth)
        && !src.contains(&CredentialSource::ApiKey)
        && !src.contains(&CredentialSource::Env)
        && let Some(token) = env.credential("perplexity").await
    {
        let now = chrono::Utc::now().timestamp_millis();
        if jwt_expiry_ms(&token).is_none_or(|exp| exp > now + OAUTH_EXPIRY_BUFFER_MS) {
            methods.push(PerplexityAuth::Oauth(token));
        }
    }

    if let Some(config) = get_api_config(env).await {
        methods.push(PerplexityAuth::ApiKey(config));
    }

    if methods.is_empty() {
        methods.push(PerplexityAuth::Anonymous);
    }
    methods
}

/// Random RFC 4122 v4 UUID (omp `crypto.randomUUID()`).
pub fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}
