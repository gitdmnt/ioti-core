//! Shared scraper helpers (omp `web/scrapers/utils.ts`): platform-probe memo, binary download,
//! document conversion.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::web::http::{Aborted, LoadPageResult, MAX_BYTES, cancellable, client};
use crate::web::markit;

/// Whether an HTTP status settles "is this origin platform X?". Transport failures, auth/bot
/// walls, timeouts, rate limits and server errors may be transient and never settle it.
pub fn is_conclusive_probe_status(status: Option<u16>) -> bool {
    matches!(status, Some(s) if s < 500 && s != 401 && s != 403 && s != 408 && s != 429)
}

/// A failed platform-API request that settles the origin does not run that platform: a
/// conclusive status with a non-JSON body (the site's own HTML 404 page, say).
pub fn is_non_json_api_response(result: &LoadPageResult) -> bool {
    is_conclusive_probe_status(result.status)
        && serde_json::from_str::<serde_json::Value>(&result.content).is_err()
}

const PLATFORM_PROBE_CACHE_LIMIT: usize = 256;
/// How long a negative verdict stands; a transient non-JSON error page must not disable a host for good.
const NEGATIVE_VERDICT_TTL: Duration = Duration::from_secs(10 * 60);
/// Origin → (verdict, expiry); positive verdicts never expire.
type Verdicts = HashMap<String, (bool, Option<Instant>)>;

/// Bounded per-origin memo of platform-detection verdicts, negatives expiring after ten minutes.
/// Concurrent first lookups may probe twice; the later verdict wins.
pub struct PlatformProbeCache {
    verdicts: Mutex<Option<Verdicts>>,
}

impl PlatformProbeCache {
    pub const fn new() -> Self {
        Self {
            verdicts: Mutex::new(None),
        }
    }

    pub fn get(&self, origin: &str) -> Option<bool> {
        let mut guard = self.verdicts.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        match map.get(origin) {
            Some((v, None)) => Some(*v),
            Some((v, Some(exp))) if Instant::now() < *exp => Some(*v),
            Some(_) => {
                map.remove(origin);
                None
            }
            None => None,
        }
    }

    /// Memoized verdict, or run `probe` for `origin`. `Ok(None)` from the probe is inconclusive:
    /// callers see `false` and the next lookup probes again.
    pub async fn resolve<F>(&self, origin: &str, probe: F) -> Result<bool, Aborted>
    where
        F: Future<Output = Result<Option<bool>, Aborted>>,
    {
        if let Some(v) = self.get(origin) {
            return Ok(v);
        }
        match probe.await? {
            Some(v) => {
                self.record(origin, v);
                Ok(v)
            }
            None => Ok(false),
        }
    }

    /// Memoize a verdict learned from a regular request to `origin`.
    pub fn record(&self, origin: &str, verdict: bool) {
        let mut guard = self.verdicts.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() >= PLATFORM_PROBE_CACHE_LIMIT && !map.contains_key(origin) {
            // ponytail: arbitrary eviction instead of LRU; the memo only saves probes.
            if let Some(k) = map.keys().next().cloned() {
                map.remove(&k);
            }
        }
        let exp = (!verdict).then(|| Instant::now() + NEGATIVE_VERDICT_TTL);
        map.insert(origin.to_string(), (verdict, exp));
    }
}

impl Default for PlatformProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

/// A downloaded binary body.
pub struct BinaryFetch {
    pub bytes: Vec<u8>,
    pub content_disposition: Option<String>,
    /// Full Content-Type header, including charset.
    pub content_type: Option<String>,
}

/// Download `url` as bytes (≤ `MAX_BYTES`). `Ok(Err(msg))` on HTTP/transport failure.
pub async fn fetch_binary(
    url: &str,
    timeout: f64,
    cancel: &CancellationToken,
) -> Result<Result<BinaryFetch, String>, Aborted> {
    let deadline = Duration::from_secs_f64(timeout.max(0.001));
    if crate::web::guard::active()
        && let Err(e) = crate::web::guard::check_str(url)
    {
        return Ok(Err(e.to_string()));
    }
    let work = async {
        let response = client()
            .get(url)
            .header("user-agent", "Mozilla/5.0 (compatible; TextBot/1.0)")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let header = |n: &str| {
            response
                .headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let content_disposition = header("content-disposition");
        let content_type = header("content-type");
        if let Some(size) = header("content-length").and_then(|s| s.parse::<usize>().ok())
            && size > MAX_BYTES
        {
            return Err(format!("content-length {size} exceeds {MAX_BYTES}"));
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err(format!("response exceeds {MAX_BYTES} bytes"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(BinaryFetch {
            bytes,
            content_disposition,
            content_type,
        })
    };
    match cancellable(cancel, tokio::time::timeout(deadline, work)).await? {
        Ok(r) => Ok(r),
        Err(_) => Ok(Err("aborted".into())),
    }
}

/// Convert a document (pdf, docx, pptx, xlsx, epub) to markdown, bounded by `timeout` seconds.
pub async fn convert_with_markit(
    bytes: &[u8],
    extension: &str,
    timeout: f64,
    cancel: &CancellationToken,
) -> Result<markit::MarkitResult, Aborted> {
    let deadline = Duration::from_secs_f64(timeout.max(0.001));
    match tokio::time::timeout(deadline, markit::convert_bytes(bytes, extension, cancel)).await {
        Ok(r) => r,
        Err(_) => Ok(markit::MarkitResult {
            content: String::new(),
            ok: false,
            error: Some("Conversion timed out".into()),
        }),
    }
}
