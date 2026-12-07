//! OWNER: Core. The MCP client.

use anyhow::{Context, bail, ensure};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Mutex, oneshot};

const VERSION: &str = "2025-06-18";
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum Server {
    Http {
        url: String,
        token: Option<String>,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
}

/// The access token of a signed-in HTTP server, fetched for each request (`None` = not signed in).
pub type TokenSource = Arc<
    dyn Fn() -> futures::future::BoxFuture<'static, anyhow::Result<Option<String>>> + Send + Sync,
>;

/// An HTTP server answered 401: its token was rejected or it needs a sign-in. Nothing was run.
#[derive(Debug)]
pub struct SignInRequired {
    /// The server is set up for sign-in (`Client::signed_in`), so signing in again fixes it.
    pub sign_in: bool,
}

impl std::fmt::Display for SignInRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.sign_in {
            f.write_str(
                "the MCP server needs a sign-in (HTTP 401): sign in to it again in Settings",
            )
        } else {
            f.write_str("the MCP server rejected the request as unauthorized (HTTP 401): check its token in Settings")
        }
    }
}

impl std::error::Error for SignInRequired {}

pub struct Client {
    server: Server,
    /// Replaces the static token of `Server::Http`.
    signin: Option<TokenSource>,
    http: reqwest::Client,
    initialized: Mutex<bool>,
    transport: Mutex<Transport>,
    pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_id: AtomicU64,
    changes: Arc<AtomicU64>,
    expired: AtomicBool,
    notification_live: Arc<AtomicBool>,
}

#[derive(Default)]
struct Transport {
    process: Option<Process>,
    session: Option<String>,
    version: Option<String>,
    receiver: Option<tokio::task::JoinHandle<()>>,
}
struct Process {
    _child: Child,
    input: Arc<Mutex<ChildStdin>>,
}
impl Drop for Transport {
    fn drop(&mut self) {
        if let Some(task) = self.receiver.take() {
            task.abort();
        }
    }
}

impl Client {
    pub fn new(server: Server) -> anyhow::Result<Arc<Self>> {
        Self::build(server, None)
    }

    /// An HTTP client whose bearer token comes from `source` at each request.
    pub fn signed_in(server: Server, source: TokenSource) -> anyhow::Result<Arc<Self>> {
        Self::build(server, Some(source))
    }

