//! bash.

use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};

/// What a host gives every command `bash` runs on the host (the ioti app's build jobserver, `build_env`): the
/// variables, and a value held until the command is gone. Set once, at start (`set_command_env`).
pub type CommandEnv = fn() -> (Vec<(&'static str, std::ffi::OsString)>, Box<dyn Send>);

static COMMAND_ENV: std::sync::OnceLock<CommandEnv> = std::sync::OnceLock::new();

/// Sets the host's `CommandEnv`; a second call changes nothing.
pub fn set_command_env(env: CommandEnv) {
    let _ = COMMAND_ENV.set(env);
}

/// The trees of every command `bash` ran: the host's to end when it quits (`kill_all`).
static TREES: ioti_platform::process::TreeSet = ioti_platform::process::TreeSet::new();

/// The ids of the trees of `bash` commands that still run, also of ones that ended but left a process in the
/// background (on Unix the ids of their process groups).
pub fn live_trees() -> Vec<u32> {
    TREES.ids()
}

/// Ends what every `bash` command started and left running: TERM, then KILL `grace` later for what is left.
/// Blocks the thread for up to `grace`; for the host to call as it quits.
pub fn kill_all(grace: Duration) {
    TREES.kill_all(grace)
}

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 1_200;
/// How long a timed-out command's output is still read after its tree was killed. Killing the tree closes its
/// pipes, so this is only reached when a process that left the tree (`setsid`) holds them open.
const KILLED_OUTPUT_WAIT: Duration = Duration::from_secs(2);

pub struct Bash;

/// `bash` that follows the `sandbox` setting (read at each call): the host, or a podman container.
pub struct ConfiguredBash {
    pub core: std::sync::Arc<crate::Core>,
}

impl Tool for ConfiguredBash {
    fn def(&self) -> ToolDef {
        Bash.def()
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { run(Some(&self.core), args, cx).await })
    }
}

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
        Box::pin(run(None, args, cx))
    }
}

async fn run(core: Option<&std::sync::Arc<crate::Core>>, args: Value, cx: &ToolCx) -> ToolOutput {
    let a: Args = match parse("bash", args, &schema()) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let timeout = a
        .timeout
        .unwrap_or(DEFAULT_TIMEOUT_S)
        .clamp(1, MAX_TIMEOUT_S);
    // Held until the command is gone, whichever way this future ends.
    let (vars, _held) = match COMMAND_ENV.get() {
        Some(env) => env(),
        None => (Vec::new(), Box::new(()) as Box<dyn Send>),
    };
    let sb = match core {
        Some(core) => crate::sandbox::Config::load(core),
        None => Default::default(),
    };
    let mut guard = None;
    let mut cmd = if sb.backend == crate::sandbox::Backend::Podman {
        let cwd = match ioti_platform::fs::canonicalize(&cx.cwd) {
            Ok(p) => p,
            Err(e) => {
                return ToolOutput::error(format!(
                    "Cannot run in the sandbox: the working directory {} is unusable: {e}.",
                    cx.cwd.display()
                ));
            }
        };
        let name = crate::sandbox::new_name();
        let mut c = ioti_platform::process::async_command(&sb.podman);
        let extra = match core {
            Some(core) => extra_mounts(core, &cwd, cx),
            None => Vec::new(),
        };
        c.args(crate::sandbox::run_args_with(
            &sb, &cwd, &name, &a.command, &extra,
        ));
        guard = Some(crate::sandbox::Guard {
            podman: sb.podman.clone(),
            name,
        });
        c
    } else {
        let mut c = ioti_platform::process::async_command(ioti_platform::process::bash());
        c.envs(vars.iter().map(|(k, v)| (k, v)))
            .arg("-c")
            .arg(&a.command)
            .current_dir(&cx.cwd);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let _guard = guard;
    // A tree of its own, so a timeout or a cancel ends everything the command started; dropping it kills the command.
    let tree = match ioti_platform::process::AsyncTree::spawn(cmd) {
        Ok(c) => c,
        Err(e) => {
            return ToolOutput::error(format!(
                "Cannot start {}: {e}. Check that it is installed and the working directory exists.",
                if _guard.is_some() {
                    sb.podman.as_str()
                } else {
                    "bash"
                }
            ));
        }
    };
    let handle = tree.handle();
    TREES.insert(&handle);
    // Memory is measured on the host only: in the sandbox the command runs in podman's machine, not here.
    let measure = _guard.is_none();
    let peak = AtomicU64::new(0);
    let report = |peak: &AtomicU64| {
        let bytes = peak.load(Ordering::Relaxed);
        if measure && bytes > 0 {
            crate::agent::record_peak_rss(bytes);
        }
    };
    let output = async {
        if measure {
            tree.output_measured(&peak).await
        } else {
            tree.output().await
        }
    };
    tokio::pin!(output);
    let out = tokio::select! {
        out = &mut output => out,
        _ = tokio::time::sleep(Duration::from_secs(timeout)) => {
            handle.kill();
            let out = tokio::time::timeout(KILLED_OUTPUT_WAIT, &mut output).await;
            report(&peak);
            let shown = match out {
                Ok(Ok(o)) => streams(&o),
                _ => "(the output could not be collected)".into(),
            };
            return ToolOutput::error(format!(
                "Command timed out after {timeout}s and was killed. Pass a larger `timeout` (max {MAX_TIMEOUT_S}) \
                 or split the work into shorter commands.\nOutput before the kill:\n{}",
                if shown.is_empty() { "(no output)" } else { &shown }
            ));
        }
        _ = cx.cancel.cancelled() => {
            handle.kill();
            report(&peak);
            return ToolOutput::error("Command killed: the turn was cancelled.");
        }
    };
    report(&peak);
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            return ToolOutput::error(format!(
                "Failed while waiting for the command: {e}. Try running it again."
            ));
        }
    };
    let mut text = streams(&out);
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
        content: vec![ioti_router::Content::Text { text }],
        is_error: !ok,
    }
}

