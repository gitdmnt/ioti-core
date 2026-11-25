//! Shared OAuth plumbing: HTTP, PKCE, loopback callback server, paste-code parsing, device-code polling.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::LoginUi;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// HTTP client for auth and quota calls. Tests redirect real origins to a local mock server.
pub(crate) struct Net {
    pub client: reqwest::Client,
    overrides: Vec<(String, String)>,
}

impl Net {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        Self {
            client,
            overrides: Vec::new(),
        }
    }

    /// `url` with any redirected origin replaced.
    pub fn url(&self, url: &str) -> String {
        for (from, to) in &self.overrides {
            if let Some(rest) = url.strip_prefix(from.as_str()) {
                return format!("{to}{rest}");
            }
        }
        url.to_string()
    }

    #[cfg(test)]
    pub fn redirect(&mut self, from: &str, to: &str) {
        self.overrides.push((from.to_string(), to.to_string()));
    }

    pub async fn get_json(&self, url: &str, headers: &[(&str, String)]) -> Result<Value> {
        let mut req = self.client.get(self.url(url));
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        read_json(req.send().await.with_context(|| format!("GET {url}"))?, url).await
    }

    /// POST returning the status and JSON body (`Null` when unparsable) without failing on HTTP errors.
    pub async fn post_json_status(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &Value,
    ) -> Result<(u16, Value)> {
        let mut req = self.client.post(self.url(url)).json(body);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        let resp = req.send().await.with_context(|| format!("POST {url}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }

    pub async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &Value,
    ) -> Result<Value> {
        let mut req = self.client.post(self.url(url)).json(body);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        read_json(
            req.send().await.with_context(|| format!("POST {url}"))?,
            url,
        )
        .await
    }

    pub async fn post_form(
        &self,
        url: &str,
        headers: &[(&str, String)],
        form: &[(&str, &str)],
    ) -> Result<Value> {
        let mut req = self.client.post(self.url(url)).form(form);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        read_json(
            req.send().await.with_context(|| format!("POST {url}"))?,
            url,
        )
        .await
    }
}

async fn read_json(resp: reqwest::Response, url: &str) -> Result<Value> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "{url} returned {}: {}",
            status.as_u16(),
            truncate(&text, 400)
        );
    }
    serde_json::from_str(&text).with_context(|| format!("{url} returned invalid JSON"))
}

