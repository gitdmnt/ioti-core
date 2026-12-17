#[cfg(test)]
#[path = "antigravity_cli_tests.rs"]
mod tests;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::{
    LoginUi, OAuthCred,
    oauth::{self, Net},
};

const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "R09DU1BYLUs1OEZXUjQ4NkxkTEoxbUxCOHNYQzR6NnFEQWY=";
const ANTIGRAVITY_VERSION: &str = "2.26.0";

/// `User-Agent` of the native Antigravity build for the host OS, which the quota endpoint requires.
pub(crate) fn user_agent() -> String {
    // The native builds exist only for these targets.
    let (os, arch) = match std::env::consts::OS {
        "macos" => ("darwin", "arm64"),
        "windows" => ("windows", "amd64"),
        _ => ("linux", "amd64"),
    };
    format!(
        "antigravity/hub/{ANTIGRAVITY_VERSION} (aidev_client; os_type={os}; arch={arch}; cl=1005016104)"
    )
}

pub(super) async fn login(ui: &dyn LoginUi) -> Result<OAuthCred> {
    let binary = crate::antigravity_cli_binary::resolve().await?;
    login_with(&binary, ui).await
}

async fn login_with(binary: &Path, ui: &dyn LoginUi) -> Result<OAuthCred> {
    let dir = tempfile::Builder::new()
        .prefix("ioti-agy-login-")
        .tempdir()?;
    let app_dir = dir.path().join("antigravity-cli");
    // agy's default app data dir is `<gemini-dir>/antigravity-cli`, the same
    // directory the runtime host stages tokens in.
    let mut child = crate::antigravity_cli_binary::command(binary)
        .args(["acp", "--login", "--gemini-dir"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            anyhow!("Antigravity CLI could not be started; install agy or set PI_AGY_PATH")
        })?;
    let (tx, mut rx) = mpsc::channel(16);
    let streams: [Box<dyn tokio::io::AsyncRead + Send + Unpin>; 2] = [
        Box::new(child.stdout.take().unwrap()),
        Box::new(child.stderr.take().unwrap()),
    ];
    for (index, mut stream) in streams.into_iter().enumerate() {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut data = [0u8; 4096];
            loop {
                match stream.read(&mut data).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send((index, data[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = tx.send((index, Vec::new())).await;
        });
    }
    drop(tx);
    let url = tokio::time::timeout(Duration::from_secs(60), async {
        let mut output = [Vec::new(), Vec::new()];
        while let Some((index, chunk)) = rx.recv().await {
            if chunk.is_empty() {
                output[index].push(b'\n');
            } else {
                output[index].extend(chunk);
            }
            if output[index].len() > 65536 {
                bail!("Antigravity CLI sign-in output exceeded its limit");
            }
            if let Some(url) = authorization_url(&output[index])? {
                return Ok(url);
            }
        }
        bail!("Antigravity CLI did not produce an authorization URL")
    })
    .await
    .map_err(|_| anyhow!("Antigravity CLI sign-in timed out"))??;
    ui.open_url(&url);
    let input = tokio::time::timeout(
        Duration::from_secs(600),
        ui.prompt("Paste the authorization code or callback URL"),
    )
    .await
    .map_err(|_| anyhow!("Antigravity CLI sign-in timed out"))?
    .map_err(|_| anyhow!("Antigravity CLI sign-in cancelled"))?;
    let code = authorization_code(&input)?;
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(code.as_bytes())
        .await
        .map_err(|_| anyhow!("Antigravity CLI sign-in failed"))?;
    stdin
        .write_all(b"\n")
        .await
        .map_err(|_| anyhow!("Antigravity CLI sign-in failed"))?;
    drop(stdin);
    // Keep draining both pipes while waiting for the process.
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let status = tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .map_err(|_| anyhow!("Antigravity CLI sign-in timed out"))?
        .map_err(|_| anyhow!("Antigravity CLI sign-in failed"))?;
    drain.abort();
    if !status.success() {
        bail!("Antigravity CLI sign-in failed");
    }
    let Ok(bytes) = std::fs::read(app_dir.join("antigravity-oauth-token")) else {
        bail!("Antigravity CLI did not write its isolated credential file; sign in again");
    };
    match parse_credentials(&bytes) {
        Ok(cred) => Ok(cred),
        Err(_) => {
            let retained = dir.keep();
            bail!(
                "Antigravity CLI credential export failed; private login state retained at {}",
                retained.display()
            )
        }
    }
}

fn authorization_url(output: &[u8]) -> Result<Option<String>> {
    let output = String::from_utf8_lossy(output);
    let Some(start) = output.find("https://accounts.google.com/") else {
        return Ok(None);
    };
    let tail = &output[start..];
    let Some(end) = tail.find(|c: char| c.is_whitespace() || c == '\u{1b}') else {
        return Ok(None);
    };
    let url = url::Url::parse(&tail[..end])
        .map_err(|_| anyhow!("Antigravity CLI returned an invalid authorization URL"))?;
    if !url
        .query_pairs()
        .any(|(key, value)| key == "client_id" && value == CLIENT_ID)
    {
        bail!("Antigravity CLI returned an unexpected OAuth client");
    }
    Ok(Some(url.into()))
}

fn authorization_code(input: &str) -> Result<String> {
    let input = input.trim();
    let code = if input.starts_with("http://") || input.starts_with("https://") {
        url::Url::parse(input)
            .ok()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(key, _)| key == "code")
                    .map(|(_, value)| value.into_owned())
            })
            .unwrap_or_default()
    } else {
        input.to_owned()
    };
    if code.is_empty() || code.contains(['\r', '\n']) {
        bail!("Invalid authorization code");
    }
    Ok(code)
}

