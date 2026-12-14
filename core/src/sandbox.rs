//! OWNER: Core. Execution backend of the `bash` tool: the host (the default) or a throwaway rootless podman container.
//!
//! Setting `sandbox` (JSON object in `settings`; every field optional, see [`Config`]). Unset means the host.
//! The container gets no network (`network`: `none`, `public` or `unrestricted`), capped memory/CPU/processes, a read-only root, a tmpfs `/tmp`, no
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

/// Network access of the container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// `--network=none`: fully offline.
    #[default]
    None,
    /// Internet only: the entry script blocks private, loopback, link-local and CGNAT ranges (see [`BLOCKED_CIDRS`]).
    Public,
    /// `--network=private`: no restriction.
    Unrestricted,
}

impl<'de> Deserialize<'de> for Network {
    /// Accepts the strings `none`/`public`/`unrestricted`, and the legacy booleans (`false` = none, `true` = unrestricted).
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Str(String),
        }
        match Raw::deserialize(d)? {
            Raw::Bool(false) => Ok(Network::None),
            Raw::Bool(true) => Ok(Network::Unrestricted),
            Raw::Str(s) => match s.as_str() {
                "none" => Ok(Network::None),
                "public" => Ok(Network::Public),
                "unrestricted" => Ok(Network::Unrestricted),
                o => Err(serde::de::Error::custom(format!(
                    "network must be none, public or unrestricted, not {o:?}"
                ))),
            },
        }
    }
}

/// Destinations blocked in `public` mode (also hard-coded in `containers/sandbox/entrypoint.sh`).
pub const BLOCKED_CIDRS: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "127.0.0.0/8",
    "100.64.0.0/10",
    "::1/128",
    "fc00::/7",
    "fe80::/10",
];

/// Entry script inside the image; used in `public` mode.
pub const ENTRYPOINT: &str = "/usr/local/bin/ioti-sandbox-entry";

/// True for a plain IPv4/IPv6 address or CIDR (hex digits, `.`, `:`, optional `/len`); keeps junk out of the env.
fn valid_cidr(s: &str) -> bool {
    let (addr, len) = match s.split_once('/') {
        Some((a, l)) => (a, Some(l)),
        None => (s, None),
    };
    !addr.is_empty()
        && addr.chars().all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':')
        && (addr.contains('.') || addr.contains(':'))
        && len.is_none_or(|l| !l.is_empty() && l.len() <= 3 && l.chars().all(|c| c.is_ascii_digit()))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend: Backend,
    /// The podman executable.
    pub podman: String,
    /// Image built from `containers/sandbox/Containerfile`.
    pub image: String,
    /// `none` (`--network=none`), `public` (internet only) or `unrestricted` (`--network=private`).
    pub network: Network,
    /// `public` only: CIDRs exempted from the block list (e.g. a local proxy `10.1.2.3/32`).
    pub allow_cidrs: Vec<String>,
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
            network: Network::None,
            allow_cidrs: Vec::new(),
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
        match cfg.network {
            Network::None => "--network=none",
            Network::Public | Network::Unrestricted => "--network=private",
        }
        .into(),
    );
    let public = cfg.network == Network::Public;
    push(format!("--memory={}", cfg.memory));
    push(format!("--memory-swap={}", cfg.memory));
    push(format!("--cpus={}", cfg.cpus));
    push(format!("--pids-limit={}", cfg.pids));
    push("--cap-drop=all".into());
    if public {
        // The entry script needs NET_ADMIN to install the rules, SETUID/SETGID to drop to the caller afterwards.
        push("--cap-add=NET_ADMIN".into());
        push("--cap-add=SETUID".into());
        push("--cap-add=SETGID".into());
        push("--user=0:0".into());
        let allow: Vec<&str> = cfg.allow_cidrs.iter().map(String::as_str).filter(|c| valid_cidr(c)).collect();
        push(format!("--env=IOTI_ALLOW_CIDRS={}", allow.join(",")));
    }
    push("--security-opt=no-new-privileges".into());
    // The container user is the host user, so files written to the mount are the caller's own.
    push("--userns=keep-id".into());
    push("--tmpfs=/tmp:rw,nosuid,size=256m".into());
    push("--env=HOME=/tmp".into());
    push(format!("--volume={}:{WORKDIR}:rw", cwd.display()));
    push(format!("--workdir={WORKDIR}"));
    push(cfg.image.clone());
    if public {
        push(ENTRYPOINT.into());
    }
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
    }

    #[test]
    fn network_modes() {
        let run = |network, allow: &[&str]| {
            let cfg = Config {
                network,
                allow_cidrs: allow.iter().map(|s| s.to_string()).collect(),
                ..Config::default()
            };
            run_args(&cfg, Path::new("/w"), "n", "x")
        };
        let a = run(Network::Unrestricted, &[]);
        assert!(a.contains(&"--network=private".to_string()));
        assert!(!a.iter().any(|x| x.contains("NET_ADMIN") || x == ENTRYPOINT));
        let a = run(Network::Public, &["10.1.2.3/32", "bad;rm", "fd00::1"]);
        assert!(a.contains(&"--network=private".to_string()));
        assert!(a.contains(&"--cap-add=NET_ADMIN".to_string()));
        assert!(a.contains(&"--env=IOTI_ALLOW_CIDRS=10.1.2.3/32,fd00::1".to_string()));
        assert_eq!(&a[a.len() - 4..], [ENTRYPOINT, "bash", "-c", "x"]);
        assert!(a.contains(&"--cap-drop=all".to_string()));
        let a = run(Network::None, &["10.0.0.1"]);
        assert!(a.contains(&"--network=none".to_string()));
        assert!(!a.iter().any(|x| x.contains("NET_ADMIN") || x.contains("ALLOW")));
    }

    #[test]
    fn network_parses_enum_and_legacy_bool() {
        let p = |j: &str| serde_json::from_str::<Config>(j).map(|c| c.network);
        assert_eq!(p(r#"{"network":"public"}"#).unwrap(), Network::Public);
        assert_eq!(p(r#"{"network":true}"#).unwrap(), Network::Unrestricted);
        assert_eq!(p(r#"{"network":false}"#).unwrap(), Network::None);
        assert_eq!(p("{}").unwrap(), Network::None);
        assert!(p(r#"{"network":"lan"}"#).is_err());
    }

    #[test]
    fn cidr_validation() {
        for ok in ["10.0.0.1", "10.0.0.0/8", "fd00::/8", "::1"] {
            assert!(valid_cidr(ok), "{ok}");
        }
        for bad in ["", "/8", "abc", "1.2.3.4/", "1.2.3.4 -j ACCEPT", "1.2.3.4/x"] {
            assert!(!valid_cidr(bad), "{bad}");
        }
    }
}
