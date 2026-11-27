use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::auth::testutil::serve;

fn leak(path: PathBuf, url: String) -> &'static Resolver {
    Box::leak(Box::new(Resolver::new(path, url)))
}

async fn settle(r: &Resolver) {
    for _ in 0..200 {
        if !r.refreshing.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("refresh did not finish");
}

fn write(path: &Path, version: &str, checked_at: i64) {
    let rec = Record {
        version: version.into(),
        checked_at,
    };
    std::fs::write(path, serde_json::to_vec(&rec).unwrap()).unwrap();
}

async fn npm(
    status: u16,
    body: &'static str,
) -> (
    String,
    Arc<std::sync::Mutex<Vec<crate::auth::testutil::Recorded>>>,
) {
    let (base, log) = serve(Arc::new(move |_| {
        (status, "application/json".into(), body.into())
    }))
    .await;
    (format!("{base}/@openai/codex/latest"), log)
}

#[test]
fn semver_and_floor() {
    assert_eq!(parse_semver("0.170.2"), Some([0, 170, 2]));
    for bad in [
        "0.170",
        "0.170.0-alpha.1",
        "v0.170.0",
        "0..1",
        "0.1.2.3",
        "",
    ] {
        assert_eq!(parse_semver(bad), None, "{bad}");
    }
    assert_eq!(newer_of(Some("0.170.0")), "0.170.0");
    assert_eq!(newer_of(Some("1.0.0")), "1.0.0");
    assert_eq!(newer_of(Some("0.168.9")), CLIENT_VERSION);
    assert_eq!(newer_of(Some(CLIENT_VERSION)), CLIENT_VERSION);
    assert_eq!(newer_of(Some("0.200.0-alpha.1")), CLIENT_VERSION);
    assert_eq!(newer_of(None), CLIENT_VERSION);
}

#[test]
fn without_init_the_pin_is_used() {
    // Nothing in the test binary calls `init`.
    if std::env::var(ENV_OVERRIDE).is_err() {
        assert_eq!(client_version(), CLIENT_VERSION);
    }
}

#[tokio::test]
async fn no_record_fetches_in_background_and_writes_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RECORD_FILE);
    let (url, log) = npm(200, r#"{"name":"@openai/codex","version":"0.171.0"}"#).await;
    let r = leak(path.clone(), url);
    // The first read does not wait for the fetch.
    assert_eq!(r.get(now_ms()), CLIENT_VERSION);
    settle(r).await;
    assert_eq!(r.get(now_ms()), "0.171.0");
    let rec = read_record(&path).unwrap();
    assert_eq!(rec.version, "0.171.0");
    assert!(now_ms() - rec.checked_at < 60_000);
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].path, "/@openai/codex/latest");
    assert!(log[0].headers.contains("accept: application/json"));
}

#[tokio::test]
async fn fresh_record_is_used_without_fetching() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RECORD_FILE);
    write(&path, "0.180.0", now_ms() - 1000);
    let (url, log) = npm(200, r#"{"version":"0.190.0"}"#).await;
    let r = leak(path, url);
    assert_eq!(r.get(now_ms()), "0.180.0");
    settle(r).await;
    assert_eq!(r.get(now_ms()), "0.180.0");
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stale_record_serves_old_value_then_refreshes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RECORD_FILE);
    let stale = now_ms() - REFRESH_INTERVAL.as_millis() as i64 - 1;
    write(&path, "0.180.0", stale);
    let (url, log) = npm(200, r#"{"version":"0.190.0"}"#).await;
    let r = leak(path.clone(), url);
    assert_eq!(r.get(now_ms()), "0.180.0");
    // Concurrent reads while the fetch runs start no second fetch.
    assert_eq!(r.get(now_ms()), "0.180.0");
    settle(r).await;
    assert_eq!(r.get(now_ms()), "0.190.0");
    assert_eq!(read_record(&path).unwrap().version, "0.190.0");
    assert_eq!(log.lock().unwrap().len(), 1);
    // The next interval fetches again.
    let later = now_ms() + REFRESH_INTERVAL.as_millis() as i64 + 1;
    r.get(later);
    settle(r).await;
    assert_eq!(log.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failed_fetch_keeps_the_record_and_waits_an_interval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RECORD_FILE);
    let stale = now_ms() - REFRESH_INTERVAL.as_millis() as i64 - 1;
    write(&path, "0.180.0", stale);
    let (url, log) = npm(503, "{}").await;
    let r = leak(path.clone(), url);
    assert_eq!(r.get(now_ms()), "0.180.0");
    settle(r).await;
    assert_eq!(r.get(now_ms()), "0.180.0");
    settle(r).await;
    assert_eq!(log.lock().unwrap().len(), 1);
    assert_eq!(read_record(&path).unwrap().checked_at, stale);
}

#[tokio::test]
async fn bad_payload_or_offline_falls_back_to_the_pin() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _log) = npm(200, r#"{"version":"0.200.0-alpha.3"}"#).await;
    let r = leak(dir.path().join(RECORD_FILE), url);
    r.get(now_ms());
    settle(r).await;
    assert_eq!(r.get(now_ms()), CLIENT_VERSION);
    assert!(read_record(&dir.path().join(RECORD_FILE)).is_none());

    // Nothing listens on port 9: connection refused.
    let r = leak(dir.path().join("other.json"), "http://127.0.0.1:9/x".into());
    r.get(now_ms());
    settle(r).await;
    assert_eq!(r.get(now_ms()), CLIENT_VERSION);
}

#[test]
fn record_below_pin_or_corrupt_uses_the_pin_without_a_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RECORD_FILE);
    write(&path, "0.100.0", 0);
    // Stale, but no tokio runtime: no fetch, no panic.
    let r = leak(path.clone(), "http://127.0.0.1:9/x".into());
    assert_eq!(r.get(now_ms()), CLIENT_VERSION);
    assert!(!r.refreshing.load(Ordering::Acquire));

    std::fs::write(&path, "not json").unwrap();
    let r = leak(path, "http://127.0.0.1:9/x".into());
    assert_eq!(r.get(now_ms()), CLIENT_VERSION);
}