pub fn truncate(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_state() -> String {
    let mut b = [0u8; 16];
    rand::fill(&mut b[..]);
    hex(&b)
}

pub fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    rand::fill(&mut b[..]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

pub fn b64decode(s: &str) -> String {
    String::from_utf8(STANDARD.decode(s).unwrap_or_default()).unwrap_or_default()
}

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

pub fn pkce() -> Pkce {
    let mut b = [0u8; 96];
    rand::fill(&mut b[..]);
    let verifier = URL_SAFE_NO_PAD.encode(b);
    let challenge = pkce_challenge(&verifier);
    Pkce {
        verifier,
        challenge,
    }
}

/// S256 code challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Unverified JWT payload.
pub fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Absolute expiry from a token response: `expires_in` seconds, else the JWT `exp`, else one hour.
pub fn expires_from(body: &Value, access: &str, skew_ms: i64) -> i64 {
    if let Some(secs) = body
        .get("expires_in")
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
    {
        return now_ms() + (secs * 1000.0) as i64 - skew_ms;
    }
    if let Some(exp) = jwt_claims(access).and_then(|c| c.get("exp")?.as_i64()) {
        return exp * 1000 - skew_ms;
    }
    now_ms() + 3_600_000
}

pub fn authorize_url(base: &str, params: &[(&str, &str)]) -> String {
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish();
    format!("{base}?{query}")
}

/// Loopback HTTP server receiving the OAuth redirect.
pub struct Callback {
    listener: TcpListener,
    path: String,
    pub redirect_uri: String,
}

impl Callback {
    /// Binds `host:port`; with `fallback` a busy port falls back to an ephemeral one.
    pub async fn bind(host: &str, port: u16, path: &str, fallback: bool) -> Result<Self> {
        let bind_host = if host == "localhost" {
            "127.0.0.1"
        } else {
            host
        };
        let listener = match TcpListener::bind((bind_host, port)).await {
            Ok(l) => l,
            Err(_) if fallback => TcpListener::bind((bind_host, 0)).await?,
            Err(e) => {
                bail!("OAuth callback port {port} is busy ({e}); quit the app using it and retry")
            }
        };
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            path: path.to_string(),
            redirect_uri: format!("http://{host}:{port}{path}"),
        })
    }

    /// Waits for the redirect and returns the authorization code.
    pub async fn wait(self, state: &str) -> Result<String> {
        loop {
            let (mut sock, _) = self.listener.accept().await?;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let head = String::from_utf8_lossy(&buf);
            let target = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("");
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            if path != self.path {
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let params: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect();
            let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            let result = if let Some(err) = get("error") {
                Err(anyhow!(
                    "authorization failed: {}",
                    get("error_description").unwrap_or(err)
                ))
            } else if !state.is_empty() && get("state").as_deref() != Some(state) {
                Err(anyhow!("OAuth state mismatch; start the login again"))
            } else if let Some(code) = get("code") {
                Ok(code)
            } else {
                Err(anyhow!("OAuth redirect carried no authorization code"))
            };
            let body = match &result {
                Ok(_) => {
                    "<html><body><h2>Login complete</h2><p>You can close this window.</p></body></html>"
                }
                Err(_) => {
                    "<html><body><h2>Login failed</h2><p>Return to the app for details.</p></body></html>"
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            return result;
        }
    }
}

/// Opens `url` and waits for either the loopback redirect or a pasted redirect URL / code.
pub async fn browser_code(
    ui: &dyn LoginUi,
    url: &str,
    callback: Callback,
    state: &str,
) -> Result<String> {
    ui.open_url(url);
    let prompt = "If the browser cannot reach this app, paste the final redirect URL or the authorization code";
    tokio::select! {
        r = callback.wait(state) => r,
        pasted = ui.prompt(prompt) => parse_pasted(&pasted?, state),
        _ = tokio::time::sleep(LOGIN_TIMEOUT) => bail!("timed out waiting for the browser login"),
    }
}

/// Accepts a full redirect URL, `code#state`, or a bare code.
pub fn parse_pasted(input: &str, state: &str) -> Result<String> {
    let s = input.trim();
    if s.is_empty() {
        bail!("no authorization code was entered");
    }
    if let Ok(u) = url::Url::parse(s)
        && u.scheme().starts_with("http")
    {
        let get = |k: &str| {
            u.query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
        };
        if let Some(err) = get("error") {
            bail!("authorization failed: {err}");
        }
        if let Some(st) = get("state")
            && st != state
        {
            bail!("OAuth state mismatch; start the login again");
        }
        return get("code").ok_or_else(|| anyhow!("the pasted URL has no `code` parameter"));
    }
    if let Some((code, st)) = s.split_once('#') {
        if !st.is_empty() && st != state {
            bail!("OAuth state mismatch; start the login again");
        }
        return Ok(code.to_string());
    }
    Ok(s.to_string())
}

/// Polls an RFC 8628 token endpoint until it returns `access_token`.
pub async fn poll_device(
    net: &Net,
    url: &str,
    headers: &[(&str, String)],
    form: &[(&str, &str)],
    interval_secs: u64,
    expires_in_secs: u64,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(expires_in_secs.max(1));
    let mut interval = Duration::from_secs(interval_secs.max(1));
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() >= deadline {
            bail!("device login timed out; start the login again");
        }
        let mut req = net.client.post(net.url(url)).form(form);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        let resp = req.send().await.with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).map_err(|_| {
            anyhow!(
                "{url} returned {}: {}",
                status.as_u16(),
                truncate(&text, 400)
            )
        })?;
        if body.get("access_token").and_then(Value::as_str).is_some() {
            return Ok(body);
        }
        match body.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                interval = match body.get("interval").and_then(Value::as_u64) {
                    Some(s) if s > 0 => Duration::from_secs(s),
                    _ => interval + Duration::from_secs(5),
                }
            }
            Some(err) => {
                let desc = str_at(&body, "/error_description").unwrap_or("");
                bail!("device login failed: {err} {desc}");
            }
            None => bail!(
                "{url} returned {}: {}",
                status.as_u16(),
                truncate(&text, 400)
            ),
        }
    }
}
