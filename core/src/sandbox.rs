//! OWNER: Core. Execution backend of the `bash` tool: the host (the default) or a throwaway rootless podman container.
//!
//! Setting `sandbox` (JSON object in `settings`; every field optional, see [`Config`]). Unset means the host.
//! The container gets no network, capped memory/CPU/processes, a read-only root, a tmpfs `/tmp`, no
//! capabilities, the tool's working directory bind-mounted (writable) at [`WORKDIR`], and, unless
//! [`Config::home_volume`] is off, a named podman volume as `HOME` at [`HOME_DIR`] so installed tools and caches
//! (`uv`, pip packages) survive between runs. Besides those, only the extra [`Mount`]s the caller passes to
//! [`run_args_with`] are mounted (the `bash` tool picks a few data dir subdirectories); nothing else of the host
//! (home, credentials, the data dir as a whole) is.
//! Each run is `--rm` and named; [`Guard`] force-removes the container whenever the run ends (finished, timed out,
//! cancelled, or the future dropped). The home volume outlives the containers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::Core;

pub const KEY: &str = "sandbox";
/// Where the working directory appears inside the container.
pub const WORKDIR: &str = "/work";
/// `HOME` inside the container when [`Config::home_volume`] is set.
pub const HOME_DIR: &str = "/home/sandbox";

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
    /// `--memory`, e.g. "8g".
    pub memory: String,
    /// `--cpus`.
    pub cpus: String,
    /// `--pids-limit`.
    pub pids: u32,
    /// Named podman volume mounted as `HOME` at [`HOME_DIR`]; `None` or blank = `HOME=/tmp`, nothing kept.
    pub home_volume: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: Backend::Host,
            podman: "podman".into(),
            image: "localhost/ioti-sandbox:latest".into(),
            network: false,
            memory: "8g".into(),
            cpus: "1".into(),
            pids: 256,
            home_volume: Some("ioti-sandbox-home".into()),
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

/// A host directory bind-mounted into the container besides the working directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub host: PathBuf,
    pub container: &'static str,
    pub writable: bool,
}

/// Arguments of `podman` (without the program) that run `command` with `bash -c` in a new container `name`.
/// `cwd` must be absolute.
pub fn run_args(cfg: &Config, cwd: &Path, name: &str, command: &str) -> Vec<String> {
    run_args_with(cfg, cwd, name, command, &[])
}

/// [`run_args`] that also bind-mounts each of `extra`.
pub fn run_args_with(
    cfg: &Config,
    cwd: &Path,
    name: &str,
    command: &str,
    extra: &[Mount],
) -> Vec<String> {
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
    match cfg
        .home_volume
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(vol) => {
            push(format!("--volume={vol}:{HOME_DIR}:rw"));
            push(format!("--env=HOME={HOME_DIR}"));
            // `~/.local/bin` is where `uv`, `pip install --user` and the like put their commands.
            push(format!(
                "--env=PATH={HOME_DIR}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            ));
        }
        None => push("--env=HOME=/tmp".into()),
    }
    push(format!("--volume={}:{WORKDIR}:rw", cwd.display()));
    for m in extra {
        push(format!(
            "--volume={}:{}:{}",
            m.host.display(),
            m.container,
            if m.writable { "rw" } else { "ro" }
        ));
    }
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
        assert_eq!(
            Config::default().home_volume.as_deref(),
            Some("ioti-sandbox-home")
        );
        let c: Config = serde_json::from_str(r#"{"backend":"podman","pids":8}"#).unwrap();
        assert_eq!(c.backend, Backend::Podman);
        assert_eq!(c.pids, 8);
        assert_eq!(c.memory, "8g");
        assert_eq!(c.home_volume.as_deref(), Some("ioti-sandbox-home"));
    }

    #[test]
    fn run_args_confine() {
        let a = run_args(&Config::default(), Path::new("/data/ws"), "n1", "echo hi");
        let has = |s: &str| a.iter().any(|x| x == s);
        for s in [
            "--rm",
            "--read-only",
            "--network=none",
            "--memory=8g",
            "--cpus=1",
            "--pids-limit=256",
            "--cap-drop=all",
            "--volume=/data/ws:/work:rw",
            "--volume=ioti-sandbox-home:/home/sandbox:rw",
            "--env=HOME=/home/sandbox",
            "--env=PATH=/home/sandbox/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "--workdir=/work",
            "localhost/ioti-sandbox:latest",
        ] {
            assert!(has(s), "{s} in {a:?}");
        }
        assert_eq!(a.iter().filter(|x| x.starts_with("--volume")).count(), 2);
        assert!(!a.iter().any(|x| x == "--env=HOME=/tmp"));
        assert_eq!(&a[a.len() - 3..], ["bash", "-c", "echo hi"]);
        let net = Config {
            network: true,
            ..Config::default()
        };
        assert!(!run_args(&net, Path::new("/w"), "n", "x").contains(&"--network=none".to_string()));
    }

    #[test]
    fn home_volume_custom_name() {
        let c: Config = serde_json::from_str(r#"{"home_volume":" my-home "}"#).unwrap();
        let a = run_args(&c, Path::new("/w"), "n", "x");
        assert!(
            a.contains(&"--volume=my-home:/home/sandbox:rw".to_string()),
            "{a:?}"
        );
        assert!(a.contains(&"--env=HOME=/home/sandbox".to_string()));
    }

    #[test]
    fn home_volume_off() {
        for json in [
            r#"{"home_volume":null}"#,
            r#"{"home_volume":""}"#,
            r#"{"home_volume":"  "}"#,
        ] {
            let c: Config = serde_json::from_str(json).unwrap();
            let a = run_args(&c, Path::new("/w"), "n", "x");
            assert!(a.contains(&"--env=HOME=/tmp".to_string()), "{json}: {a:?}");
            assert!(!a.iter().any(|x| x.contains(HOME_DIR)), "{json}: {a:?}");
            assert_eq!(a.iter().filter(|x| x.starts_with("--volume")).count(), 1);
        }
    }

    #[test]
    fn run_args_with_extra_mounts() {
        let extra = [
            Mount {
                host: "/d/skills".into(),
                container: "/skills",
                writable: true,
            },
            Mount {
                host: "/d/tool-outputs/3".into(),
                container: "/tool-outputs",
                writable: false,
            },
        ];
        let a = run_args_with(&Config::default(), Path::new("/w"), "n", "x", &extra);
        assert!(
            a.contains(&"--volume=/d/skills:/skills:rw".to_string()),
            "{a:?}"
        );
        assert!(
            a.contains(&"--volume=/d/tool-outputs/3:/tool-outputs:ro".to_string()),
            "{a:?}"
        );
        assert_eq!(a.iter().filter(|x| x.starts_with("--volume")).count(), 4);
        assert_eq!(&a[a.len() - 3..], ["bash", "-c", "x"]);
    }
}
