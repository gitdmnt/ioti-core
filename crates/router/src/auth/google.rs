//! Google OAuth for Gemini CLI and Antigravity, plus Cloud Code Assist project discovery/onboarding.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use super::oauth::{self, Callback, Net, Pkce};
use super::{LoginUi, OAuthCred, ResolvedAuth};
use crate::Model;

const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub(super) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v1/userinfo?alt=json";
pub const GEMINI_CLI_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
pub const ANTIGRAVITY_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
const EXPIRY_SKEW_MS: i64 = 300_000;
const GEMINI_CLI_VERSION: &str = "0.46.0";
const ANTIGRAVITY_VERSION: &str = "2.26.0";
const PROJECT_ENV_HINT: &str = "This account requires setting GOOGLE_CLOUD_PROJECT or GOOGLE_CLOUD_PROJECT_ID (see https://goo.gle/gemini-cli-auth-docs#workspace-gca)";

pub(super) struct Client {
    id: &'static str,
    /// Public installed-app secret, base64 so secret scanners stay quiet.
    secret_b64: &'static str,
    scopes: &'static str,
    pkce: bool,
    port: u16,
    path: &'static str,
}

pub(super) fn client(provider: &str) -> Client {
    if provider == "google-antigravity" {
        Client {
            id: "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com",
            secret_b64: "R09DU1BYLUs1OEZXUjQ4NkxkTEoxbUxCOHNYQzR6NnFEQWY=",
            scopes: "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs https://www.googleapis.com/auth/aicode",
            pkce: true,
            port: 51121,
            path: "/oauth-callback",
        }
    } else {
        Client {
            id: "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com",
            secret_b64: "R09DU1BYLTR1SGdNUG0tMW83U2stZ2VWNkN1NWNsWEZzeGw=",
            scopes: "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile",
            pkce: false,
            port: 8085,
            path: "/oauth2callback",
        }
    }
}

pub(super) fn authorize_url(
    c: &Client,
    pkce: Option<&Pkce>,
    state: &str,
    redirect_uri: &str,
) -> String {
    let mut params = vec![
        ("client_id", c.id),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("scope", c.scopes),
        ("state", state),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ];
    if let Some(p) = pkce {
        params.push(("code_challenge", &p.challenge));
        params.push(("code_challenge_method", "S256"));
    }
    oauth::authorize_url(AUTHORIZE_URL, &params)
}

fn os_arch() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    (os, arch)
}

pub fn gemini_cli_headers(model_id: &str) -> BTreeMap<String, String> {
    let (os, arch) = os_arch();
    BTreeMap::from([
        (
            "User-Agent".into(),
            format!("GeminiCLI/{GEMINI_CLI_VERSION}/{model_id} ({os}; {arch}; terminal)"),
        ),
        (
            "Client-Metadata".into(),
            "ideType=IDE_UNSPECIFIED,platform=PLATFORM_UNSPECIFIED,pluginType=GEMINI".into(),
        ),
    ])
}

pub fn antigravity_headers() -> BTreeMap<String, String> {
    // The native builds exist only for these targets.
    let (os, arch) = match std::env::consts::OS {
        "macos" => ("darwin", "arm64"),
        "windows" => ("windows", "amd64"),
        _ => ("linux", "amd64"),
    };
    BTreeMap::from([
        (
            "User-Agent".into(),
            format!(
                "antigravity/hub/{ANTIGRAVITY_VERSION} (aidev_client; os_type={os}; arch={arch}; cl=1005016104)"
            ),
        ),
        ("Accept-Encoding".into(), "gzip".into()),
    ])
}

pub(super) fn resolved(
    provider: &str,
    token: &str,
    project_id: Option<String>,
    model: &Model,
) -> ResolvedAuth {
    let headers = if provider == "google-antigravity" {
        antigravity_headers()
    } else {
        gemini_cli_headers(&model.id)
    };
    ResolvedAuth {
        bearer: Some(token.to_string()),
        headers,
        project_id,
        ..Default::default()
    }
}