fn parse_credentials(bytes: &[u8]) -> Result<OAuthCred> {
    let value: Value = serde_json::from_slice(bytes)?;
    if value["auth_method"] != "consumer" {
        bail!("Antigravity CLI requires a consumer login");
    }
    let token = &value["token"];
    let access = token["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing access token"))?;
    let refresh = token["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "__remote__")
        .ok_or_else(|| anyhow!("Missing refresh token"))?;
    let expiry = token["expiry"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing expiry"))?;
    let expires =
        time::OffsetDateTime::parse(expiry, &time::format_description::well_known::Rfc3339)?
            .unix_timestamp_nanos()
            / 1_000_000;
    let claims: Option<Value> = value["id_token"]
        .as_str()
        .and_then(|s| s.split('.').nth(1))
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
        .and_then(|v| serde_json::from_slice(&v).ok());
    let email = claims
        .as_ref()
        .and_then(|v| v["email"].as_str())
        .or_else(|| value["id_token_email"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let account_id = claims
        .as_ref()
        .and_then(|v| v["sub"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if expires <= 0 || (email.is_none() && account_id.is_none()) {
        bail!("Invalid account identity or expiry");
    }
    Ok(OAuthCred {
        access: access.into(),
        refresh: refresh.into(),
        expires: i64::try_from(expires)?,
        email,
        account_id,
        ..Default::default()
    })
}

pub(super) async fn refresh(net: &Net, cred: &OAuthCred) -> Result<OAuthCred> {
    if cred.refresh.is_empty() || cred.refresh == "__remote__" {
        bail!("Antigravity CLI credentials cannot be refreshed");
    }
    let secret = oauth::b64decode(CLIENT_SECRET);
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", CLIENT_ID),
        ("client_secret", secret.as_str()),
        ("refresh_token", cred.refresh.as_str()),
    ];
    let response = net
        .post_form("https://oauth2.googleapis.com/token", &[], &form)
        .await
        .map_err(|_| anyhow!("Antigravity CLI token refresh failed"))?;
    refreshed(&response, cred)
}

fn refreshed(response: &Value, cred: &OAuthCred) -> Result<OAuthCred> {
    let access = response["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Invalid token response"))?;
    let seconds = response["expires_in"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= 365 * 24 * 60 * 60)
        .ok_or_else(|| anyhow!("Invalid token response"))?;
    let refresh = match response.get("refresh_token") {
        None => cred.refresh.as_str(),
        Some(value) => value
            .as_str()
            .filter(|s| !s.is_empty() && *s != "__remote__")
            .ok_or_else(|| anyhow!("Invalid token response"))?,
    };
    let claims: Option<Value> = response["id_token"]
        .as_str()
        .and_then(|s| s.split('.').nth(1))
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
        .and_then(|v| serde_json::from_slice(&v).ok());
    let account_id = claims
        .as_ref()
        .and_then(|v| v["sub"].as_str())
        .filter(|s| !s.is_empty());
    if cred
        .account_id
        .as_deref()
        .zip(account_id)
        .is_some_and(|(old, new)| old != new)
    {
        bail!("Antigravity CLI credential refresh changed account identity");
    }
    let mut updated = cred.clone();
    updated.access = access.into();
    updated.refresh = refresh.into();
    updated.expires = oauth::now_ms() + (seconds * 1000 - (seconds * 100).min(300_000)) as i64;
    if let Some(id) = account_id {
        updated.account_id = Some(id.into());
    }
    if let Some(email) = claims
        .as_ref()
        .and_then(|v| v["email"].as_str())
        .filter(|s| !s.is_empty())
    {
        updated.email = Some(email.into());
    }
    Ok(updated)
}
