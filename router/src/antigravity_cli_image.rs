//! Image generation through the Antigravity CLI: a one-shot `agy acp` session whose only tool is
//! agy's built-in `generate_image`, which runs the plan's image model (Nano Banana 3), as omp does
//! (pi-ai `images/antigravity-cli.ts`). The default agent has no `generate_image` since agy 1.5.31 (it
//! hands images to its `image-generator` subagent, which may try up to three times), so the session
//! runs a Markdown agent holding that tool alone: such an agent is billed as `custom_agent`, but the
//! turn is one tool call. agy saves each image into the conversation's brain directory and reports no
//! path over ACP, so the images are read back from there; the whole `--gemini-dir` is a temporary
//! directory removed afterwards.

use super::*;
use crate::{GeneratedImage, ImageRequest, ImageResult};

/// agy's built-in image tool, the only tool the session may run.
const TOOL: &str = "generate_image";
/// The session's agent (`--agent`), installed into `<gemini-dir>/config/agents`.
const AGENT: &str = "ioti-image";
const AGENT_DEFINITION: &str = "---\nname: ioti-image\ndescription: Generates images with generate_image for the host.\nmainAgent: true\nsubagent: false\ntools: [generate_image]\ninheritCustomizations: false\nexcludeDefaultComponents: true\n---\n";

/// Generates `req.count` images; `aspect_ratio` (`W:H`) goes to `generate_image` as is.
pub(crate) async fn generate_image(
    auth: &AuthStore,
    req: &ImageRequest,
    aspect_ratio: Option<String>,
) -> Result<ImageResult> {
    let credential = auth
        .oauth_fresh("antigravity-cli")
        .await?
        .ok_or_else(|| anyhow!("Antigravity CLI requires sign-in in Settings"))?;
    let binary = crate::antigravity_cli_binary::resolve().await?;
    tokio::time::timeout(
        Duration::from_secs(600),
        run(&binary, &credential, &prompt(req, aspect_ratio)),
    )
    .await
    .map_err(|_| anyhow!("Antigravity CLI image request timed out"))?
}

/// The turn's instruction: call `generate_image` with these arguments (omp's
/// `antigravity-cli-request.md`).
pub(super) fn prompt(req: &ImageRequest, aspect_ratio: Option<String>) -> String {
    let mut args = json!({"Prompt": req.prompt, "ImageName": "image"});
    if let Some(ratio) = aspect_ratio {
        args["AspectRatio"] = json!(ratio);
    }
    let times = match req.count.clamp(1, 10) {
        1 => "exactly once".to_owned(),
        n => format!("{n} times, one image per call,"),
    };
    format!(
        "Call `{TOOL}` {times} with these arguments, unchanged. Call no other tool and ask no questions.\n\n{args}"
    )
}

pub(super) async fn run(
    binary: &Path,
    credential: &OAuthCred,
    prompt: &str,
) -> Result<ImageResult> {
    let dir = tempfile::Builder::new().prefix("ioti-agy-").tempdir()?;
    let workspace = stage(dir.path(), credential, &hooks(TOOL, true))?;
    let agents = dir.path().join("config").join("agents");
    std::fs::create_dir(&agents)?;
    write_private(
        &agents.join(format!("{AGENT}.md")),
        AGENT_DEFINITION.as_bytes(),
    )?;
    let mut child = crate::antigravity_cli_binary::command(binary)
        .args(["acp", "--agent", AGENT, "--gemini-dir"])
        .arg(dir.path())
        .arg("--dangerously-skip-permissions")
        .current_dir(&workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            anyhow!("Antigravity CLI could not be started; install agy or set PI_AGY_PATH")
        })?;
    let mut acp = Acp {
        input: child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Antigravity CLI stdin unavailable"))?,
        output: BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("Antigravity CLI stdout unavailable"))?,
        ),
        buffer: Vec::new(),
        next_id: 1,
        reply: String::new(),
    };
    acp.call("initialize", json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"image","title":"Host image generation","version":"1"}})).await?;
    let session = acp
        .call(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await?["sessionId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Antigravity CLI did not create a session"))?
        .to_owned();
    acp.call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": prompt}]}),
    )
    .await?;
    let images = read_images(
        &dir.path()
            .join("antigravity-cli")
            .join("brain")
            .join(&session),
    )?;
    let reply = acp.reply.trim();
    Ok(ImageResult {
        images,
        text: (!reply.is_empty()).then(|| reply.to_owned()),
        ..Default::default()
    })
}

/// The ACP side of the session: requests out, the agent's text collected on the way.
struct Acp {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    buffer: Vec<u8>,
    next_id: u64,
    reply: String,
}

impl Acp {
    /// Sends `method` and returns its result. Permission requests are cancelled (every tool runs
    /// without asking), other agent requests refused.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        write_json(
            &mut self.input,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await?;
        loop {
            read_frame(&mut self.output, &mut self.buffer).await?;
            let v: Value = serde_json::from_slice(&std::mem::take(&mut self.buffer))
                .map_err(|_| anyhow!("Antigravity CLI returned invalid ACP data"))?;
            match (v.get("id"), v["method"].as_str()) {
                (Some(rid), None) if rid.as_u64() == Some(id) => {
                    if let Some(error) = v.get("error") {
                        bail!(
                            "Antigravity CLI rejected {method}: {}",
                            error["message"].as_str().unwrap_or("no detail")
                        );
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                (Some(rid), Some(request)) => {
                    let response = if request == "session/request_permission" {
                        json!({"jsonrpc":"2.0","id":rid,"result":{"outcome":{"outcome":"cancelled"}}})
                    } else {
                        json!({"jsonrpc":"2.0","id":rid,"error":{"code":-32601,"message":"Method not supported"}})
                    };
                    write_json(&mut self.input, &response).await?;
                }
                (None, Some("session/update")) => {
                    let update = &v["params"]["update"];
                    if update["sessionUpdate"] == "agent_message_chunk"
                        && let Some(text) = update["content"]["text"].as_str()
                    {
                        self.reply.push_str(text);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The images in `dir` in file-name order; other files (agy's notes) are skipped.
fn read_images(dir: &Path) -> Result<Vec<GeneratedImage>> {
    let mut paths = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file())
            .collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    paths.sort();
    let mut images = Vec::new();
    for path in paths {
        let data = std::fs::read(&path)?;
        if let Some(mime) = crate::sniff_image(&data) {
            images.push(GeneratedImage {
                mime_type: mime.into(),
                data,
            });
        }
    }
    Ok(images)
}