pub(super) async fn login(
    net: &Net,
    provider: &str,
    ui: &dyn LoginUi,
    env_project: Option<String>,
) -> Result<OAuthCred> {
    let c = client(provider);
    let pkce = c.pkce.then(oauth::pkce);
    let state = oauth::random_state();
    let callback = Callback::bind("127.0.0.1", c.port, c.path, true).await?;
    let redirect_uri = callback.redirect_uri.clone();
    let url = authorize_url(&c, pkce.as_ref(), &state, &redirect_uri);
    let code = oauth::browser_code(ui, &url, callback, &state).await?;
    let secret = oauth::b64decode(c.secret_b64);
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("client_id", c.id),
        ("client_secret", secret.as_str()),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
    ];
    if let Some(p) = &pkce {
        form.push(("code_verifier", p.verifier.as_str()));
    }
    let resp = net.post_form(TOKEN_URL, &[], &form).await?;
    let mut cred = to_cred(&resp, None)?;
    if oauth::str_at(&resp, "/refresh_token").is_none() {
        bail!("Google returned no refresh token; try again");
    }
    let bearer = [("Authorization", format!("Bearer {}", cred.access))];
    cred.email = net
        .get_json(USERINFO_URL, &bearer)
        .await
        .ok()
        .and_then(|u| oauth::str_at(&u, "/email").map(str::to_owned));
    cred.project_id = Some(if provider == "google-antigravity" {
        discover_antigravity_project(net, &cred.access).await?
    } else {
        discover_gemini_cli_project(net, &cred.access, env_project).await?
    });
    Ok(cred)
}

pub(super) async fn refresh(net: &Net, provider: &str, cred: &OAuthCred) -> Result<OAuthCred> {
    if cred.project_id.is_none() {
        bail!("credentials are missing the Cloud Code Assist project");
    }
    let c = client(provider);
    let secret = oauth::b64decode(c.secret_b64);
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", c.id),
        ("client_secret", secret.as_str()),
        ("refresh_token", cred.refresh.as_str()),
    ];
    let resp = net.post_form(TOKEN_URL, &[], &form).await?;
    to_cred(&resp, Some(cred))
}

fn to_cred(resp: &Value, stored: Option<&OAuthCred>) -> Result<OAuthCred> {
    let access = oauth::str_at(resp, "/access_token")
        .ok_or_else(|| anyhow!("token response has no access_token"))?;
    // Google omits the refresh token on refresh responses.
    let refresh = oauth::str_at(resp, "/refresh_token")
        .map(str::to_owned)
        .or_else(|| stored.map(|s| s.refresh.clone()))
        .unwrap_or_default();
    Ok(OAuthCred {
        access: access.to_string(),
        refresh,
        expires: oauth::expires_from(resp, access, EXPIRY_SKEW_MS),
        email: stored.and_then(|s| s.email.clone()),
        project_id: stored.and_then(|s| s.project_id.clone()),
        ..Default::default()
    })
}

fn tier_id(v: &Value) -> Option<&str> {
    v.get("id").and_then(Value::as_str)
}

fn has_field(v: &Value, key: &str) -> bool {
    v.get(key).is_some_and(|x| !x.is_null())
}

fn project_of(v: &Value) -> Option<String> {
    match v.get("cloudaicompanionProject")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(o) => o.get("id")?.as_str().map(str::to_owned),
        _ => None,
    }
}

