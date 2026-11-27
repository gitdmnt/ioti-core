//! Claude Pro/Max OAuth (PKCE) and the Claude Code request fingerprint it requires.

use anyhow::{Result, anyhow};
use serde_json::json;

use super::oauth::{self, Callback, Net, Pkce};
use super::{LoginUi, OAuthCred, ResolvedAuth};

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
pub(super) const TOKEN_URL: &str = "https://api.anthropic.com/v1/oauth/token";
const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const CALLBACK_PORT: u16 = 54545;
const CALLBACK_PATH: &str = "/callback";
/// Token responses' `expires_in` is shortened by this much.
const EXPIRY_SKEW_MS: i64 = 300_000;

pub const CLAUDE_CODE_VERSION: &str = "2.1.321";
const CLAUDE_CODE_SDK_VERSION: &str = "0.128.0";
const SYSTEM_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const TOOL_PREFIX: &str = "_";
const BETAS: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05,effort-2025-11-24,fallback-credit-2026-06-01";

pub fn user_agent() -> String {
    format!("claude-cli/{CLAUDE_CODE_VERSION} (external, cli)")
}

pub(super) fn authorize_url(pkce: &Pkce, state: &str, redirect_uri: &str) -> String {
    oauth::authorize_url(
        AUTHORIZE_URL,
        &[
            ("client_id", CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPES),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("code", "true"),
        ],
    )
}

pub(super) async fn login(net: &Net, ui: &dyn LoginUi) -> Result<OAuthCred> {
    let pkce = oauth::pkce();
    let state = oauth::random_state();
    let callback = Callback::bind("localhost", CALLBACK_PORT, CALLBACK_PATH, true).await?;
    let redirect_uri = callback.redirect_uri.clone();
    let url = authorize_url(&pkce, &state, &redirect_uri);
    let code = oauth::browser_code(ui, &url, callback, &state).await?;
    let body = json!({
        "grant_type": "authorization_code",
        "client_id": CLIENT_ID,
        "code": code,
        "redirect_uri": redirect_uri,
        "code_verifier": pkce.verifier,
        "state": state,
    });
    let resp = net.post_json(TOKEN_URL, &[], &body).await?;
    to_cred(&resp, None)
}

pub(super) async fn refresh(net: &Net, cred: &OAuthCred) -> Result<OAuthCred> {
    let body = json!({ "grant_type": "refresh_token", "client_id": CLIENT_ID, "refresh_token": cred.refresh });
    let headers = [
        ("anthropic-beta", "oauth-2025-04-20".to_string()),
        (
            "User-Agent",
            format!("anthropic-sdk-typescript/{CLAUDE_CODE_SDK_VERSION} userOAuthProvider"),
        ),
    ];
    let resp = net.post_json(TOKEN_URL, &headers, &body).await?;
    to_cred(&resp, Some(cred))
}

fn to_cred(resp: &serde_json::Value, stored: Option<&OAuthCred>) -> Result<OAuthCred> {
    let access = oauth::str_at(resp, "/access_token")
        .ok_or_else(|| anyhow!("token response has no access_token"))?;
    let refresh = oauth::str_at(resp, "/refresh_token")
        .map(str::to_owned)
        .or_else(|| stored.map(|s| s.refresh.clone()))
        .ok_or_else(|| anyhow!("token response has no refresh_token"))?;
    Ok(OAuthCred {
        access: access.to_string(),
        refresh,
        expires: oauth::expires_from(resp, access, EXPIRY_SKEW_MS),
        email: oauth::str_at(resp, "/account/email_address")
            .map(str::to_owned)
            .or_else(|| stored?.email.clone()),
        account_id: oauth::str_at(resp, "/account/uuid")
            .map(str::to_owned)
            .or_else(|| stored?.account_id.clone()),
        ..Default::default()
    })
}

/// Claude Code fingerprint for OAuth (`sk-ant-oat…`) tokens.
pub(super) fn resolved(token: &str) -> ResolvedAuth {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "x86",
        other => other,
    };
    let os = match std::env::consts::OS {
        "macos" => "MacOS",
        "windows" => "Windows",
        "linux" => "Linux",
        "freebsd" => "FreeBSD",
        other => other,
    };
    let headers = [
        ("anthropic-beta", BETAS.to_string()),
        ("anthropic-dangerous-direct-browser-access", "true".into()),
        ("User-Agent", user_agent()),
        ("x-app", "cli".into()),
        ("X-Stainless-Arch", arch.into()),
        ("X-Stainless-Lang", "js".into()),
        ("X-Stainless-OS", os.into()),
        (
            "X-Stainless-Package-Version",
            CLAUDE_CODE_SDK_VERSION.into(),
        ),
        ("X-Stainless-Retry-Count", "0".into()),
        ("X-Stainless-Runtime", "node".into()),
        ("X-Stainless-Runtime-Version", "v26.12.1".into()),
        ("X-Stainless-Timeout", "600".into()),
    ];
    ResolvedAuth {
        bearer: Some(token.to_string()),
        headers: headers
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        system_prefix: Some(SYSTEM_PREFIX.into()),
        tool_prefix: Some(TOOL_PREFIX.into()),
        ..Default::default()
    }
}
