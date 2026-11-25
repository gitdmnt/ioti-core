//! bash.

use std::process::Stdio;
use std::time::Duration;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 1_200;

pub struct Bash;

#[derive(Deserialize)]
struct Args {
    command: String,
    timeout: Option<u64>,
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "Shell command, run with `bash -c` in the working directory." },
            "timeout": { "type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_S, "description": "Seconds before the command is killed. Default 120." }
        },
        "required": ["command"]
    })
}

impl Tool for Bash {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "bash".into(),
            description: "Run a shell command in the working directory and return stdout, stderr and the exit code. \
                Use it for builds, tests, git and other CLIs; prefer `read`/`grep`/`glob`/`edit` for files. \
                No stdin: commands must not prompt. The whole process group is killed on timeout or cancel."
                .into(),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: Args = match parse("bash", args, &schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let timeout = a
                .timeout
                .unwrap_or(DEFAULT_TIMEOUT_S)
                .clamp(1, MAX_TIMEOUT_S);
            let mut cmd = tokio::process::Command::new("bash");
            cmd.arg("-c")
                .arg(&a.command)
                .current_dir(&cx.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            cmd.process_group(0);
            let child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Cannot start bash: {e}. Check that bash is installed and the working directory exists."
                    ));
                }
            };
            let pid = child.id();
            let out = tokio::select! {
                out = child.wait_with_output() => out,
                _ = tokio::time::sleep(Duration::from_secs(timeout)) => {
                    kill_group(pid);
                    return ToolOutput::error(format!(
                        "Command timed out after {timeout}s and was killed. Pass a larger `timeout` (max {MAX_TIMEOUT_S}) \
                         or split the work into shorter commands."
                    ));
                }
                _ = cx.cancel.cancelled() => {
                    kill_group(pid);
                    return ToolOutput::error("Command killed: the turn was cancelled.");
                }
            };
            let out = match out {
                Ok(o) => o,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Failed while waiting for the command: {e}. Try running it again."
                    ));
                }
            };
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[stderr]\n");
                text.push_str(&stderr);
            }
            let ok = out.status.success();
            match out.status.code() {
                Some(0) => {}
                Some(code) => text.push_str(&format!("\n[exit code {code}]")),
                None => text.push_str("\n[killed by signal]"),
            }
            if text.is_empty() {
                text = "(no output)".into();
            }
            ToolOutput {
                content: vec![router::Content::Text { text }],
                is_error: !ok,
            }
        })
    }
}

/// Kills the command's process group (bash and everything it spawned).
fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // EPERM/ESRCH just means the group is already gone.
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    let _ = pid;
}