    fn build(server: Server, signin: Option<TokenSource>) -> anyhow::Result<Arc<Self>> {
        if let Server::Http { url, .. } = &server {
            let parsed = url::Url::parse(url)?;
            ensure!(
                matches!(parsed.scheme(), "http" | "https"),
                "MCP URL must use HTTP or HTTPS"
            );
            ensure!(
                parsed.username().is_empty() && parsed.password().is_none(),
                "credentials are not allowed in MCP URLs"
            );
        }
        Ok(Arc::new(Self {
            server,
            signin,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            initialized: Mutex::new(false),
            transport: Mutex::new(Transport::default()),
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
            changes: Arc::new(AtomicU64::new(0)),
            expired: AtomicBool::new(false),
            notification_live: Arc::new(AtomicBool::new(false)),
        }))
    }
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }
    pub(crate) fn invalidate_tools(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }

    pub fn notifications_reliable(&self) -> bool {
        self.notification_live.load(Ordering::Acquire)
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        let mut initialized = self.initialized.lock().await;
        {
            let mut transport = self.transport.lock().await;
            let dead = matches!(self.server, Server::Stdio { .. })
                && transport
                    .receiver
                    .as_ref()
                    .is_some_and(|task| task.is_finished());
            if *initialized && !dead && !self.expired.load(Ordering::Acquire) {
                return Ok(());
            }
            *initialized = false;
            self.expired.store(false, Ordering::Release);
            self.notification_live.store(false, Ordering::Release);
            *transport = Transport::default();
        }
        let result = self.request("initialize", json!({"protocolVersion": VERSION, "capabilities": {}, "clientInfo": {"name":"ioti", "version":env!("CARGO_PKG_VERSION")}})).await?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .context("MCP initialize missing protocolVersion")?;
        ensure!(
            matches!(version, "2025-06-18" | "2025-03-26" | "2024-11-05"),
            "unsupported MCP protocol version {version}"
        );
        self.transport.lock().await.version = Some(version.to_owned());
        self.send(
            json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
            None,
        )
        .await?;
        let list_changed = result
            .pointer("/capabilities/tools/listChanged")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if matches!(self.server, Server::Stdio { .. }) && list_changed {
            self.notification_live.store(true, Ordering::Release);
        }
        if version != "2024-11-05"
            && let Server::Http { url, token } = &self.server
        {
            let mut t = self.transport.lock().await;
            let task = tokio::spawn(http_notifications(
                self.http.clone(),
                url.clone(),
                token.clone(),
                self.signin.clone(),
                t.session.clone(),
                version.to_owned(),
                self.changes.clone(),
                self.notification_live.clone(),
                list_changed,
            ));
            t.receiver = Some(task);
        }
        *initialized = true;
        Ok(())
    }
    pub async fn list_tools(&self) -> anyhow::Result<Vec<Value>> {
        tokio::time::timeout(TIMEOUT, async {
            self.initialize().await?;
            let mut all = Vec::new();
            let mut cursor: Option<String> = None;
            let mut cursors = std::collections::HashSet::new();
            loop {
                let result = self
                    .request(
                        "tools/list",
                        cursor
                            .as_ref()
                            .map(|c| json!({"cursor":c}))
                            .unwrap_or_else(|| json!({})),
                    )
                    .await?;
                all.extend(
                    result
                        .get("tools")
                        .and_then(Value::as_array)
                        .context("MCP tools/list missing tools")?
                        .iter()
                        .cloned(),
                );
                ensure!(all.len() <= 4096, "too many MCP tools");
                let next = result
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if next.is_none() {
                    break;
                }
                ensure!(
                    cursors.insert(next.clone()),
                    "MCP pagination cursor repeated"
                );
                ensure!(cursors.len() <= 4096, "too many MCP tool pages");
                cursor = next;
            }
            Ok(all)
        })
        .await
        .context("MCP tools/list timed out")?
    }
    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        let result = tokio::time::timeout(TIMEOUT, async {
            self.initialize().await?;
            self.request("tools/call", json!({"name":name, "arguments":arguments}))
                .await
        })
        .await
        .context("MCP tools/call timed out; its outcome is unknown")?;
        if result.is_err()
            || result
                .as_ref()
                .ok()
                .and_then(|v| v.get("isError"))
                .and_then(Value::as_bool)
                == Some(true)
        {
            self.changes.fetch_add(1, Ordering::AcqRel);
        }
        result
    }
    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        ensure!(id != u64::MAX, "MCP request id exhausted");
        let response = self
            .send(
                json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}),
                Some(id),
            )
            .await?
            .context("MCP server returned no response")?;
        ensure!(
            response.get("jsonrpc").and_then(Value::as_str) == Some("2.0"),
            "invalid MCP JSON-RPC version"
        );
        ensure!(
            response.get("id").and_then(Value::as_u64) == Some(id),
            "MCP response id mismatch"
        );
        if let Some(error) = response.get("error") {
            bail!("MCP error: {error}");
        }
        response
            .get("result")
            .cloned()
            .context("MCP response missing result")
    }
    async fn send(&self, message: Value, id: Option<u64>) -> anyhow::Result<Option<Value>> {
        match &self.server {
            Server::Http { url, token } => {
                let token = bearer(token, &self.signin).await?;
                let (session, version) = {
                    let t = self.transport.lock().await;
                    (t.session.clone(), t.version.clone())
                };
                let mut request = self
                    .http
                    .post(url)
                    .header("accept", "application/json, text/event-stream")
                    .json(&message);
                if let Some(token) = &token {
                    request = request.bearer_auth(token);
                }
                if let Some(session) = &session {
                    request = request.header("mcp-session-id", session);
                }
                if let Some(version) = &version {
                    request = request.header("mcp-protocol-version", version);
                }
                let response = request.send().await?;
                if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                    return Err(SignInRequired {
                        sign_in: self.signin.is_some(),
                    }
                    .into());
                }
                if response.status() == reqwest::StatusCode::NOT_FOUND
                    && self.transport.lock().await.session.is_some()
                {
                    self.expired.store(true, Ordering::Release);
                    self.changes.fetch_add(1, Ordering::AcqRel);
                }
                let response = response.error_for_status()?;
                if let Some(session) = response.headers().get("mcp-session-id") {
                    self.transport.lock().await.session = Some(session.to_str()?.to_owned());
                }
                if id.is_none() {
                    return Ok(None);
                }
                let sse = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .is_some_and(|s| s.starts_with("text/event-stream"));
                let mut stream = response.bytes_stream();
                let mut body = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk?;
                    ensure!(
                        body.len() + chunk.len() <= MAX_MESSAGE,
                        "MCP response too large"
                    );
                    body.extend_from_slice(&chunk);
                    if sse {
                        while let Some((end, separator)) = event_end(&body) {
                            if let Some(value) = event_value(&body[..end])? {
                                if value.get("method").is_none()
                                    && value.get("id").and_then(Value::as_u64) == id
                                {
                                    return Ok(Some(value));
                                }
                                handle_notification(&value, &self.changes);
                                reply_to_http_request(
                                    &self.http,
                                    url,
                                    token.as_deref(),
                                    session.as_deref(),
                                    version.as_deref(),
                                    &value,
                                );
                            }
                            body.drain(..end + separator);
                        }
                    }
                }
                if sse {
                    bail!("MCP event stream has no matching response");
                }
                Ok(Some(serde_json::from_slice(&body)?))
            }
            Server::Stdio { command, args, env } => {
                let input = {
                    let mut t = self.transport.lock().await;
                    if t.process.is_none() {
                        let start = |program: &std::ffi::OsStr| {
                            ioti_platform::process::async_command(program)
                                .args(args)
                                .envs(env)
                                .stdin(Stdio::piped())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null())
                                .kill_on_drop(true)
                                .spawn()
                        };
                        // Windows starts only an `.exe` by its bare name, and many servers are scripts there
                        // (`npx` is `npx.cmd`): a command the system does not find is looked up once more, with
                        // the extensions it can run.
                        let mut child = match start(command.as_ref()) {
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                match ioti_platform::process::find(command) {
                                    Some(path) => start(path.as_os_str()),
                                    None => Err(e),
                                }
                            }
                            started => started,
                        }
                        .context("starting MCP server")?;
                        let input =
                            Arc::new(Mutex::new(child.stdin.take().context("MCP stdin missing")?));
                        let output = child.stdout.take().context("MCP stdout missing")?;
                        t.receiver = Some(tokio::spawn(stdio_receiver(
                            output,
                            input.clone(),
                            self.pending.clone(),
                            self.changes.clone(),
                            self.notification_live.clone(),
                        )));
                        t.process = Some(Process {
                            _child: child,
                            input,
                        });
                    }
                    t.process.as_ref().unwrap().input.clone()
                };
                let _guard = id.map(|id| PendingGuard {
                    pending: self.pending.clone(),
                    id,
                });
                let rx = if let Some(id) = id {
                    let (tx, rx) = oneshot::channel();
                    self.pending.lock().unwrap().insert(id, tx);
                    Some(rx)
                } else {
                    None
                };
                let mut bytes = serde_json::to_vec(&message)?;
                bytes.push(b'\n');
                let sent = async {
                    let mut input = input.lock().await;
                    input.write_all(&bytes).await?;
                    input.flush().await
                }
                .await;
                if let Err(e) = sent {
                    if let Some(id) = id {
                        self.pending.lock().unwrap().remove(&id);
                    }
                    return Err(e.into());
                }
                match rx {
                    Some(rx) => Ok(Some(rx.await.context("MCP server exited")?)),
                    None => Ok(None),
                }
            }
        }
    }
}

