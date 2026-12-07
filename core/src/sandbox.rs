//! OWNER: Core. Execution backend of the `bash` tool: the host (the default) or a throwaway rootless podman container.
//!
//! Setting `sandbox` (JSON object in `settings`; every field optional, see [`Config`]). Unset means the host.
//! The container gets no network, capped memory/CPU/processes, a read-only root, a tmpfs `/tmp`, no
//! capabilities, and only the tool's working directory bind-mounted (writable) at [`WORKDIR`]. Nothing else of the
//! host (home, credentials, the data dir) is mounted. Each run is `--rm` and named; [`Guard`] force-removes the
//! container whenever the run ends (finished, timed out, cancelled, or the future dropped).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::Core;

pub const KEY: &str = "sandbox";
/// Where the working directory appears inside the container.
pub const WORKDIR: &str = "/work";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Host,
    Podman,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend: Backend,
    /// The podman executable.
    pub podman: String,
    /// Image built from `containers/sandbox/Containerfile`.
    pub image: String,
    /// `false` = `--network=none`.
    pub network: bool,
    /// `--memory`, e.g. "512m".
    pub memory: String,
    /// `--cpus`.
    pub cpus: String,
    /// `--pids-limit`.
    pub pids: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: Backend::Host,
            podman: "podman".into(),
            image: "localhost/ioti-sandbox:latest".into(),
            network: false,
            memory: "512m".into(),
            cpus: "1".into(),
            pids: 256,
        }
    }
}

impl Config {
    /// The setting [`KEY`]; the default (host) when unset or unreadable.
    pub fn load(core: &Core) -> Self {
        core.db
            .setting::<Config>(KEY)
            .ok()
            .flatten()
            .unwrap_or_default()
    }
}

/// A fresh container name.
pub fn new_name() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!(
        "ioti-sbox-{}-{t}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Arguments of `podman` (without the program) that run `command` with `bash -c` in a new container `name`.
/// `cwd` must be absolute.
pub fn run_args(cfg: &Config, cwd: &Path, name: &str, command: &str) -> Vec<String> {
    let mut a: Vec<String> = ["run", "--rm", "--name", name, "--read-only"]
        .map(String::from)
        .into();
    let mut push = |s: String| a.push(s);
    push(
        if cfg.network {
            "--network=private"
        } else {
            "--network=none"
        }
        .into(),
    );
    push(format!("--memory={}", cfg.memory));
    push(format!("--memory-swap={}", cfg.memory));
    push(format!("--cpus={}", cfg.cpus));
    push(format!("--pids-limit={}", cfg.pids));
    push("--cap-drop=all".into());
    push("--security-opt=no-new-privileges".into());
    // The container user is the host user, so files written to the mount are the caller's own.
    push("--userns=keep-id".into());
    push("--tmpfs=/tmp:rw,nosuid,size=256m".into());
    push("--env=HOME=/tmp".into());
    push(format!("--volume={}:{WORKDIR}:rw", cwd.display()));
    push(format!("--workdir={WORKDIR}"));
    push(cfg.image.clone());
    push("bash".into());
    push("-c".into());
    push(command.into());
    a
}

/// Force-removes the container when dropped (`rm -f --ignore`: fine when `--rm` already did it).
pub struct Guard {
    pub podman: String,
    pub name: String,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = ioti_platform::process::command(&self.podman)
            .args(["rm", "-f", "-t", "0", "--ignore", &self.name])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_host() {
        assert_eq!(Config::default().backend, Backend::Host);
        let c: Config = serde_json::from_str(r#"{"backend":"podman","pids":8}"#).unwrap();
        assert_eq!(c.backend, Backend::Podman);
        assert_eq!(c.pids, 8);
        assert_eq!(c.memory, "512m");
    }

    #[test]
    fn run_args_confine() {
        let a = run_args(&Config::default(), Path::new("/data/ws"), "n1", "echo hi");
        let has = |s: &str| a.iter().any(|x| x == s);
        for s in [
            "--rm",
            "--read-only",
            "--network=none",
            "--memory=512m",
            "--cpus=1",
            "--pids-limit=256",
            "--cap-drop=all",
            "--volume=/data/ws:/work:rw",
            "--workdir=/work",
            "localhost/ioti-sandbox:latest",
        ] {
            assert!(has(s), "{s} in {a:?}");
        }
        assert_eq!(a.iter().filter(|x| x.starts_with("--volume")).count(), 1);
        assert_eq!(&a[a.len() - 3..], ["bash", "-c", "echo hi"]);
        let net = Config {
            network: true,
            ..Config::default()
        };
        assert!(!run_args(&net, Path::new("/w"), "n", "x").contains(&"--network=none".to_string()));
    }
}
