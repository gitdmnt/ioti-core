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
use tokio::process::Command;
use tokio::sync::mpsc;

use super::{
    LoginUi, OAuthCred,
    oauth::{self, Net},
};

const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "R09DU1BYLUs1OEZXUjQ4NkxkTEoxbUxCOHNYQzR6NnFEQWY=";

pub(super) async fn login(ui: &dyn LoginUi) -> Result<OAuthCred> {
    let binary = std::env::var_os("PI_AGY_PATH").unwrap_or_else(|| "agy".into());
    login_with(Path::new(&binary), ui).await
}

async fn login_with(binary: &Path, ui: &dyn LoginUi) -> Result<OAuthCred> {
    let dir = tempfile::Builder::new()
        .prefix("ioti-agy-login-")
        .tempdir()?;
    let app_dir = dir.path().join("antigravity-cli");
    let mut child = Command::new(binary)
        .args(["acp", "--login", "--gemini-dir"])
        .arg(dir.path())
        .arg("--app-data-dir")
        .arg(&app_dir)
        .env("SSH_TTY", "ioti-agy-file-auth")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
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
        });
    }
    drop(tx);
    let url = tokio::time::timeout(Duration::from_secs(60), async {
        let mut output = [Vec::new(), Vec::new()];
        while let Some((index, chunk)) = rx.recv().await {
            output[index].extend(chunk);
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
    let credential_path = app_dir.join("antigravity-oauth-token");
    let result = std::fs::read(&credential_path)
        .ok()
        .and_then(|bytes| parse_credentials(&bytes).ok());
    match result {
        Some(cred) => Ok(cred),
        None => {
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
    let access = response["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Invalid token response"))?;
    let mut updated = cred.clone();
    updated.access = access.into();
    if let Some(refresh) = response["refresh_token"].as_str().filter(|s| !s.is_empty()) {
        updated.refresh = refresh.into();
    }
    updated.expires = oauth::expires_from(&response, access, 0);
    Ok(updated)
}
