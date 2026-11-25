//! Runtime-resolved Codex client version, ported from omp 19.2.1 (`pi-catalog/src/wire/codex-version.ts`).
//!
//! The ChatGPT backend gates `/models` and `/responses` on the client version without rejecting old
//! clients, so a stale pin silently hides new SKUs. The version tracks the `latest` npm dist-tag of
//! `@openai/codex`:
//!
//! - [`init`] names the record file in the app data dir; the first read loads it.
//! - A read finding the record older than [`REFRESH_INTERVAL`] (or missing) starts one background
//!   fetch that rewrites it; reads never wait for it.
//! - The result never drops below the pinned [`CLIENT_VERSION`]; offline, without a record or with a
//!   broken one, the pin is used.
//!
//! `HARNESS_CODEX_CLIENT_VERSION` pins the version explicitly (omp: `PI_AI_CODEX_CLIENT_VERSION`).
//! Without [`init`] (tests, CLI tools) there is no record and no fetch: the pin is used.
//!
//! ponytail: omp keeps the first value for the whole process because it keys its model cache; the
//! router has no such cache and the app runs for days, so a refreshed version is adopted at once and
//! the record is re-checked every interval instead of once per process.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Floor and offline fallback (omp 19.2.1's pin).
pub const CLIENT_VERSION: &str = "0.169.0";
const NPM_LATEST_URL: &str = "https://registry.npmjs.org/@openai/codex/latest";
const REFRESH_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const ENV_OVERRIDE: &str = "HARNESS_CODEX_CLIENT_VERSION";
/// File name inside the app data dir.
pub const RECORD_FILE: &str = "codex-client-version.json";

/// On-disk shape, same as omp's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    version: String,
    /// Unix ms of the last successful fetch.
    checked_at: i64,
}

/// One resolver per record file; the process-wide one lives in [`GLOBAL`].
struct Resolver {
    path: PathBuf,
    url: String,
    /// `None` until the first read loads the record.
    state: Mutex<Option<Loaded>>,
    refreshing: AtomicBool,
}

#[derive(Debug, Clone, PartialEq)]
struct Loaded {
    version: String,
    /// Last fetch attempt (from the record at load); `None` makes the next read fetch.
    checked_at: Option<i64>,
}

static GLOBAL: OnceLock<Resolver> = OnceLock::new();

/// Points the resolver at `<dir>/codex-client-version.json` (the app data dir). Call once at
/// startup; later calls are ignored.
pub fn init(dir: &Path) {
    let _ = GLOBAL.set(Resolver::new(dir.join(RECORD_FILE), NPM_LATEST_URL.into()));
}

/// Version to present on the wire: env override → npm release on record (when newer than the pin)
/// → [`CLIENT_VERSION`]. Never waits on the network.
pub fn client_version() -> String {
    if let Some(v) = std::env::var(ENV_OVERRIDE)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return v;
    }
    match GLOBAL.get() {
        Some(r) => r.get(now_ms()),
        None => CLIENT_VERSION.into(),
    }
}

impl Resolver {
    fn new(path: PathBuf, url: String) -> Self {
        Self {
            path,
            url,
            state: Mutex::new(None),
            refreshing: AtomicBool::new(false),
        }
    }

    /// Current version; starts a background refresh when the record is stale and none is running.
    fn get(&'static self, now: i64) -> String {
        let loaded = self.load();
        if is_stale(loaded.checked_at, now) && !self.refreshing.swap(true, Ordering::AcqRel) {
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => {
                    rt.spawn(async move {
                        self.refresh().await;
                        self.refreshing.store(false, Ordering::Release);
                    });
                }
                Err(_) => self.refreshing.store(false, Ordering::Release),
            }
        }
        loaded.version
    }

    fn load(&self) -> Loaded {
        self.state
            .lock()
            .unwrap()
            .get_or_insert_with(|| {
                let rec = read_record(&self.path);
                Loaded {
                    version: newer_of(rec.as_ref().map(|r| r.version.as_str())),
                    checked_at: rec.map(|r| r.checked_at),
                }
            })
            .clone()
    }

    /// Fetches the latest release, rewrites the record and adopts it. A failure keeps the current
    /// value and record.
    async fn refresh(&self) {
        let Some(version) = fetch_latest(&self.url).await else {
            // ponytail: omp tries once per process; here a failed fetch waits one interval too, so an
            // offline app does not fetch on every request.
            self.adopt(None, now_ms());
            return;
        };
        let rec = Record {
            version,
            checked_at: now_ms(),
        };
        if let Err(e) = write_record(&self.path, &rec) {
            tracing::debug!("codex client version record write failed: {e:#}");
        }
        self.adopt(Some(&rec.version), rec.checked_at);
    }

    fn adopt(&self, version: Option<&str>, checked_at: i64) {
        let mut state = self.state.lock().unwrap();
        let version = match version {
            Some(v) => newer_of(Some(v)),
            None => state
                .as_ref()
                .map(|l| l.version.clone())
                .unwrap_or_else(|| CLIENT_VERSION.into()),
        };
        *state = Some(Loaded {
            version,
            checked_at: Some(checked_at),
        });
    }
}

fn is_stale(checked_at: Option<i64>, now: i64) -> bool {
    checked_at.is_none_or(|t| now - t > REFRESH_INTERVAL.as_millis() as i64)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Plain `x.y.z` only, like omp's `^(\d+)\.(\d+)\.(\d+)$`.
fn parse_semver(v: &str) -> Option<[u64; 3]> {
    let mut it = v.split('.');
    let mut out = [0u64; 3];
    for slot in &mut out {
        let part = it.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    it.next().is_none().then_some(out)
}

/// `candidate` when it is plain `x.y.z` newer than the pin, else the pin.
fn newer_of(candidate: Option<&str>) -> String {
    match (candidate, candidate.and_then(parse_semver)) {
        (Some(c), Some(v)) if Some(v) > parse_semver(CLIENT_VERSION) => c.to_string(),
        _ => CLIENT_VERSION.into(),
    }
}

fn read_record(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Temp file + rename, so a concurrent reader never sees half a record.
fn write_record(path: &Path, rec: &Record) -> std::io::Result<()> {
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec(rec)?)?;
    std::fs::rename(&temp, path)
}

async fn fetch_latest(url: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .ok()?;
    let resp = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .inspect_err(|e| tracing::debug!("codex client version refresh failed: {e}"))
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: serde_json::Value = resp.json().await.ok()?;
    let v = data.get("version")?.as_str()?;
    parse_semver(v).map(|_| v.to_string())
}

#[cfg(test)]
#[path = "codex_version_tests.rs"]
mod tests;
