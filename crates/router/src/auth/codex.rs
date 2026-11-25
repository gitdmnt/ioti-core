//! ChatGPT Plus/Pro (Codex) OAuth: PKCE with the fixed localhost:1455 callback; requests go to the Codex backend.

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::oauth::{self, Callback, Net, Pkce};
use super::{LoginUi, OAuthCred, ResolvedAuth};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub(super) const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const SCOPES: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";
const JWT_PROFILE_CLAIM: &str = "https://api.openai.com/profile";
/// Responses endpoint prefix; RouterCore appends `/responses`.
pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// The backend gates models on it (`/models?client_version=`, `/responses`): an old pin silently hides
/// new SKUs. ponytail: pinned to omp 19.2.1's floor; omp also tracks the latest `@openai/codex` npm
/// release at runtime.
pub const CLIENT_VERSION: &str = "0.169.0";
const ORIGINATOR: &str = "codex_cli_rs";

pub(crate) fn user_agent() -> String {
    format!("{ORIGINATOR}/{CLIENT_VERSION}")
}

pub(super) fn authorize_url(pkce: &Pkce, state: &str, redirect_uri: &str) -> String {
    oauth::authorize_url(
        AUTHORIZE_URL,
        &[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPES),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", ORIGINATOR),
        ],
    )
}

pub(super) async fn login(net: &Net, ui: &dyn LoginUi) -> Result<OAuthCred> {
    let pkce = oauth::pkce();
    let state = oauth::random_state();
    // OpenAI allowlists exactly this redirect URI, so a busy port is an error.
    let callback = Callback::bind("localhost", CALLBACK_PORT, CALLBACK_PATH, false).await?;
    let redirect_uri = callback.redirect_uri.clone();
    let url = authorize_url(&pkce, &state, &redirect_uri);
    let code = oauth::browser_code(ui, &url, callback, &state).await?;
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("code", code.as_str()),
        ("code_verifier", pkce.verifier.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
    ];
    let resp = net.post_form(TOKEN_URL, &[], &form).await?;
    let cred = to_cred(&resp, None)?;
    if cred.account_id.is_none() && cred.email.is_none() {
        return Err(anyhow!("could not read the ChatGPT account from the token"));
    }
    Ok(cred)
}

pub(super) async fn refresh(net: &Net, cred: &OAuthCred) -> Result<OAuthCred> {
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", CLIENT_ID),
        ("refresh_token", cred.refresh.as_str()),
        // AuthAPI refresh diagnostics, as codex-rs sends them (openai/codex#53991). The router only
        // refreshes ahead of expiry.
        ("refresh_reason", "proactive_expiry"),
    ];
    let resp = net.post_form(TOKEN_URL, &[], &form).await?;
    to_cred(&resp, Some(cred))
}

fn to_cred(resp: &Value, stored: Option<&OAuthCred>) -> Result<OAuthCred> {
    let access = oauth::str_at(resp, "/access_token")
        .ok_or_else(|| anyhow!("token response has no access_token"))?;
    let refresh = oauth::str_at(resp, "/refresh_token")
        .map(str::to_owned)
        .or_else(|| stored.map(|s| s.refresh.clone()))
        .ok_or_else(|| anyhow!("token response has no refresh_token"))?;
    let claims = oauth::jwt_claims(access);
    let id_claims = oauth::str_at(resp, "/id_token").and_then(oauth::jwt_claims);
    let claim = |head: &str, field: &str| {
        [&claims, &id_claims].into_iter().flatten().find_map(|c| {
            c.get(head)?
                .get(field)?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };
    Ok(OAuthCred {
        access: access.to_string(),
        refresh,
        expires: oauth::expires_from(resp, access, 0),
        account_id: claim(JWT_AUTH_CLAIM, "chatgpt_account_id")
            .or_else(|| stored?.account_id.clone()),
        email: claim(JWT_PROFILE_CLAIM, "email")
            .map(|e| e.to_lowercase())
            .or_else(|| stored?.email.clone()),
        ..Default::default()
    })
}

pub(crate) fn account_id(token: &str) -> Option<String> {
    let claims = oauth::jwt_claims(token)?;
    claims
        .get(JWT_AUTH_CLAIM)?
        .get("chatgpt_account_id")?
        .as_str()
        .map(str::to_owned)
}

/// Region-pinned enterprise workspaces must declare their residency.
fn residency(token: &str) -> Option<String> {
    let claims = oauth::jwt_claims(token)?;
    let auth = claims.get(JWT_AUTH_CLAIM)?;
    let r = ["chatgpt_data_residency", "chatgpt_compute_residency"]
        .iter()
        .find_map(|k| {
            auth.get(*k)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;
    (!r.eq_ignore_ascii_case("no_constraint")).then(|| r.to_string())
}

pub(super) fn resolved(token: &str, account: Option<&str>) -> ResolvedAuth {
    let mut headers = std::collections::BTreeMap::new();
    if let Some(id) = account.map(str::to_owned).or_else(|| account_id(token)) {
        headers.insert("chatgpt-account-id".into(), id);
    }
    if let Some(r) = residency(token) {
        headers.insert("x-openai-internal-codex-residency".into(), r);
    }
    headers.insert("originator".into(), ORIGINATOR.into());
    headers.insert("version".into(), CLIENT_VERSION.into());
    headers.insert("User-Agent".into(), user_agent());
    ResolvedAuth {
        bearer: Some(token.to_string()),
        headers,
        base_url: Some(CODEX_BASE_URL.into()),
        ..Default::default()
    }
}
