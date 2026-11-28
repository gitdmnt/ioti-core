#[cfg(test)]
#[path = "antigravity_cli_tests.rs"]
mod tests;

#[path = "antigravity_cli_step.rs"]
mod step;
use step::step;

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{
    TcpListener,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc::UnboundedSender;

use crate::auth::{AuthStore, OAuthCred, oauth};
use crate::wire::{Run, now_ms, with_cancel};
use crate::{
    Content, Context, Event, Message, Model, ModelCost, RequestMetrics, StopReason, StreamOptions,
    Usage,
};

/// Prefix agy gives the tools of the host's `ide-tools` MCP server, both in the
/// model's tool list and in the tool name a `PreToolUse` hook matches.
const HOST_TOOLS: &str = "mcp_ide-tools_";
const NOTE: &str = "Antigravity's built-in tools are blocked in this session. Call only the tools whose names start with mcp_ide-tools_.";
const MAX_FRAME: usize = 32 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(300);

type Slot = Arc<tokio::sync::Mutex<Option<Host>>>;
#[derive(Default)]
pub(crate) struct Sessions(Mutex<HashMap<String, Slot>>);

impl Sessions {
    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

pub(crate) fn models() -> Vec<Model> {
    [
        ("gemini-4-carbon", "Gemini 4 Carbon", 1048576, 262144),
        ("gemini-4-argon", "Gemini 4 Argon", 1048576, 65536),
        ("gemini-4-hydrogen", "Gemini 4 Hydrogen", 1048576, 262144),
        ("gemini-4-neon", "Gemini 4 Neon", 1048576, 262144),
        ("gemini-3.8-flash", "Gemini 3.8 Flash", 1048576, 65536),
        ("claude-opus-5-5", "Claude Opus 5.5", 1000000, 128000),
        ("claude-sonnet-5-5", "Claude Sonnet 5.5", 1000000, 128000),
        (
            "gpt-oss-120b-medium",
            "GPT-OSS 120B (Medium)",
            131072,
            32768,
        ),
    ]
    .into_iter()
    .map(|(id, name, context_window, max_tokens)| Model {
        provider: "antigravity-cli".into(),
        id: id.into(),
        name: name.into(),
        api: "antigravity-acp".into(),
        base_url: "https://antigravity.google".into(),
        reasoning: id != "gpt-oss-120b-medium",
        input: if id == "gpt-oss-120b-medium" {
            vec!["text".into()]
        } else {
            vec!["text".into(), "image".into()]
        },
        cost: ModelCost::default(),
        context_window,
        max_tokens,
        headers: Default::default(),
        kind: None,
    })
    .collect()
}

pub(crate) async fn stream(
    sessions: Arc<Sessions>,
    auth: Arc<AuthStore>,
    model: Model,
    ctx: Context,
    opts: StreamOptions,
    tx: UnboundedSender<Event>,
) {
    let mut run = Run::new(tx, model);
    run.send(Event::Start);
    let credential = match with_cancel(&opts.cancel, auth.oauth_fresh("antigravity-cli")).await {
        None => return run.fail(vec![], StopReason::Aborted, "aborted".into()),
        Some(Ok(Some(c))) => c,
        Some(Ok(None)) => {
            return run.fail(
                vec![],
                StopReason::Error,
                "Antigravity CLI requires sign-in in Settings".into(),
            );
        }
        Some(Err(e)) => return run.fail(vec![], StopReason::Error, format!("{e:#}")),
    };
    let key = opts.session_id.clone().unwrap_or_else(|| "default".into());
    let slot = {
        let mut map = sessions.0.lock().unwrap();
        map.retain(|_, slot| {
            Arc::strong_count(slot) > 1 || slot.try_lock().map_or(true, |guard| guard.is_some())
        });
        map.entry(key).or_default().clone()
    };
    let slot_ref = slot.clone();
    let outcome = with_cancel(&opts.cancel, async {
        let mut slot = slot.lock().await;
        let previous = slot.take();
        let result = tokio::time::timeout(
            Duration::from_secs(600),
            step(previous, &credential, &ctx, &opts, &mut run),
        )
        .await;
        match result {
            Ok(Ok(host)) => {
                let weak = Arc::downgrade(&slot_ref);
                tokio::spawn(async move {
                    tokio::time::sleep(IDLE).await;
                    if let Some(slot) = weak.upgrade() {
                        let mut guard = slot.lock().await;
                        if guard
                            .as_ref()
                            .is_some_and(|host| host.touched.elapsed() >= IDLE)
                        {
                            guard.take();
                        }
                    }
                });
                *slot = Some(host);
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(anyhow!("Antigravity CLI request timed out")),
        }
    })
    .await;
    match outcome {
        None => run.fail(vec![], StopReason::Aborted, "aborted".into()),
        Some(Err(e)) => run.fail(vec![], StopReason::Error, format!("{e:#}")),
        Some(Ok(())) => {}
    }
}

struct Pending {
    request_id: Value,
    call_id: String,
    since: Instant,
}
struct Host {
    _child: Child,
    _dir: tempfile::TempDir,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    acp_buffer: Vec<u8>,
    mcp_buffer: Vec<u8>,
    listener: TcpListener,
    mcp_read: Option<BufReader<OwnedReadHalf>>,
    mcp_write: Option<OwnedWriteHalf>,
    session: String,
    next_id: u64,
    prompt_id: Option<u64>,
    pending: Option<Pending>,
    transcript: Vec<Message>,
    tools: Vec<crate::ToolDef>,
    system: Vec<crate::SystemBlock>,
    refresh: String,
    model: String,
    model_id: String,
    config: Value,
    effort: Option<crate::Effort>,
    touched: Instant,
}

enum Incoming {
    Acp(Value),
    Mcp(Value),
}

impl Host {
    async fn start(cred: &OAuthCred, ctx: &Context) -> Result<Self> {
        let nc = if cfg!(windows) { "nc.exe" } else { "nc" };
        if !std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(nc).is_file()))
        {
            bail!("Antigravity CLI needs nc (netcat) on PATH for its tool bridge");
        }
        let binary = crate::antigravity_cli_binary::resolve().await?;
        tokio::time::timeout(
            Duration::from_secs(60),
            Self::start_with(&binary, cred, ctx),
        )
        .await
        .map_err(|_| anyhow!("Antigravity CLI startup timed out"))?
    }

    async fn start_with(binary: &Path, cred: &OAuthCred, ctx: &Context) -> Result<Self> {
        if cred.expires <= oauth::now_ms() {
            bail!("Antigravity CLI credentials have expired");
        }
        let dir = tempfile::Builder::new().prefix("ioti-agy-").tempdir()?;
        let token_dir = dir.path().join("antigravity-cli");
        std::fs::create_dir(&token_dir)?;
        let expiry =
            time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(cred.expires) * 1_000_000)?
                .format(&time::format_description::well_known::Rfc3339)?;
        let bytes = serde_json::to_vec(
            &json!({"token":{"access_token":cred.access,"refresh_token":cred.refresh,"token_type":"Bearer","expiry":expiry},"auth_method":"consumer","id_token_email":cred.email}),
        )?;
        write_private(&token_dir.join("antigravity-oauth-token"), &bytes)?;
        // agy 1.5.17 and later bill every `--agent` Markdown agent as `custom_agent`
        // at four times the quota, so the default agent runs here. A global
        // `PreToolUse` hook denies every tool outside the host's MCP server; agy
        // treats a failing hook as a denial too. The empty workspace keeps project
        // rules, hooks and MCP servers of the caller's directory out of the session.
        let config = dir.path().join("config");
        std::fs::create_dir(&config)?;
        write_private(&config.join("hooks.json"), &serde_json::to_vec(&hooks())?)?;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port().to_string();
        let mut child = crate::antigravity_cli_binary::command(binary)
            .args(["acp", "--gemini-dir"])
            .arg(dir.path())
            .args(["--ide-mcp-port", &port, "--dangerously-skip-permissions"])
            .current_dir(&workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| {
                anyhow!("Antigravity CLI could not be started; install agy or set PI_AGY_PATH")
            })?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Antigravity CLI stdin unavailable"))?;
        let output = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("Antigravity CLI stdout unavailable"))?,
        );
        let mut host = Self {
            _dir: dir,
            _child: child,
            input,
            output,
            acp_buffer: Vec::new(),
            mcp_buffer: Vec::new(),
            listener,
            mcp_read: None,
            mcp_write: None,
            session: String::new(),
            next_id: 1,
            prompt_id: None,
            pending: None,
            transcript: Vec::new(),
            tools: ctx.tools.clone(),
            system: ctx.system.clone(),
            refresh: cred.refresh.clone(),
            model: String::new(),
            model_id: String::new(),
            config: Value::Null,
            effort: None,
            touched: Instant::now(),
        };
        let init = host.request("initialize", json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"bridge","title":"Host tool bridge","version":"1"}})).await?;
        host.wait_response(init).await?;
        let cwd = workspace.to_string_lossy().into_owned();
        let system = ctx
            .system
            .iter()
            .map(|s| s.text.as_str())
            .chain([NOTE])
            .collect::<Vec<_>>()
            .join("\n\n");
        let create = host.request("session/new", json!({"cwd":cwd,"mcpServers":[],"_meta":{"antigravity":{"systemPrompt":{"append":system}}}})).await?;
        let response = host.wait_response(create).await?;
        host.config = response["configOptions"].clone();
        host.session = response["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Antigravity CLI did not create a session"))?
            .to_owned();
        Ok(host)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        write_json(
            &mut self.input,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await?;
        Ok(id)
    }

    async fn wait_response(&mut self, id: u64) -> Result<Value> {
        loop {
            match self.next().await? {
                Incoming::Mcp(v) => {
                    if self.mcp_message(v).await?.is_some() {
                        bail!("Antigravity CLI requested a tool during setup");
                    }
                }
                Incoming::Acp(v) if v["id"].as_u64() == Some(id) && v.get("method").is_none() => {
                    if v.get("error").is_some() {
                        bail!("Antigravity CLI rejected an ACP request");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                Incoming::Acp(v) => self.acp_request(&v).await?,
            }
        }
    }

    async fn next(&mut self) -> Result<Incoming> {
        loop {
            tokio::select! {
                result = read_frame(&mut self.output, &mut self.acp_buffer) => {
                    result?;
                    let value = serde_json::from_slice(&std::mem::take(&mut self.acp_buffer)).map_err(|_| anyhow!("Antigravity CLI returned invalid ACP data"))?;
                    return Ok(Incoming::Acp(value));
                },
                accepted = self.listener.accept(), if self.mcp_read.is_none() => {
                    let (socket, _) = accepted?;
                    let (read, write) = socket.into_split();
                    self.mcp_read = Some(BufReader::new(read));
                    self.mcp_write = Some(write);
                },
                result = async { read_frame(self.mcp_read.as_mut().unwrap(), &mut self.mcp_buffer).await }, if self.mcp_read.is_some() => {
                    result?;
                    let value = serde_json::from_slice(&std::mem::take(&mut self.mcp_buffer)).map_err(|_| anyhow!("Antigravity CLI returned invalid MCP data"))?;
                    return Ok(Incoming::Mcp(value));
                }
            }
        }
    }

    async fn acp_request(&mut self, v: &Value) -> Result<()> {
        if let (Some(id), Some(method)) = (v.get("id"), v["method"].as_str()) {
            let response = if method == "session/request_permission" {
                json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
            } else {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not supported"}})
            };
            write_json(&mut self.input, &response).await?;
        }
        Ok(())
    }

    async fn mcp_message(&mut self, v: Value) -> Result<Option<(Value, String, Value)>> {
        let Some(id) = v.get("id").cloned() else {
            return Ok(None);
        };
        if !(id.is_string() || id.is_number()) {
            bail!("Invalid MCP request id");
        }
        let method = v["method"].as_str().unwrap_or("");
        let response = match method {
            "initialize" => {
                json!({"protocolVersion":v["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),"capabilities":{"tools":{}},"serverInfo":{"name":"tools","version":"1.0.0"}})
            }
            "ping" => json!({}),
            "tools/list" => {
                json!({"tools": self.tools.iter().map(|t| json!({"name":t.name,"description":t.description,"inputSchema":t.parameters})).collect::<Vec<_>>()})
            }
            "tools/call" => {
                let name = v["params"]["name"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Invalid MCP tool name"))?;
                let tool = self
                    .tools
                    .iter()
                    .find(|t| t.name == name)
                    .ok_or_else(|| anyhow!("Antigravity CLI requested an unknown tool"))?;
                if let Some(id) =
                    v["params"]["_meta"]["antigravity.google/conversation_id"].as_str()
                    && id != self.session
                {
                    bail!("Antigravity CLI tool belongs to another session");
                }
                let args = v["params"].get("arguments").cloned().unwrap_or(json!({}));
                let validator = jsonschema::validator_for(&tool.parameters)
                    .map_err(|_| anyhow!("Invalid tool schema"))?;
                if !args.is_object() || !validator.is_valid(&args) {
                    self.mcp_reply(json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"Tool arguments do not match the schema"}],"isError":true}})).await?;
                    return Ok(None);
                }
                return Ok(Some((id, name.to_owned(), args)));
            }
            _ => {
                self.mcp_reply(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})).await?;
                return Ok(None);
            }
        };
        self.mcp_reply(json!({"jsonrpc":"2.0","id":id,"result":response}))
            .await?;
        Ok(None)
    }
    async fn mcp_reply(&mut self, value: Value) -> Result<()> {
        write_json(
            self.mcp_write
                .as_mut()
                .ok_or_else(|| anyhow!("Antigravity CLI tool connection unavailable"))?,
            &value,
        )
        .await
    }
}

