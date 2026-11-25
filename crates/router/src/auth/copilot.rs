//! GitHub Copilot: GitHub device flow; the GitHub token is sent directly to the Copilot API with Copilot CLI identity headers.
//! (Current omp dropped the `copilot_internal/v2/token` exchange: api.githubcopilot.com accepts the GitHub OAuth token.)

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use super::oauth::{self, Net};
use super::{LoginUi, OAuthCred, ResolvedAuth};

/// Minimal-grant app for github.com; GitHub Enterprise instances only know the Copilot CLI app.
const PUBLIC_CLIENT_ID: &str = "Ov23li8tweQw6odWQebz";
const ENTERPRISE_CLIENT_ID: &str = "Ov23ctDVkRmgkPke0Mmm";
const CLI_VERSION: &str = "1.0.82";
const API_VERSION: &str = "2026-08-01";
pub const DEFAULT_BASE_URL: &str = "https://api.githubcopilot.com";
const CHAT_INTEGRATION_ID: &str = "copilot-chat";
const CLI_INTEGRATION_ID: &str = "copilot-developer-cli";
const FAR_FUTURE_MS: i64 = 10 * 365 * 24 * 3_600_000;

pub(crate) fn cli_user_agent() -> String {
    format!("copilot/{CLI_VERSION}")
}

/// Enterprise host from user input; `None` for github.com.
pub(super) fn normalize_domain(input: &str) -> Result<Option<String>> {
    let s = input.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let host = url::Url::parse(&with_scheme)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .ok_or_else(|| anyhow!("invalid GitHub Enterprise URL/domain: {s}"))?;
    Ok((!matches!(
        host.as_str(),
        "github.com" | "www.github.com" | "api.github.com"
    ))
    .then_some(host))
}

pub(super) fn base_url(enterprise: Option<&str>, api_endpoint: Option<&str>) -> String {
    if let Some(e) = api_endpoint {
        return e.trim_end_matches('/').to_string();
    }
    match enterprise {
        Some(d) if d.starts_with("copilot-api.") => format!("https://{d}"),
        Some(d) => format!("https://copilot-api.{d}"),
        None => DEFAULT_BASE_URL.into(),
    }
}

fn api_headers(enterprise: bool) -> BTreeMap<String, String> {
    let integration = if enterprise {
        CLI_INTEGRATION_ID
    } else {
        CHAT_INTEGRATION_ID
    };
    [
        ("User-Agent", cli_user_agent()),
        ("Editor-Version", cli_user_agent()),
        ("Copilot-Integration-Id", integration.to_string()),
        ("Copilot-Harness-Id", "copilot-sdk".to_string()),
        ("Openai-Intent", "conversation-agent".to_string()),
        ("X-GitHub-Api-Version", API_VERSION.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

pub(super) fn resolved(
    token: &str,
    enterprise: Option<&str>,
    api_endpoint: Option<&str>,
) -> ResolvedAuth {
    ResolvedAuth {
        bearer: Some(token.to_string()),
        headers: api_headers(enterprise.is_some()),
        base_url: Some(base_url(enterprise, api_endpoint)),
        ..Default::default()
    }
}

/// GitHub OAuth tokens do not expire; refreshing only pushes the expiry out.
pub(super) fn refresh(cred: &OAuthCred) -> OAuthCred {
    OAuthCred {
        expires: oauth::now_ms() + FAR_FUTURE_MS,
        ..cred.clone()
    }
}

pub(super) async fn login(net: &Net, ui: &dyn LoginUi) -> Result<OAuthCred> {
    let input = ui
        .prompt("GitHub Enterprise URL/domain (leave blank for github.com)")
        .await?;
    let enterprise = normalize_domain(&input)?;
    let domain = enterprise.clone().unwrap_or_else(|| "github.com".into());
    let client_id = if enterprise.is_some() {
        ENTERPRISE_CLIENT_ID
    } else {
        PUBLIC_CLIENT_ID
    };
    let headers = [
        ("Accept", "application/json".to_string()),
        ("User-Agent", "copilot-developer-action/0.0.1".to_string()),
    ];
    let device = net
        .post_form(
            &format!("https://{domain}/login/device/code"),
            &headers,
            &[("client_id", client_id), ("scope", "read:user")],
        )
        .await?;
    let (Some(device_code), Some(user_code), Some(verification_uri)) = (
        oauth::str_at(&device, "/device_code"),
        oauth::str_at(&device, "/user_code"),
        oauth::str_at(&device, "/verification_uri"),
    ) else {
        bail!("invalid device code response from {domain}");
    };
    ui.show_device_code(user_code, verification_uri);
    let token = oauth::poll_device(
        net,
        &format!("https://{domain}/login/oauth/access_token"),
        &headers,
        &[
            ("client_id", client_id),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ],
        device.get("interval").and_then(Value::as_u64).unwrap_or(5) + 1,
        device
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(900),
    )
    .await?;
    let token = oauth::str_at(&token, "/access_token")
        .unwrap_or_default()
        .to_string();
    let api_endpoint = discover_endpoint(net, &token, enterprise.as_deref()).await;
    enable_models(net, &token, enterprise.as_deref(), api_endpoint.as_deref()).await;
    Ok(OAuthCred {
        access: token.clone(),
        refresh: token,
        expires: oauth::now_ms() + FAR_FUTURE_MS,
        enterprise_url: enterprise,
        api_endpoint,
        ..Default::default()
    })
}

/// Plan-specific API host (`api.individual.githubcopilot.com`, …); best effort.
async fn discover_endpoint(net: &Net, token: &str, enterprise: Option<&str>) -> Option<String> {
    let api = enterprise.map_or_else(
        || "https://api.github.com".to_string(),
        |d| format!("https://api.{d}"),
    );
    let headers = [
        ("Accept", "application/json".to_string()),
        ("Authorization", format!("token {token}")),
        ("User-Agent", cli_user_agent()),
    ];
    let user = net
        .get_json(&format!("{api}/copilot_internal/user"), &headers)
        .await
        .ok()?;
    oauth::str_at(&user, "/endpoints/api")
        .filter(|u| u.starts_with("https://"))
        .map(|u| u.trim_end_matches('/').to_string())
}

/// Accepts the model policy for every model that needs it (Claude, Grok, …); best effort.
async fn enable_models(
    net: &Net,
    token: &str,
    enterprise: Option<&str>,
    api_endpoint: Option<&str>,
) {
    let base = base_url(enterprise, api_endpoint);
    let mut headers: Vec<(&str, String)> = vec![("Authorization", format!("Bearer {token}"))];
    let api = api_headers(enterprise.is_some());
    headers.extend(api.iter().map(|(k, v)| (k.as_str(), v.clone())));
    let Ok(models) = net.get_json(&format!("{base}/models"), &headers).await else {
        return;
    };
    let ids: Vec<String> = models
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| oauth::str_at(m, "/policy/state").is_some_and(|s| s != "enabled"))
        .filter_map(|m| oauth::str_at(m, "/id").map(str::to_owned))
        .collect();
    headers.retain(|(k, _)| *k != "Openai-Intent");
    headers.push(("Openai-Intent", "chat-policy".into()));
    headers.push(("X-Initiator", "user".into()));
    headers.push(("X-Interaction-Type", "chat-policy".into()));
    let body = json!({ "state": "enabled" });
    for id in ids {
        if let Err(e) = net
            .post_json(&format!("{base}/models/{id}/policy"), &headers, &body)
            .await
        {
            tracing::debug!("copilot: enabling {id} failed: {e:#}");
        }
    }
}