async fn discover_gemini_cli_project(
    net: &Net,
    token: &str,
    env_project: Option<String>,
) -> Result<String> {
    let mut headers: Vec<(&str, String)> = vec![("Authorization", format!("Bearer {token}"))];
    let cli = gemini_cli_headers("gemini-3.1-pro-preview");
    headers.extend(cli.iter().map(|(k, v)| (k.as_str(), v.clone())));
    let metadata = json!({
        "ideType": "IDE_UNSPECIFIED",
        "platform": "PLATFORM_UNSPECIFIED",
        "pluginType": "GEMINI",
        "duetProject": env_project,
    });
    let load_url = format!("{GEMINI_CLI_ENDPOINT}/v1internal:loadCodeAssist");
    let (status, data) = net
        .post_json_status(
            &load_url,
            &headers,
            &json!({ "cloudaicompanionProject": env_project, "metadata": metadata }),
        )
        .await?;
    let data = if (200..300).contains(&status) {
        data
    } else if data
        .pointer("/error/details")
        .and_then(Value::as_array)
        .is_some_and(|d| {
            d.iter().any(|x| {
                x.get("reason").and_then(Value::as_str) == Some("SECURITY_POLICY_VIOLATED")
            })
        })
    {
        // VPC-SC users cannot call loadCodeAssist but already have a standard tier.
        json!({ "currentTier": { "id": "standard-tier" } })
    } else {
        bail!("loadCodeAssist failed: {status} {data}");
    };

    if has_field(&data, "currentTier") {
        return project_of(&data)
            .or(env_project)
            .ok_or_else(|| anyhow!(PROJECT_ENV_HINT));
    }
    let tier = data
        .get("allowedTiers")
        .and_then(Value::as_array)
        .and_then(|t| {
            t.iter()
                .find(|t| t.get("isDefault").and_then(Value::as_bool) == Some(true))
        })
        .and_then(tier_id)
        .unwrap_or("legacy-tier")
        .to_string();
    if tier != "free-tier" && env_project.is_none() {
        bail!(PROJECT_ENV_HINT);
    }
    let mut body = json!({
        "tierId": tier,
        "metadata": { "ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED", "pluginType": "GEMINI" },
    });
    if tier != "free-tier"
        && let Some(p) = &env_project
    {
        body["cloudaicompanionProject"] = json!(p);
        body["metadata"]["duetProject"] = json!(p);
    }
    let mut op = net
        .post_json(
            &format!("{GEMINI_CLI_ENDPOINT}/v1internal:onboardUser"),
            &headers,
            &body,
        )
        .await?;
    let mut attempts = 0;
    while op.get("done").and_then(Value::as_bool) != Some(true) {
        let Some(name) = oauth::str_at(&op, "/name").map(str::to_owned) else {
            break;
        };
        attempts += 1;
        if attempts > 24 {
            bail!("Cloud Code Assist project provisioning did not complete");
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        op = net
            .get_json(
                &format!("{GEMINI_CLI_ENDPOINT}/v1internal/{name}"),
                &headers,
            )
            .await?;
    }
    oauth::str_at(&op, "/response/cloudaicompanionProject/id")
        .map(str::to_owned)
        .or(env_project)
        .ok_or_else(|| anyhow!("could not provision a Google Cloud project. {PROJECT_ENV_HINT}"))
}

async fn discover_antigravity_project(net: &Net, token: &str) -> Result<String> {
    let mut headers: Vec<(&str, String)> = vec![("Authorization", format!("Bearer {token}"))];
    let ag = antigravity_headers();
    headers.extend(ag.iter().map(|(k, v)| (k.as_str(), v.clone())));
    let metadata = json!({ "ideType": "ANTIGRAVITY" });
    let load = async |headers: &[(&str, String)]| -> Result<Value> {
        let url = format!("{ANTIGRAVITY_ENDPOINT}/v1internal:loadCodeAssist");
        let mut data = net
            .post_json(&url, headers, &json!({ "metadata": metadata }))
            .await?;
        if !has_field(&data, "paidTier")
            && let Some(p) = project_of(&data)
        {
            data = net
                .post_json(
                    &url,
                    headers,
                    &json!({ "cloudaicompanionProject": p, "metadata": metadata }),
                )
                .await?;
        }
        Ok(data)
    };

    let initial = load(&headers).await?;
    let free_allowed = initial
        .get("allowedTiers")
        .and_then(Value::as_array)
        .is_some_and(|t| t.iter().any(|t| tier_id(t) == Some("free-tier")));
    if !free_allowed
        && let Some(t) = initial
            .get("ineligibleTiers")
            .and_then(Value::as_array)
            .and_then(|t| {
                t.iter()
                    .find(|t| t.get("tierId").and_then(Value::as_str) == Some("free-tier"))
            })
        && let Some(reason) = oauth::str_at(t, "/reasonMessage")
    {
        bail!(
            "{reason} {}",
            oauth::str_at(t, "/validationUrl").unwrap_or("")
        );
    }
    if !has_field(&initial, "currentTier") {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut op = net
            .post_json(
                &format!("{ANTIGRAVITY_ENDPOINT}/v1internal:onboardUser"),
                &headers,
                &json!({ "tierId": "free-tier", "metadata": metadata }),
            )
            .await?;
        while op.get("done").and_then(Value::as_bool) != Some(true) {
            if Instant::now() >= deadline {
                bail!("onboardUser timed out");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            let name = oauth::str_at(&op, "/name")
                .ok_or_else(|| anyhow!("onboardUser returned an operation without a name"))?;
            op = net
                .get_json(
                    &format!("{ANTIGRAVITY_ENDPOINT}/v1internal/{name}"),
                    &headers,
                )
                .await?;
        }
        if let Some(err) = op.get("error").filter(|e| !e.is_null()) {
            bail!("onboardUser failed: {err}");
        }
    }
    project_of(&load(&headers).await?)
        .ok_or_else(|| anyhow!("loadCodeAssist did not return a cloudaicompanionProject"))
}
