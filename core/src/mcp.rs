//! OWNER: Core. The MCP client.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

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

pub struct Client {
    state: Mutex<State>,
}

struct State {
    server: Server,
    http: reqwest::Client,
    process: Option<Process>,
    session: Option<String>,
    version: Option<String>,
    next_id: u64,
    dirty: bool,
}

struct Process {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Client {
    pub fn new(server: Server) -> anyhow::Result<Arc<Self>> {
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
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                server,
                http,
                process: None,
                session: None,
                version: None,
                next_id: 1,
                dirty: false,
            }),
        }))
    }

    pub async fn list_tools(&self) -> anyhow::Result<Vec<Value>> {
        let mut state = self.state.lock().await;
        if state.dirty {
            state.reset();
        }
        state.dirty = true;
        let result = tokio::time::timeout(TIMEOUT, async {
            state.initialize().await?;
            let mut all = Vec::new();
            let mut cursor: Option<String> = None;
            let mut cursors = std::collections::HashSet::new();
            loop {
                let params = cursor
                    .as_ref()
                    .map(|c| json!({"cursor": c}))
                    .unwrap_or_else(|| json!({}));
                let result = state.request("tools/list", params).await?;
                let tools = result
                    .get("tools")
                    .and_then(Value::as_array)
                    .context("MCP tools/list missing tools")?;
                all.extend(tools.iter().cloned());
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
        .await;
        state.dirty = false;
        match result {
            Ok(Ok(tools)) => Ok(tools),
            Ok(Err(e)) => {
                state.reset();
                Err(e)
            }
            Err(_) => {
                state.reset();
                bail!("MCP tools/list timed out")
            }
        }
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        let mut state = self.state.lock().await;
        if state.dirty {
            state.reset();
        }
        state.dirty = true;
        let result = tokio::time::timeout(TIMEOUT, async {
            state.initialize().await?;
            state
                .request("tools/call", json!({"name": name, "arguments": arguments}))
                .await
        })
        .await;
        state.dirty = false;
        match result {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(e)) => {
                state.reset();
                Err(e)
            }
            Err(_) => {
                state.reset();
                bail!("MCP tools/call timed out; its outcome is unknown")
            }
        }
    }
}

impl State {
    fn reset(&mut self) {
        self.process = None;
        self.session = None;
        self.version = None;
    }

    async fn initialize(&mut self) -> anyhow::Result<()> {
        if self.version.is_some() {
            return Ok(());
        }
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "ioti", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .context("MCP initialize missing protocolVersion")?;
        ensure!(
            matches!(version, "2025-06-18" | "2025-03-26" | "2024-11-05"),
            "unsupported MCP protocol version {version}"
        );
        self.version = Some(version.to_owned());
        if let Err(e) = self
            .send(
                json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
                None,
            )
            .await
        {
            self.reset();
            return Err(e);
        }
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("MCP request id exhausted")?;
        let message = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        let response = match self.send(message, Some(id)).await {
            Ok(Some(v)) => v,
            Ok(None) => bail!("MCP server returned no response"),
            Err(e) => {
                self.reset();
                return Err(e);
            }
        };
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

    async fn send(&mut self, message: Value, id: Option<u64>) -> anyhow::Result<Option<Value>> {
        match &self.server {
            Server::Http { url, token } => {
                let mut request = self
                    .http
                    .post(url)
                    .header("accept", "application/json, text/event-stream")
                    .json(&message);
                if let Some(token) = token {
                    request = request.bearer_auth(token);
                }
                if let Some(session) = &self.session {
                    request = request.header("mcp-session-id", session);
                }
                if let Some(version) = &self.version {
                    request = request.header("mcp-protocol-version", version);
                }
                let response = request.send().await?.error_for_status()?;
                if let Some(session) = response.headers().get("mcp-session-id") {
                    self.session = Some(session.to_str()?.to_owned());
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
                            let event = std::str::from_utf8(&body[..end])?;
                            let data = event
                                .lines()
                                .filter_map(|l| l.strip_prefix("data:"))
                                .map(|l| l.strip_prefix(' ').unwrap_or(l))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !data.is_empty() {
                                let value: Value = serde_json::from_str(&data)?;
                                if value.get("id").and_then(Value::as_u64) == id {
                                    return Ok(Some(value));
                                }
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
                if self.process.is_none() {
                    let mut child = Command::new(command)
                        .args(args)
                        .envs(env)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .context("starting MCP server")?;
                    let input = child.stdin.take().context("MCP stdin missing")?;
                    let output = BufReader::new(child.stdout.take().context("MCP stdout missing")?);
                    self.process = Some(Process {
                        child,
                        input,
                        output,
                    });
                }
                let process = self.process.as_mut().unwrap();
                let mut bytes = serde_json::to_vec(&message)?;
                bytes.push(b'\n');
                process.input.write_all(&bytes).await?;
                process.input.flush().await?;
                let Some(id) = id else {
                    return Ok(None);
                };
                loop {
                    let mut line = Vec::new();
                    let n = (&mut process.output)
                        .take((MAX_MESSAGE + 1) as u64)
                        .read_until(b'\n', &mut line)
                        .await?;
                    ensure!(n > 0, "MCP server exited: {:?}", process.child.try_wait()?);
                    ensure!(n <= MAX_MESSAGE, "MCP response too large");
                    let response: Value = serde_json::from_slice(&line)?;
                    if response.get("id").and_then(Value::as_u64) == Some(id) {
                        return Ok(Some(response));
                    }
                    ensure!(response.get("id").is_none(), "unexpected MCP response id");
                }
            }
        }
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
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .context("MCP tool has no name")?;
        ensure!(valid_name(name), "invalid MCP tool name");
        let qualified = format!("{namespace}__{name}");
        ensure!(
            qualified.len() <= 64 && names.insert(qualified.clone()),
            "duplicate or too long MCP tool name"
        );
        let parameters = item
            .get("inputSchema")
            .filter(|v| v.is_object())
            .context("MCP tool has no input schema")?
            .clone();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        ensure!(description.len() <= 16384, "MCP tool description too long");
        tools.push(Arc::new(RemoteTool {
            client: client.clone(),
            remote_name: name.to_owned(),
            definition: ioti_router::ToolDef {
                name: qualified,
                description: description.to_owned(),
                parameters,
            },
        }));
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
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
            command: "python3".into(),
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
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":VERSION}})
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