/// What the command wrote: stdout, then stderr after a `[stderr]` line.
fn streams(out: &std::process::Output) -> String {
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&stderr);
    }
    text
}

/// The data dir subdirectories the sandboxed `bash` sees besides `cwd` (already canonical), each only when it is
/// a directory: `skills` and `mcp` writable, `skills-bundled`, the thread's spilled tool outputs and, when `cwd`
/// lies below `<data_dir>/work`, that `work` read-only. Never the data dir itself (DB, `auth.json`, `config.json`).
fn extra_mounts(
    core: &crate::Core,
    cwd: &std::path::Path,
    cx: &ToolCx,
) -> Vec<crate::sandbox::Mount> {
    let canon = |p: std::path::PathBuf| ioti_platform::fs::canonicalize(&p).unwrap_or(p);
    let data_dir = canon(core.data_dir.clone());
    let spill = cx
        .spill_dir
        .clone()
        .unwrap_or_else(|| crate::agent::spill_dir(core, cx.thread_id));
    let work = data_dir.join("work");
    let mut candidates = vec![
        (data_dir.join("skills"), "/skills", true),
        (data_dir.join("mcp"), "/mcp", true),
        (data_dir.join("skills-bundled"), "/skills-bundled", false),
        (canon(spill), "/tool-outputs", false),
    ];
    if cwd != work && cwd.starts_with(&work) {
        candidates.push((work, "/parent-work", false));
    }
    candidates
        .into_iter()
        .filter(|(host, ..)| host.is_dir())
        .map(|(host, container, writable)| crate::sandbox::Mount {
            host,
            container,
            writable,
        })
        .collect()
}

/// `bash` of a task that works in a git worktree: refuses a command that names the project's main checkout,
/// where other tasks and the user work (design-projects 5.3). A plain text match: it stops the usual mistake
/// (`cd <absolute repo path>` copied from the instruction), not a determined one.
pub struct WorktreeBash {
    pub main: std::path::PathBuf,
    pub worktree: std::path::PathBuf,
    /// Where the `sandbox` setting is read from.
    pub core: std::sync::Arc<crate::Core>,
}

