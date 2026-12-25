//! OWNER: Core. The MCP client.

use anyhow::{Context, bail, ensure};
use base64::Engine as _;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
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

/// The legacy version `initialize` asks for.
const VERSION: &str = "2025-06-18";
/// The legacy versions `initialize` accepts.
const LEGACY: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// The modern version (per-request `_meta`, no `initialize`), with form elicitation through `input_required`.
const MODERN: &str = "2026-07-28";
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

/// A JSON-RPC error the server answered with, in a `200` body or with the HTTP status of an error response.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
    /// The HTTP status of the response, when it was not a success (a modern server answers some errors with `400`).
    pub status: Option<u16>,
    /// The `reason` of a Google `ErrorInfo` in the error's details, such as `AdminPolicyBlock` or `UserDeniedAction`.
    pub reason: Option<String>,
}

impl RpcError {
    fn parse(error: &Value, status: Option<u16>) -> Option<Self> {
        Some(Self {
            code: error.get("code")?.as_i64()?,
            message: error.get("message")?.as_str()?.to_owned(),
            data: error.get("data").cloned(),
            status,
            reason: error
                .get("data")
                .and_then(info_reason)
                .or_else(|| info_reason(error))
                .map(str::to_owned),
        })
    }

    /// The name of a code the MCP specification defines for modern servers, such as `MissingRequiredClientCapability`.
    pub fn name(&self) -> Option<&'static str> {
        match self.code {
            -32020 => Some("HeaderMismatch"),
            -32021 => Some("MissingRequiredClientCapability"),
            -32022 => Some("UnsupportedProtocolVersion"),
            _ => None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP error {}", self.code)?;
        if let Some(name) = self.name() {
            write!(f, " {name}")?;
        }
        if let Some(reason) = &self.reason {
            write!(f, " {reason}")?;
        }
        if let Some(status) = self.status {
            write!(f, " (HTTP {status})")?;
        }
        write!(f, ": {}", self.message)?;
        if let Some(data) = &self.data {
            write!(f, "; data: {data}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RpcError {}

/// An HTTP error response whose body is no JSON-RPC error. `body` is its start.
#[derive(Debug, Clone)]
pub struct HttpError {
    pub status: u16,
    pub body: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the MCP server answered HTTP {}", self.status)?;
        if !self.body.is_empty() {
            write!(f, ": {}", self.body)?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpError {}

/// The `reason` of the first Google `ErrorInfo` in `error.details`.
fn info_reason(error: &Value) -> Option<&str> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .find_map(|d| d.get("reason")?.as_str())
}

/// The reason of a tool result with `isError` that a Google server explains in `_meta["google.com/error"]`, such
/// as `UserDeniedAction` or `AdminPolicyBlock`.
pub fn error_reason(result: &Value) -> Option<&str> {
    info_reason(result.get("_meta")?.get("google.com/error")?)
}

/// What a `tools/call` came back with.
#[derive(Debug, Clone)]
pub enum CallResult {
    /// The tool's result (`resultType` `complete` or none, as legacy servers answer).
    Complete(Value),
    /// The server needs input before it runs the tool (MRTR); `Client::call_tool_with_input` sends the call again.
    InputRequired(InputRequired),
}

/// An `InputRequiredResult`.
#[derive(Debug, Clone)]
pub struct InputRequired {
    /// The server's requests keyed by its identifiers, such as `elicitation/create` with `mode: "form"`. Empty when
    /// the server sent none, and the call may be sent again at once.
    pub input_requests: Map<String, Value>,
    /// Opaque: sent back unchanged with the answers.
    pub request_state: Option<String>,
}

impl CallResult {
    fn parse(result: Value) -> anyhow::Result<Self> {
        match result.get("resultType") {
            None => Ok(Self::Complete(result)),
            Some(kind) if kind == "complete" => Ok(Self::Complete(result)),
            Some(kind) if kind == "input_required" => {
                let input_requests = match result.get("inputRequests") {
                    None => Map::new(),
                    Some(Value::Object(map)) => map.clone(),
                    Some(_) => bail!("invalid MCP inputRequests"),
                };
                let request_state = match result.get("requestState") {
                    None => None,
                    Some(Value::String(state)) => Some(state.clone()),
                    Some(_) => bail!("invalid MCP requestState"),
                };
                ensure!(
                    result.get("inputRequests").is_some() || request_state.is_some(),
                    "MCP input_required result has neither inputRequests nor requestState"
                );
                Ok(Self::InputRequired(InputRequired {
                    input_requests,
                    request_state,
                }))
            }
            Some(kind) => bail!("unsupported MCP resultType {kind}"),
        }
    }
}

/// Answers what a server asks for in the middle of a tool call (`CallResult::InputRequired`): the host puts the
/// requests (form elicitations, such as an approval) to the user, and the call is sent again with the answers.
pub trait InputHandler: Send + Sync {
    /// The responses to `input.input_requests`, keyed as they are; an elicitation's is
    /// `{"action": "accept" | "decline" | "cancel", "content": {...}}`. `tool` is the qualified name the model
    /// called. An error ends the call without sending it again.
    fn respond<'a>(
        &'a self,
        tool: &'a str,
        arguments: &'a Value,
        input: &'a InputRequired,
        cx: &'a crate::agent::ToolCx,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<Map<String, Value>>>;
}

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
    /// The server speaks `MODERN`: every request carries `_meta`, and there is no `initialize` or session.
    modern: bool,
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
        // HTTP tells the eras apart by a modern request (`server/discover`); on stdio a legacy server may not
        // answer one at all, so `initialize` goes first there, and a modern-only server refuses it.
        if matches!(self.server, Server::Http { .. }) && self.discover().await? {
            *initialized = true;
            return Ok(());
        }
        if let Err(e) = self.handshake().await
            && !(matches!(self.server, Server::Stdio { .. })
                && e.is::<RpcError>()
                && self.discover().await.unwrap_or(false))
        {
            return Err(e);
        }
        *initialized = true;
        Ok(())
    }

    /// Asks whether the server speaks `MODERN` (`server/discover`). True leaves the transport modern; false (a
    /// legacy server's error or answer) leaves it for `initialize`.
    async fn discover(&self) -> anyhow::Result<bool> {
        {
            let mut t = self.transport.lock().await;
            t.modern = true;
            t.version = Some(MODERN.to_owned());
        }
        let era = |supported: Option<&Value>| -> anyhow::Result<bool> {
            let supported = supported.and_then(Value::as_array);
            let has = |v: &str| supported.is_some_and(|s| s.iter().any(|s| s == v));
            if has(MODERN) {
                Ok(true)
            } else if supported.is_none() || LEGACY.iter().any(|v| has(v)) {
                Ok(false)
            } else {
                bail!(
                    "the MCP server supports none of our protocol versions: {}",
                    supported.map(|s| json!(s)).unwrap_or_default()
                )
            }
        };
        let modern = match self.request("server/discover", json!({})).await {
            Ok(result) => era(result.get("supportedVersions"))?,
            Err(e) if e.is::<SignInRequired>() || e.is::<reqwest::Error>() => return Err(e),
            Err(e) => match e.downcast_ref::<RpcError>() {
                Some(r) if r.code == -32022 => {
                    era(r.data.as_ref().and_then(|d| d.get("supported")))?
                }
                // A recognized modern error tells a modern server.
                Some(r) => r.name().is_some(),
                None => false,
            },
        };
        if !modern {
            let mut t = self.transport.lock().await;
            t.modern = false;
            t.version = None;
            t.session = None;
        }
        Ok(modern)
    }

    /// The legacy `initialize` handshake.
    async fn handshake(&self) -> anyhow::Result<()> {
        let result = self
            .request(
                "initialize",
                json!({"protocolVersion": VERSION, "capabilities": {}, "clientInfo": client_info()}),
            )
            .await?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .context("MCP initialize missing protocolVersion")?;
        ensure!(
            LEGACY.contains(&version),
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
    /// Calls tool `name`; a modern server may answer that it needs input first (`CallResult::InputRequired`).
    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<CallResult> {
        self.call(json!({"name":name, "arguments":arguments})).await
    }

    /// Sends a call again after `CallResult::InputRequired`, with the same `name` and `arguments`, the
    /// `request_state` it came with, and the answers to its requests (none sent when empty).
    pub async fn call_tool_with_input(
        &self,
        name: &str,
        arguments: Value,
        request_state: Option<String>,
        input_responses: Map<String, Value>,
    ) -> anyhow::Result<CallResult> {
        let mut params = json!({"name":name, "arguments":arguments});
        if let Some(state) = request_state {
            params["requestState"] = state.into();
        }
        if !input_responses.is_empty() {
            params["inputResponses"] = input_responses.into();
        }
        self.call(params).await
    }

    async fn call(&self, params: Value) -> anyhow::Result<CallResult> {
        let result = tokio::time::timeout(TIMEOUT, async {
            self.initialize().await?;
            CallResult::parse(self.request("tools/call", params).await?)
        })
        .await
        .context("MCP tools/call timed out; its outcome is unknown")?;
        if match &result {
            Ok(CallResult::Complete(value)) => {
                value.get("isError").and_then(Value::as_bool) == Some(true)
            }
            Ok(CallResult::InputRequired(_)) => false,
            Err(_) => true,
        } {
            self.changes.fetch_add(1, Ordering::AcqRel);
        }
        result
    }
    async fn request(&self, method: &str, mut params: Value) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        ensure!(id != u64::MAX, "MCP request id exhausted");
        if self.transport.lock().await.modern {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientInfo": client_info(),
                "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}},
            });
        }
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
            return Err(match RpcError::parse(error, None) {
                Some(e) => e.into(),
                None => anyhow::anyhow!("MCP error: {error}"),
            });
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
                // A modern request mirrors its method and name into headers (Streamable HTTP, Standard Request Headers).
                if version.as_deref() == Some(MODERN)
                    && let Some(method) = message.get("method").and_then(Value::as_str)
                {
                    request = request.header("mcp-method", method);
                    if let Some(name) = message.pointer("/params/name").and_then(Value::as_str) {
                        request = request.header("mcp-name", header_value(name));
                    }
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
                let status = response.status();
                if !status.is_success() {
                    return Err(error_response(status.as_u16(), response).await);
                }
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

fn client_info() -> Value {
    json!({"name": "ioti", "version": env!("CARGO_PKG_VERSION")})
}

/// `value` as an HTTP header value: as it is when it is plain ASCII without surrounding whitespace, else in the
/// Base64 sentinel form (Streamable HTTP, Value Encoding).
fn header_value(value: &str) -> String {
    let plain = value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        value.to_owned()
    } else {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(value)
        )
    }
}

/// The error of an HTTP response that is no success: the JSON-RPC error of its body, else its status and the start of
/// its body.
async fn error_response(status: u16, response: reqwest::Response) -> anyhow::Error {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while body.len() <= MAX_MESSAGE
        && let Some(Ok(chunk)) = stream.next().await
    {
        body.extend_from_slice(&chunk);
    }
    let rpc = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| RpcError::parse(v.get("error")?, Some(status)));
    match rpc {
        Some(e) => e.into(),
        None => {
            let mut body = String::from_utf8_lossy(&body).into_owned();
            if let Some((end, _)) = body.char_indices().nth(1000) {
                body.truncate(end);
            }
            HttpError { status, body }.into()
        }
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
    input: Option<Arc<dyn InputHandler>>,
}

/// The call was not run, and the reason says why.
#[derive(Debug)]
struct NotRun(String);

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotRun {}

impl RemoteTool {
    /// Calls the tool, answering the server's requests for input through `self.input` until it completes.
    async fn run(&self, args: Value, cx: &crate::agent::ToolCx) -> anyhow::Result<Value> {
        let mut result = self
            .client
            .call_tool(&self.remote_name, args.clone())
            .await?;
        loop {
            let input = match result {
                CallResult::Complete(value) => return Ok(value),
                CallResult::InputRequired(input) => input,
            };
            let responses = if input.input_requests.is_empty() {
                Map::new()
            } else {
                let Some(handler) = &self.input else {
                    return Err(NotRun(
                        "the MCP server needs the user's input or approval for this call (input_required), and this host cannot ask the user for it".into(),
                    )
                    .into());
                };
                handler
                    .respond(&self.definition.name, &args, &input, cx)
                    .await
                    .map_err(|e| NotRun(format!("{e:#}")))?
            };
            result = self
                .client
                .call_tool_with_input(
                    &self.remote_name,
                    args.clone(),
                    input.request_state,
                    responses,
                )
                .await?;
        }
    }
}

/// The tools of `client`, named `<namespace>__<name>`. `input` answers what a server asks for during a call;
/// without it such a call fails as not run.
pub async fn tools(
    client: Arc<Client>,
    namespace: &str,
    input: Option<Arc<dyn InputHandler>>,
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
                input: input.clone(),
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
                result = self.run(args, cx) => result,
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
                    let mut content: Vec<_> = content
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
                    if is_error && let Some(reason) = error_reason(&value) {
                        content.push(ioti_router::Content::Text {
                            text: format!("MCP error reason: {reason}"),
                        });
                    }
                    crate::agent::ToolOutput { content, is_error }
                }
                Err(e)
                    if e.is::<SignInRequired>()
                        || e.is::<NotRun>()
                        || e.downcast_ref::<RpcError>()
                            .is_some_and(|e| e.name().is_some()) =>
                {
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
        let found = tools(client, "server", None).await.unwrap();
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
        assert_eq!(complete(a.unwrap())["value"], "a");
        assert_eq!(complete(b.unwrap())["value"], "b");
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
        assert_eq!(complete(result)["content"][0]["text"], "hello");
        let tools = super::tools(client, "example", None).await.unwrap();
        assert_eq!(tools[0].def().name, "example__echo");
        let cx = crate::agent::ToolCx {
            thread_id: 1,
            cwd: std::env::temp_dir(),
            cancel: tokio_util::sync::CancellationToken::new(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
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
            for i in 0..4 {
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
                if i > 1 {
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
                    // A legacy server refuses the modern probe before `initialize`.
                    0 => {
                        assert_eq!(request["method"], "server/discover");
                        assert!(header.contains("mcp-protocol-version: 2026-07-28\r\n"));
                        let body = json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Bad Request: Server not initialized"}}).to_string();
                        format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    1 => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: session\r\nConnection: close\r\n\r\n{}",
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"2024-11-05"}})
                    ),
                    2 => "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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

    fn complete(result: CallResult) -> Value {
        match result {
            CallResult::Complete(value) => value,
            CallResult::InputRequired(input) => panic!("input required: {input:?}"),
        }
    }

    fn cx() -> crate::agent::ToolCx {
        crate::agent::ToolCx {
            thread_id: 1,
            cwd: std::env::temp_dir(),
            cancel: tokio_util::sync::CancellationToken::new(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        }
    }

    /// A request the HTTP mock received: its head in lower case and its JSON body.
    struct Seen {
        head: String,
        body: Value,
    }

    type Reply = Arc<dyn Fn(&Seen) -> (u16, String) + Send + Sync>;

    /// Serves `reply(request) -> (status, body)` on 127.0.0.1: the MCP endpoint's URL and the requests seen.
    async fn serve(reply: Reply) -> (String, Arc<std::sync::Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen: Arc<std::sync::Mutex<Vec<Seen>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut data = Vec::new();
                let mut chunk = [0u8; 4096];
                let end = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0);
                    data.extend_from_slice(&chunk[..n]);
                    if let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&data[..end]).to_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .map_or(0, |v| v.parse().unwrap());
                while data.len() < end + len {
                    let n = sock.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0);
                    data.extend_from_slice(&chunk[..n]);
                }
                let request = Seen {
                    head,
                    body: serde_json::from_slice(&data[end..end + len]).unwrap_or(Value::Null),
                };
                // The legacy notification stream (`GET`) is not offered.
                let (status, body) = if request.head.starts_with("get ") {
                    (405, String::new())
                } else {
                    let reply = reply(&request);
                    log.lock().unwrap().push(request);
                    reply
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn result(request: &Value, result: Value) -> (u16, String) {
        (
            200,
            json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string(),
        )
    }

    /// Approves every request, as a host's user would, and keeps what it was asked.
    #[derive(Default)]
    struct Approve(std::sync::Mutex<Vec<(String, Value, InputRequired)>>);

    impl InputHandler for Approve {
        fn respond<'a>(
            &'a self,
            tool: &'a str,
            arguments: &'a Value,
            input: &'a InputRequired,
            _: &'a crate::agent::ToolCx,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Map<String, Value>>> {
            self.0
                .lock()
                .unwrap()
                .push((tool.to_owned(), arguments.clone(), input.clone()));
            let answers = input
                .input_requests
                .keys()
                .map(|k| {
                    (
                        k.clone(),
                        json!({"action":"accept","content":{"approval_choice":"ALLOW_ONCE"}}),
                    )
                })
                .collect();
            Box::pin(async move { Ok(answers) })
        }
    }

    #[tokio::test]
    async fn modern_http_input_required_round_trip() {
        let reply: Reply = Arc::new(|s: &Seen| {
            let b = &s.body;
            let method = b["method"].as_str().unwrap();
            let meta = &b["params"]["_meta"];
            assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], MODERN);
            assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "ioti");
            assert_eq!(
                meta["io.modelcontextprotocol/clientCapabilities"],
                json!({"elicitation": {"form": {}}})
            );
            assert!(s.head.contains("mcp-protocol-version: 2026-07-28\r\n"));
            assert!(s.head.contains(&format!("mcp-method: {method}\r\n")));
            match method {
                "server/discover" => result(
                    b,
                    json!({"resultType":"complete","supportedVersions":[MODERN],"capabilities":{"tools":{}}}),
                ),
                "tools/list" => result(
                    b,
                    json!({"resultType":"complete","tools":[{"name":"send","inputSchema":{"type":"object"}}]}),
                ),
                "tools/call" => {
                    assert!(s.head.contains("mcp-name: send\r\n"));
                    assert_eq!(b["params"]["name"], "send");
                    assert_eq!(b["params"]["arguments"], json!({"to":"dana"}));
                    match b["params"].get("requestState") {
                        None => {
                            assert!(b["params"].get("inputResponses").is_none());
                            result(
                                b,
                                json!({"resultType":"input_required","inputRequests":{"approval_choice":{"method":"elicitation/create","params":{"mode":"form","message":"Send to dana?","requestedSchema":{"type":"object","required":["approval_choice"],"properties":{"approval_choice":{"type":"string","enum":["ALLOW_ONCE","DENY_ONCE"]}}}}}},"requestState":"state-1"}),
                            )
                        }
                        Some(state) => {
                            assert_eq!(state, "state-1");
                            assert_eq!(
                                b["params"]["inputResponses"],
                                json!({"approval_choice":{"action":"accept","content":{"approval_choice":"ALLOW_ONCE"}}})
                            );
                            result(
                                b,
                                json!({"resultType":"complete","content":[{"type":"text","text":"sent"}]}),
                            )
                        }
                    }
                }
                other => panic!("unexpected {other}"),
            }
        });
        let (url, seen) = serve(reply).await;
        let client = Client::new(Server::Http { url, token: None }).unwrap();

        let CallResult::InputRequired(input) = client
            .call_tool("send", json!({"to":"dana"}))
            .await
            .unwrap()
        else {
            panic!("expected input_required");
        };
        assert_eq!(input.request_state.as_deref(), Some("state-1"));
        assert_eq!(
            input.input_requests["approval_choice"]["params"]["mode"],
            "form"
        );
        let answers = Map::from_iter([(
            "approval_choice".to_owned(),
            json!({"action":"accept","content":{"approval_choice":"ALLOW_ONCE"}}),
        )]);
        let done = client
            .call_tool_with_input("send", json!({"to":"dana"}), input.request_state, answers)
            .await
            .unwrap();
        assert_eq!(complete(done)["content"][0]["text"], "sent");

        // Without a handler the tool is not run.
        let found = tools(client.clone(), "mail", None).await.unwrap();
        let output = found[0].call(json!({"to":"dana"}), &cx()).await;
        let text = format!("{:?}", output.content);
        assert!(
            output.is_error && text.contains("was not run") && text.contains("input_required"),
            "{text}"
        );

        // With one, its answers go back with the state and the call completes.
        let approve = Arc::new(Approve::default());
        let found = tools(client.clone(), "mail", Some(approve.clone()))
            .await
            .unwrap();
        let output = found[0].call(json!({"to":"dana"}), &cx()).await;
        let text = format!("{:?}", output.content);
        assert!(!output.is_error && text.contains("sent"), "{text}");
        {
            let asked = approve.0.lock().unwrap();
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].0, "mail__send");
            assert_eq!(asked[0].1, json!({"to":"dana"}));
            assert!(asked[0].2.input_requests.contains_key("approval_choice"));
        }

        let seen = seen.lock().unwrap();
        let methods: Vec<_> = seen.iter().map(|s| s.body["method"].clone()).collect();
        assert_eq!(
            methods,
            [
                "server/discover",
                "tools/call",
                "tools/call",
                "tools/list",
                "tools/call",
                "tools/list",
                "tools/call",
                "tools/call"
            ]
        );
        let ids: std::collections::HashSet<_> = seen
            .iter()
            .map(|s| s.body["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids.len(), seen.len());
        assert!(seen.iter().all(|s| !s.head.contains("mcp-session-id")));
    }

    #[tokio::test]
    async fn modern_http_errors_are_told_apart() {
        let reply: Reply = Arc::new(|s: &Seen| {
            let b = &s.body;
            match b["method"].as_str().unwrap() {
                "server/discover" => result(b, json!({"supportedVersions":[MODERN]})),
                "tools/list" => result(
                    b,
                    json!({"tools":[{"name":"denied","inputSchema":{"type":"object"}}]}),
                ),
                _ => match b["params"]["name"].as_str().unwrap() {
                    "blocked" => (
                        400,
                        json!({"jsonrpc":"2.0","id":b["id"],"error":{"code":-32021,"message":"needs confirmation","data":{"requiredCapabilities":{"elicitation":{"form":{}}}}}}).to_string(),
                    ),
                    "policy" => (
                        200,
                        json!({"jsonrpc":"2.0","id":b["id"],"error":{"code":-32603,"message":"blocked","data":{"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"AdminPolicyBlock"}]}}}).to_string(),
                    ),
                    "forbidden" => (403, "no access".into()),
                    _ => result(
                        b,
                        json!({"resultType":"complete","isError":true,"content":[{"type":"text","text":"Action canceled. The user declined the confirmation request."}],"_meta":{"google.com/error":{"code":400,"status":"FAILED_PRECONDITION","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"UserDeniedAction","domain":"mcp.googleapis.com"}]}}}),
                    ),
                },
            }
        });
        let (url, _) = serve(reply).await;
        let client = Client::new(Server::Http { url, token: None }).unwrap();

        let e = client.call_tool("blocked", json!({})).await.unwrap_err();
        let rpc = e.downcast_ref::<RpcError>().unwrap();
        assert_eq!(
            (rpc.code, rpc.name(), rpc.status),
            (-32021, Some("MissingRequiredClientCapability"), Some(400))
        );
        assert_eq!(
            rpc.data.as_ref().unwrap()["requiredCapabilities"],
            json!({"elicitation":{"form":{}}})
        );
        assert!(e.to_string().contains("MissingRequiredClientCapability"));

        let e = client.call_tool("policy", json!({})).await.unwrap_err();
        let rpc = e.downcast_ref::<RpcError>().unwrap();
        assert_eq!(
            (rpc.code, rpc.status, rpc.reason.as_deref()),
            (-32603, None, Some("AdminPolicyBlock"))
        );

        let e = client.call_tool("forbidden", json!({})).await.unwrap_err();
        let http = e.downcast_ref::<HttpError>().unwrap();
        assert_eq!((http.status, http.body.as_str()), (403, "no access"));

        let denied = complete(client.call_tool("denied", json!({})).await.unwrap());
        assert_eq!(error_reason(&denied), Some("UserDeniedAction"));
        let found = tools(client, "drive", None).await.unwrap();
        let output = found[0].call(json!({}), &cx()).await;
        let text = format!("{:?}", output.content);
        assert!(
            output.is_error && text.contains("declined") && text.contains("UserDeniedAction"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn legacy_http_server_falls_back_to_initialize() {
        let reply: Reply = Arc::new(|s: &Seen| {
            let b = &s.body;
            let method = b["method"].as_str().unwrap();
            if method != "server/discover" {
                assert!(b["params"].get("_meta").is_none(), "{b}");
                assert!(!s.head.contains("mcp-method"));
            }
            match method {
                // A stateless legacy server does not know the method.
                "server/discover" => (
                    200,
                    json!({"jsonrpc":"2.0","id":b["id"],"error":{"code":-32601,"message":"Method not found"}}).to_string(),
                ),
                "initialize" => {
                    assert_eq!(b["params"]["protocolVersion"], VERSION);
                    result(b, json!({"protocolVersion":VERSION}))
                }
                "notifications/initialized" => (202, String::new()),
                "tools/list" => {
                    assert!(s.head.contains("mcp-protocol-version: 2025-06-18\r\n"));
                    result(
                        b,
                        json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
                    )
                }
                _ => result(b, json!({"content":[{"type":"text","text":"echoed"}]})),
            }
        });
        let (url, seen) = serve(reply).await;
        let client = Client::new(Server::Http { url, token: None }).unwrap();
        assert_eq!(client.list_tools().await.unwrap()[0]["name"], "echo");
        let done = client.call_tool("echo", json!({})).await.unwrap();
        assert_eq!(complete(done)["content"][0]["text"], "echoed");
        let seen = seen.lock().unwrap();
        let methods: Vec<_> = seen
            .iter()
            .filter(|s| s.body.is_object())
            .map(|s| s.body["method"].clone())
            .collect();
        assert_eq!(
            methods,
            [
                "server/discover",
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call"
            ]
        );
    }

    #[tokio::test]
    async fn stdio_legacy_server_gets_no_probe_or_meta() {
        let script = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 if m['method']=='server/discover' or '_meta' in m.get('params',{}):
  print(json.dumps({'jsonrpc':'2.0','id':m['id'],'error':{'code':-1,'message':'modern request'}}),flush=True)
  continue
 result={'protocolVersion':'2025-06-18'} if m['method']=='initialize' else {'content':[{'type':'text','text':'ok'}]}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        let done = client.call_tool("any", json!({})).await.unwrap();
        assert_eq!(complete(done)["content"][0]["text"], "ok");
    }

    #[tokio::test]
    async fn stdio_modern_server_is_found_after_initialize_is_refused() {
        let script = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 if m['method']=='initialize':
  print(json.dumps({'jsonrpc':'2.0','id':m['id'],'error':{'code':-32601,'message':'Method not found; supported versions: 2026-07-28'}}),flush=True)
  continue
 assert m['params']['_meta']['io.modelcontextprotocol/clientCapabilities']=={'elicitation':{'form':{}}}
 if m['method']=='server/discover': result={'resultType':'complete','supportedVersions':['2026-07-28']}
 elif 'requestState' in m['params']: result={'resultType':'complete','content':[{'type':'text','text':m['params']['inputResponses']['q']['content']['a']}]}
 else: result={'resultType':'input_required','inputRequests':{'q':{'method':'elicitation/create','params':{'mode':'form','message':'?','requestedSchema':{'type':'object'}}}},'requestState':'s'}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
        let client = Client::new(Server::Stdio {
            command: server_command(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        })
        .unwrap();
        let CallResult::InputRequired(input) = client.call_tool("ask", json!({})).await.unwrap()
        else {
            panic!("expected input_required");
        };
        let answers = Map::from_iter([(
            "q".to_owned(),
            json!({"action":"accept","content":{"a":"yes"}}),
        )]);
        let done = client
            .call_tool_with_input("ask", json!({}), input.request_state, answers)
            .await
            .unwrap();
        assert_eq!(complete(done)["content"][0]["text"], "yes");
    }
}