struct PendingGuard {
    pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    id: u64,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

/// The bearer token of a request: from the sign-in when there is one, else the static token.
async fn bearer(
    token: &Option<String>,
    signin: &Option<TokenSource>,
) -> anyhow::Result<Option<String>> {
    match signin {
        Some(source) => source().await,
        None => Ok(token.clone()),
    }
}

fn handle_notification(value: &Value, changes: &AtomicU64) {
    if value.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed") {
        changes.fetch_add(1, Ordering::AcqRel);
    }
}
async fn stdio_receiver(
    output: tokio::process::ChildStdout,
    input: Arc<Mutex<ChildStdin>>,
    pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    changes: Arc<AtomicU64>,
    notification_live: Arc<AtomicBool>,
) {
    let mut output = BufReader::new(output);
    loop {
        let mut line = Vec::new();
        let n = match (&mut output)
            .take((MAX_MESSAGE + 1) as u64)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(n) if n > 0 && n <= MAX_MESSAGE => n,
            _ => break,
        };
        let _ = n;
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            break;
        };
        if value.get("method").is_some() {
            handle_notification(&value, &changes);
            if let Some(id) = value.get("id") {
                let mut bytes = serde_json::to_vec(&json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}})).unwrap();
                bytes.push(b'\n');
                let mut input = input.lock().await;
                if input.write_all(&bytes).await.is_err() || input.flush().await.is_err() {
                    break;
                }
            }
        } else if let Some(id) = value.get("id").and_then(Value::as_u64)
            && let Some(tx) = pending.lock().unwrap().remove(&id)
        {
            let _ = tx.send(value);
        }
    }
    notification_live.store(false, Ordering::Release);
    changes.fetch_add(1, Ordering::AcqRel);
    pending.lock().unwrap().clear();
}
fn event_value(event: &[u8]) -> anyhow::Result<Option<Value>> {
    let event = std::str::from_utf8(event)?;
    let data = event
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|l| l.strip_prefix(' ').unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::from_str(&data)?))
    }
}
fn reply_to_http_request(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    session: Option<&str>,
    version: Option<&str>,
    value: &Value,
) {
    if value.get("method").is_none() {
        return;
    }
    let Some(id) = value.get("id") else {
        return;
    };
    let mut reply = http.post(url).json(
        &json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}}),
    );
    if let Some(version) = version {
        reply = reply.header("mcp-protocol-version", version);
    }
    if let Some(token) = token {
        reply = reply.bearer_auth(token);
    }
    if let Some(session) = session {
        reply = reply.header("mcp-session-id", session);
    }
    tokio::spawn(async move {
        let _ = tokio::time::timeout(TIMEOUT, reply.send()).await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn http_notifications(
    http: reqwest::Client,
    url: String,
    static_token: Option<String>,
    signin: Option<TokenSource>,
    session: Option<String>,
    version: String,
    changes: Arc<AtomicU64>,
    notification_live: Arc<AtomicBool>,
    list_changed: bool,
) {
    loop {
        let token = bearer(&static_token, &signin).await.ok().flatten();
        let mut request = http
            .get(&url)
            .header("accept", "text/event-stream")
            .header("mcp-protocol-version", &version);
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        if let Some(session) = &session {
            request = request.header("mcp-session-id", session);
        }
        match request.send().await {
            Ok(response) if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED => return,
            Ok(response)
                if response.status().is_success()
                    && response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|h| h.to_str().ok())
                        .is_some_and(|s| s.starts_with("text/event-stream")) =>
            {
                notification_live.store(list_changed, Ordering::Release);
                let mut stream = response.bytes_stream();
                let mut body = Vec::new();
                while let Some(Ok(chunk)) = stream.next().await {
                    if body.len() + chunk.len() > MAX_MESSAGE {
                        break;
                    }
                    body.extend_from_slice(&chunk);
                    while let Some((end, separator)) = event_end(&body) {
                        if let Ok(Some(value)) = event_value(&body[..end]) {
                            handle_notification(&value, &changes);
                            reply_to_http_request(
                                &http,
                                &url,
                                token.as_deref(),
                                session.as_deref(),
                                Some(&version),
                                &value,
                            );
                        }
                        body.drain(..end + separator);
                    }
                }
            }
            _ => {}
        }
        notification_live.store(false, Ordering::Release);
        changes.fetch_add(1, Ordering::AcqRel);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

struct RemoteTool {
    client: Arc<Client>,
    remote_name: String,
    definition: ioti_router::ToolDef,
}

pub async fn tools(
    client: Arc<Client>,
    namespace: &str,
) -> anyhow::Result<Vec<Arc<dyn crate::agent::Tool>>> {
    fn valid_name(s: &str) -> bool {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    }
    ensure!(valid_name(namespace), "invalid MCP namespace");
    let mut names = std::collections::HashSet::new();
    let mut tools: Vec<Arc<dyn crate::agent::Tool>> = Vec::new();
    for item in client.list_tools().await? {
        let validated = (|| -> anyhow::Result<(String, ioti_router::ToolDef)> {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .context("MCP tool has no name")?;
            ensure!(valid_name(name), "invalid MCP tool name");
            let qualified = format!("{namespace}__{name}");
            ensure!(qualified.len() <= 64, "MCP tool name too long");
            let parameters = item
                .get("inputSchema")
                .filter(|v| v.is_object())
                .context("MCP tool has no input schema")?
                .clone();
            ensure!(
                parameters.get("type").and_then(Value::as_str) == Some("object"),
                "MCP input schema must have object type"
            );
            ensure!(
                item.get("description").is_none_or(Value::is_string),
                "invalid MCP tool description"
            );
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            ensure!(description.len() <= 16384, "MCP tool description too long");
            ensure!(names.insert(qualified.clone()), "duplicate MCP tool name");
            Ok((
                name.to_owned(),
                ioti_router::ToolDef {
                    name: qualified,
                    description: description.to_owned(),
                    parameters,
                },
            ))
        })();
        match validated {
            Ok((remote_name, definition)) => tools.push(Arc::new(RemoteTool {
                client: client.clone(),
                remote_name,
                definition,
            })),
            Err(e) => {
                tracing::warn!(server = namespace, name = ?item.get("name"), "invalid_tool: {e:#}")
            }
        }
    }
    Ok(tools)
}

impl crate::agent::Tool for RemoteTool {
    fn def(&self) -> ioti_router::ToolDef {
        self.definition.clone()
    }

    fn call<'a>(
        &'a self,
        args: Value,
        cx: &'a crate::agent::ToolCx,
    ) -> futures::future::BoxFuture<'a, crate::agent::ToolOutput> {
        Box::pin(async move {
            let result = tokio::select! {
                _ = cx.cancel.cancelled() => return crate::agent::ToolOutput::error("MCP call cancelled; its outcome may be unknown"),
                result = self.client.call_tool(&self.remote_name, args) => result,
            };
            match result {
                Ok(value) => {
                    let is_error = value
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let Some(content) = value.get("content").and_then(Value::as_array) else {
                        return crate::agent::ToolOutput::error(
                            "MCP tool returned no content array",
                        );
                    };
                    let content = content
                        .iter()
                        .map(|item| match item.get("type").and_then(Value::as_str) {
                            Some("text") => ioti_router::Content::Text {
                                text: item
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            },
                            Some("image")
                                if item.get("data").and_then(Value::as_str).is_some()
                                    && item.get("mimeType").and_then(Value::as_str).is_some() =>
                            {
                                ioti_router::Content::Image {
                                    data: item["data"].as_str().unwrap().to_owned(),
                                    mime_type: item["mimeType"].as_str().unwrap().to_owned(),
                                }
                            }
                            _ => ioti_router::Content::Text {
                                text: format!("Unsupported MCP content: {item}"),
                            },
                        })
                        .collect();
                    crate::agent::ToolOutput { content, is_error }
                }
                Err(e) if e.is::<SignInRequired>() => {
                    crate::agent::ToolOutput::error(format!("MCP call was not run: {e}"))
                }
                Err(e) => crate::agent::ToolOutput::error(format!(
                    "MCP call failed; its outcome may be unknown: {e:#}"
                )),
            }
        })
    }
}

fn event_end(body: &[u8]) -> Option<(usize, usize)> {
    let lf = body.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = body
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 < b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// The Python 3 of this machine: the interpreter the first of its usual names starts. On Windows `python3`
    /// may be a stub that only points at the store, and the launcher `py` follows the `#!` line of a script back
    /// to that stub; the interpreter itself does neither.
    pub(crate) fn python() -> Option<&'static str> {
        static PYTHON: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
            let tell = "import sys; sys.version_info >= (3,) and sys.stdout.buffer.write(sys.executable.encode())";
            ["python3", "python", "py"].into_iter().find_map(|name| {
                let out = ioti_platform::process::command(name)
                    .args(["-c", tell])
                    .output()
                    .ok()?;
                let path = String::from_utf8(out.stdout).ok()?;
                (out.status.success() && !path.is_empty()).then_some(path)
            })
        });
        PYTHON.as_deref()
    }

    /// The command of the tests' stdio servers, which are Python scripts.
    pub(crate) fn server_command() -> String {
        python()
            .expect("the tests of stdio servers need Python 3")
            .into()
    }

    #[tokio::test]
    async fn invalid_tool_does_not_hide_valid_tools() {
        let script = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if m.get('method')=='initialize':
  result={'protocolVersion':'2025-03-26'}
 elif m.get('method')=='tools/list':
  result={'tools':[{'name':'bad name','inputSchema':{}},{'name':'good','inputSchema':{'type':'object'}},{'name':'missing_schema'}]}
 else: continue
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        let found = tools(client, "server").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].def().name, "server__good");
    }

    #[tokio::test]
    async fn http_notification_server_request_gets_error_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut get, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            let _ = get.read(&mut bytes).await.unwrap();
            get.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"x\",\"method\":\"sampling/createMessage\"}\n\n").await.unwrap();
            let (mut post, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            loop {
                let n = post.read(&mut bytes).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&bytes[..n]);
                if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..pos]).to_lowercase();
                    let len: usize = headers
                        .lines()
                        .find_map(|s| s.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if data.len() >= pos + 4 + len {
                        assert!(headers.starts_with("post /mcp "));
                        assert!(headers.contains("mcp-session-id: session"));
                        let reply: Value =
                            serde_json::from_slice(&data[pos + 4..pos + 4 + len]).unwrap();
                        assert_eq!(reply["id"], "x");
                        assert_eq!(reply["error"]["code"], -32601);
                        break;
                    }
                }
            }
            post.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let task = tokio::spawn(http_notifications(
            reqwest::Client::new(),
            format!("http://{address}/mcp"),
            None,
            None,
            Some("session".into()),
            VERSION.into(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
            true,
        ));
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn http_notification_stream_reconnects_and_405_stops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for i in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = [0; 4096];
                let n = stream.read(&mut data).await.unwrap();
                let request = String::from_utf8_lossy(&data[..n]).to_lowercase();
                assert!(request.starts_with("get /mcp "));
                assert!(request.contains("mcp-session-id: session"));
                assert!(request.contains("authorization: bearer secret"));
                let response = if i == 0 {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n"
                } else {
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let changes = Arc::new(AtomicU64::new(0));
        tokio::time::timeout(
            Duration::from_secs(5),
            http_notifications(
                reqwest::Client::new(),
                format!("http://{address}/mcp"),
                Some("secret".into()),
                None,
                Some("session".into()),
                VERSION.into(),
                changes.clone(),
                Arc::new(AtomicBool::new(false)),
                true,
            ),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(changes.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn stdio_restarts_after_server_exit() {
        let script = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if m.get('method')=='initialize':
  print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'protocolVersion':'2025-03-26'}}),flush=True)
 elif m.get('method')=='tools/call':
  print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{}}),flush=True)
  break
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        client.call_tool("first", json!({})).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if client
                    .transport
                    .lock()
                    .await
                    .receiver
                    .as_ref()
                    .unwrap()
                    .is_finished()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        client.call_tool("second", json!({})).await.unwrap();
        assert!(client.changes() >= 1);
    }

    #[tokio::test]
    async fn cancelled_request_is_removed_from_pending() {
        let script = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if m.get('method')=='initialize':
  print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'protocolVersion':'2025-03-26'}}),flush=True)
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(300),
                client.call_tool("wait", json!({}))
            )
            .await
            .is_err()
        );
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stdio_receives_notifications_and_out_of_order_responses() {
        let script = r#"import sys,json
pending=[]
for line in sys.stdin:
 m=json.loads(line)
 if m.get('method')=='initialize':
  print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'protocolVersion':'2025-03-26'}}),flush=True)
 elif m.get('method')=='notifications/initialized':
  print(json.dumps({'jsonrpc':'2.0','method':'notifications/tools/list_changed'}),flush=True)
 elif m.get('method')=='tools/call':
  pending.append(m)
  if len(pending)==2:
   for req in reversed(pending):
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':{'value':req['params']['name']}}),flush=True)
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        let (a, b) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                client.call_tool("a", json!({})),
                client.call_tool("b", json!({}))
            )
        })
        .await
        .unwrap();
        assert_eq!(a.unwrap()["value"], "a");
        assert_eq!(b.unwrap()["value"], "b");
        assert_eq!(client.changes(), 1);
    }

    #[tokio::test]
    async fn stdio_initializes_lists_and_calls() {
        let script = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 method=m['method']
 if method=='initialize': result={'protocolVersion':'2025-03-26'}
 elif method=='tools/list': result={'tools':[{'name':'echo','inputSchema':{'type':'object'}}]}
 else: result={'content':[{'type':'text','text':m['params']['arguments']['text']}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        assert_eq!(client.list_tools().await.unwrap()[0]["name"], "echo");
        let result = client
            .call_tool("echo", json!({"text":"hello"}))
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "hello");
        let tools = super::tools(client, "example").await.unwrap();
        assert_eq!(tools[0].def().name, "example__echo");
        let cx = crate::agent::ToolCx {
            thread_id: 1,
            cwd: std::env::temp_dir(),
            cancel: tokio_util::sync::CancellationToken::new(),
            spill_dir: None,
            model: None,
        };
        let output = tools[0].call(json!({"text":"through adapter"}), &cx).await;
        assert!(!output.is_error);
        assert!(
            matches!(&output.content[0], ioti_router::Content::Text { text } if text == "through adapter")
        );
    }

    #[tokio::test]
    async fn http_session_and_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for i in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                let header_end = loop {
                    let mut buf = [0; 1024];
                    let n = stream.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    data.extend_from_slice(&buf[..n]);
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let header = String::from_utf8(data[..header_end].to_vec())
                    .unwrap()
                    .to_lowercase();
                assert!(header.contains("authorization: bearer secret\r\n"));
                if i > 0 {
                    assert!(header.contains("mcp-session-id: session\r\n"));
                }
                let length: usize = header
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                while data.len() < header_end + length {
                    let mut buf = [0; 1024];
                    let n = stream.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    data.extend_from_slice(&buf[..n]);
                }
                let request: Value =
                    serde_json::from_slice(&data[header_end..header_end + length]).unwrap();
                let response = match i {
                    0 => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: session\r\nConnection: close\r\n\r\n{}",
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"2024-11-05"}})
                    ),
                    1 => "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .into(),
                    _ => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\n",
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"tools":[]}})
                    ),
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = Client::new(Server::Http {
            url: format!("http://{address}/mcp"),
            token: Some("secret".into()),
        })
        .unwrap();
        assert!(client.list_tools().await.unwrap().is_empty());
        server.await.unwrap();
    }

    #[test]
    fn rejects_urls_with_credentials_or_wrong_scheme() {
        for url in ["http://u:p@example.com/", "file:///tmp/server"] {
            assert!(
                Client::new(Server::Http {
                    url: url.into(),
                    token: None
                })
                .is_err()
            );
        }
    }
}