/// `hooks.json` that denies every tool whose name does not start with
/// [`HOST_TOOLS`]. The matcher is Go RE2, which has no lookahead, so it lists the
/// names shorter than the prefix and the names that leave it at some character.
fn hooks() -> Value {
    let mut names = vec![format!(".{{0,{}}}", HOST_TOOLS.len() - 1)];
    names.extend(
        HOST_TOOLS
            .char_indices()
            .map(|(i, c)| format!("{}[^{c}].*", &HOST_TOOLS[..i])),
    );
    let deny = json!({"decision":"deny","reason":"Built-in tools are blocked in this session. Use the mcp_ide-tools_ tools."});
    json!({"ioti-host-tools-only":{"PreToolUse":[{
        "matcher": format!("(?s)^(?:{})$", names.join("|")),
        "hooks": [{"type":"command","command":format!("echo '{deny}'"),"timeout":10}],
    }]}})
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)?;
    Ok(())
}

async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    loop {
        let bytes = reader
            .fill_buf()
            .await
            .map_err(|_| anyhow!("Antigravity CLI connection closed"))?;
        if bytes.is_empty() {
            bail!("Antigravity CLI connection closed");
        }
        let count = bytes
            .iter()
            .position(|&c| c == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        if buffer.len() + count > MAX_FRAME {
            bail!("Antigravity CLI frame exceeded its limit");
        }
        let complete = bytes[count - 1] == b'\n';
        buffer.extend_from_slice(&bytes[..count]);
        reader.consume(count);
        if complete {
            return Ok(());
        }
    }
}

async fn write_json(writer: &mut (impl AsyncWriteExt + Unpin), value: &Value) -> Result<()> {
    let mut data = serde_json::to_vec(value)?;
    data.push(b'\n');
    writer
        .write_all(&data)
        .await
        .map_err(|_| anyhow!("Antigravity CLI connection closed"))?;
    writer
        .flush()
        .await
        .map_err(|_| anyhow!("Antigravity CLI connection closed"))?;
    Ok(())
}
