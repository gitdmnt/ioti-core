//! xAI Grok OAuth (SuperGrok / X Premium+): device-code flow against the OIDC-discovered token endpoint.

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use super::oauth::{self, Net};
use super::{LoginUi, OAuthCred};

const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const SCOPES: &str = "openid profile email offline_access grok-cli:access api:access";
const DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
const DEVICE_URL: &str = "https://auth.x.ai/oauth2/device/code";
pub(super) const USERINFO_URL: &str = "https://auth.x.ai/oauth2/userinfo";

fn accept() -> [(&'static str, String); 1] {
    [("Accept", "application/json".to_string())]
}

/// Token endpoint from OIDC discovery, pinned to https `x.ai` hosts since it receives refresh tokens.
async fn token_endpoint(net: &Net) -> Result<String> {
    let doc = net.get_json(DISCOVERY_URL, &accept()).await?;
    let ep = oauth::str_at(&doc, "/token_endpoint")
        .ok_or_else(|| anyhow!("xAI OIDC discovery has no token_endpoint"))?;
    let u = url::Url::parse(ep).map_err(|_| anyhow!("invalid xAI token_endpoint: {ep}"))?;
    let host = u.host_str().unwrap_or("").to_lowercase();
    if u.scheme() != "https" || !(host == "x.ai" || host.ends_with(".x.ai")) {
        bail!("invalid xAI token_endpoint: {ep}");
    }
    Ok(ep.to_string())
}

pub(super) async fn login(net: &Net, ui: &dyn LoginUi) -> Result<OAuthCred> {
    let token_url = token_endpoint(net).await?;
    let device = net
        .post_form(
            DEVICE_URL,
            &accept(),
            &[("client_id", CLIENT_ID), ("scope", SCOPES)],
        )
        .await?;
    let (Some(device_code), Some(user_code)) = (
        oauth::str_at(&device, "/device_code"),
        oauth::str_at(&device, "/user_code"),
    ) else {
        bail!("invalid device code response");
    };
    let verify = oauth::str_at(&device, "/verification_uri_complete")
        .or_else(|| oauth::str_at(&device, "/verification_uri"))
        .ok_or_else(|| anyhow!("device code response has no verification_uri"))?;
    ui.show_device_code(user_code, verify);
    let resp = oauth::poll_device(
        net,
        &token_url,
        &accept(),
        &[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", device_code),
            ("client_id", CLIENT_ID),
        ],
        device.get("interval").and_then(Value::as_u64).unwrap_or(5),
        device
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(900),
    )
    .await?;
    let mut cred = to_cred(&resp, None)?;
    let bearer = [
        ("Authorization", format!("Bearer {}", cred.access)),
        ("Accept", "application/json".into()),
    ];
    if let Ok(info) = net.get_json(USERINFO_URL, &bearer).await {
        cred.email = oauth::str_at(&info, "/email").map(str::to_lowercase);
        cred.account_id = cred
            .account_id
            .or_else(|| oauth::str_at(&info, "/sub").map(str::to_owned));
    }
    Ok(cred)
}

pub(super) async fn refresh(net: &Net, cred: &OAuthCred) -> Result<OAuthCred> {
    let token_url = token_endpoint(net).await?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", cred.refresh.as_str()),
        ("client_id", CLIENT_ID),
    ];
    let resp = net.post_form(&token_url, &accept(), &form).await?;
    to_cred(&resp, Some(cred))
}

fn to_cred(resp: &Value, stored: Option<&OAuthCred>) -> Result<OAuthCred> {
    let access = oauth::str_at(resp, "/access_token")
        .ok_or_else(|| anyhow!("token response has no access_token"))?;
    let refresh = oauth::str_at(resp, "/refresh_token")
        .map(str::to_owned)
        .or_else(|| stored.map(|s| s.refresh.clone()))
        .ok_or_else(|| anyhow!("token response has no refresh_token"))?;
    let sub = oauth::jwt_claims(access).and_then(|c| c.get("sub")?.as_str().map(str::to_owned));
    Ok(OAuthCred {
        access: access.to_string(),
        refresh,
        expires: oauth::expires_from(resp, access, 0),
        account_id: sub.or_else(|| stored?.account_id.clone()),
        email: stored.and_then(|s| s.email.clone()),
        ..Default::default()
    })
}