/// `command` contains `path` as a whole path (not as the start of a longer name). A Windows path (`C:\a\b`) is
/// also found the other ways a bash command writes it (`C:/a/b`, `C:\\a\\b`, `/c/a/b`), in any letter case.
fn names_path(command: &str, path: &str) -> bool {
    let whole = |text: &str, path: &str| {
        !path.is_empty()
            && text.match_indices(path).any(|(i, _)| {
                let next = text[i + path.len()..].chars().next();
                !next.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
            })
    };
    let drive = match path.as_bytes() {
        [letter, b':'] | [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic() => {
            letter.to_ascii_lowercase() as char
        }
        _ => return whole(command, path.trim_end_matches('/')),
    };
    // Lower case, and one `/` for every run of separators.
    let fold = |text: &str| {
        let mut folded = String::with_capacity(text.len());
        for c in text.chars() {
            if !matches!(c, '/' | '\\') {
                folded.extend(c.to_lowercase());
            } else if !folded.ends_with('/') {
                folded.push('/');
            }
        }
        folded
    };
    let (command, path) = (fold(command), fold(path));
    let path = path.trim_end_matches('/');
    whole(&command, path) || whole(&command, &format!("/{drive}{}", &path[2..]))
}

impl Tool for WorktreeBash {
    fn def(&self) -> ToolDef {
        Bash.def()
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        let main = self.main.to_string_lossy();
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        if names_path(command, &main) {
            let out = ToolOutput::error(format!(
                "Not run: the command names the main checkout {main}. This task works in its worktree {} \
                 (the working directory), which has the same files. Use relative paths.",
                self.worktree.display()
            ));
            return Box::pin(async move { out });
        }
        Box::pin(run(Some(&self.core), args, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{extra_mounts, names_path};
    use crate::sandbox::Mount;

    fn core(dir: &std::path::Path) -> std::sync::Arc<crate::Core> {
        crate::Core::open_in_memory(
            dir.to_path_buf(),
            std::sync::Arc::new(ioti_router::ScriptedLlm::default()),
            std::sync::Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap()
    }

    fn cx(cwd: &std::path::Path) -> crate::agent::ToolCx {
        crate::agent::ToolCx {
            thread_id: 3,
            cwd: cwd.to_path_buf(),
            cancel: tokio_util::sync::CancellationToken::new(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        }
    }

    #[test]
    fn extra_mounts_existing_dirs_only() {
        let tmp = tempfile::tempdir().unwrap();
        let d = ioti_platform::fs::canonicalize(tmp.path()).unwrap();
        let core = core(&d);
        let ws = d.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // Nothing extra exists yet.
        assert_eq!(extra_mounts(&core, &ws, &cx(&ws)), vec![]);
        for sub in ["skills", "mcp", "skills-bundled", "tool-outputs/3"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        let m = extra_mounts(&core, &ws, &cx(&ws));
        let mount = |sub: &str, container, writable| Mount {
            host: d.join(sub),
            container,
            writable,
        };
        assert_eq!(
            m,
            vec![
                mount("skills", "/skills", true),
                mount("mcp", "/mcp", true),
                mount("skills-bundled", "/skills-bundled", false),
                mount("tool-outputs/3", "/tool-outputs", false),
            ]
        );
        let args = crate::sandbox::run_args_with(&Default::default(), &ws, "n", "x", &m);
        for (sub, tail) in [
            ("skills", "/skills:rw"),
            ("mcp", "/mcp:rw"),
            ("skills-bundled", "/skills-bundled:ro"),
            ("tool-outputs/3", "/tool-outputs:ro"),
        ] {
            let want = format!("--volume={}:{tail}", d.join(sub).display());
            assert!(args.contains(&want), "{want} in {args:?}");
        }
        // An explicit spill dir wins over the default one; a missing one is skipped.
        let mut c = cx(&ws);
        c.spill_dir = Some(d.join("elsewhere"));
        assert!(
            !extra_mounts(&core, &ws, &c)
                .iter()
                .any(|m| m.container == "/tool-outputs")
        );
    }

    #[test]
    fn extra_mounts_parent_work() {
        let tmp = tempfile::tempdir().unwrap();
        let d = ioti_platform::fs::canonicalize(tmp.path()).unwrap();
        let core = core(&d);
        let work = d.join("work");
        let task = work.join("tasks").join("12");
        std::fs::create_dir_all(&task).unwrap();
        let parent = |cwd: &std::path::Path| {
            extra_mounts(&core, cwd, &cx(cwd))
                .into_iter()
                .find(|m| m.container == "/parent-work")
        };
        assert_eq!(
            parent(&task),
            Some(Mount {
                host: work.clone(),
                container: "/parent-work",
                writable: false,
            })
        );
        assert_eq!(parent(&work), None);
        assert_eq!(parent(&d), None);
    }

    #[test]
    fn names_path_matches_whole_paths_only() {
        let main = "/Users/u/programs/repo";
        for hit in [
            "cd /Users/u/programs/repo && cargo test",
            "cat /Users/u/programs/repo/src/lib.rs",
            "git -C \"/Users/u/programs/repo\" status",
            "ls /Users/u/programs/repo",
        ] {
            assert!(names_path(hit, main), "{hit}");
            assert!(names_path(hit, "/Users/u/programs/repo/"), "{hit}");
        }
        for miss in [
            "cargo test",
            "ls /Users/u/programs/repo-other",
            "ls /Users/u/programs/repo2/src",
            "cat /Users/u/programs/repo.bak",
            "cd /Users/u/Library/Caches/app/wt/1/2",
        ] {
            assert!(!names_path(miss, main), "{miss}");
        }
    }

    #[test]
    fn names_path_matches_every_form_of_a_windows_path() {
        let main = r"C:\Users\u\programs\repo";
        for hit in [
            r"cd C:\Users\u\programs\repo && cargo test",
            r#"cd "C:\Users\u\programs\repo""#,
            r"cat C:\\Users\\u\\programs\\repo\\src\\lib.rs",
            "cat C:/Users/u/programs/repo/src/lib.rs",
            "git -C c:/users/u/programs/repo status",
            "ls /c/Users/u/programs/repo",
            "ls /mnt/c/Users/u/programs/repo/src",
        ] {
            assert!(names_path(hit, main), "{hit}");
            assert!(names_path(hit, r"C:\Users\u\programs\repo\"), "{hit}");
            assert!(names_path(hit, "c:/Users/u/programs/repo"), "{hit}");
        }
        for miss in [
            "cargo test",
            r"ls C:\Users\u\programs\repo-other",
            "ls C:/Users/u/programs/repo2/src",
            "cat /c/Users/u/programs/repo.bak",
            r"cd D:\Users\u\programs\repo",
            "cd /d/Users/u/programs/repo",
            r"cd C:\Users\u\AppData\Local\app\wt\1\2",
        ] {
            assert!(!names_path(miss, main), "{miss}");
        }
    }
}
