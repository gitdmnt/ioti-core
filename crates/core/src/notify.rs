//! OWNER: StatsNotify. Channels: OS notification + Dock badge (via CoreEvent, rendered by src-tauri) and Discord webhook.
//!
//! Settings (JSON values in `settings`):
//! - `discord_webhook_url`: string
//! - `notify_routes`: `{ "<kind>": ["os", "discord"] }`; kinds missing from the map use the defaults
//! - `escalate_after_min`: number (default 15)
//! - `quota_low_threshold`: used fraction 0..1 (default 0.9)
//! - budgets: see `stats::budgets`

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::OptionalExtension;

use crate::i18n::{self, BudgetScope, Lang, Msg};
use crate::{Core, CoreEvent, Notification, NotificationKind, now_ms};

const DEDUPE_WINDOW_MS: i64 = 60_000;
const DISCORD_ATTEMPTS: u32 = 4;
const TICK: Duration = Duration::from_secs(30);

/// Routes by kind per settings, posts to Discord with retry, emits CoreEvent::Notification, logs delivery.
/// Delivery failures are logged, not returned: a notification must never break the caller's flow.
pub async fn send(core: &Core, n: Notification) -> anyhow::Result<()> {
    let channels = routes(core, n.kind)?;
    deliver(core, &n, kind_str(n.kind), &channels, None).await
}

/// Sends `n` once per `key`: later sends with the same key are dropped until its log rows are deleted.
pub(crate) async fn send_once(core: &Core, n: Notification, key: String) -> anyhow::Result<()> {
    let channels = routes(core, n.kind)?;
    deliver(core, &n, kind_str(n.kind), &channels, Some(key)).await
}

/// Recomputes the needs_input + review issues, queued reports and open answer forms count and emits CoreEvent::Badge.
pub fn refresh_badge(core: &Core) -> anyhow::Result<()> {
    let count: i64 = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT (SELECT COUNT(*) FROM issues WHERE state IN ('needs_input', 'review'))
                  + (SELECT COUNT(*) FROM task_reports WHERE status = 'queued')
                  + (SELECT COUNT(*) FROM user_forms WHERE status = 'open')",
            [],
            |r| r.get(0),
        )?)
    })?;
    core.emit(CoreEvent::Badge {
        count: count as u32,
    });
    Ok(())
}

/// Sends a test message on one channel ("os" | "discord") and returns the delivery error, if any.
pub async fn test_send(core: &Core, channel: &str) -> anyhow::Result<()> {
    let lang = i18n::lang(core);
    let n = Notification {
        kind: NotificationKind::RoutineResult,
        title: Msg::TestTitle.text(lang),
        body: Msg::TestBody.text(lang),
        link: None,
        issue_id: None,
        bot_id: None,
    };
    let ch = match channel {
        "os" => Channel::Os,
        "discord" => Channel::Discord,
        other => anyhow::bail!("unknown channel {other}"),
    };
    deliver(core, &n, "test", &[ch], None).await?;
    let (ok, error): (bool, Option<String>) = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT ok, error FROM notification_log WHERE kind = 'test' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })?;
    if !ok {
        anyhow::bail!("{channel} delivery failed: {}", error.unwrap_or_default());
    }
    Ok(())
}

/// Escalation, budget and quota alert loop.
pub fn start(core: Arc<Core>) {
    tokio::spawn(async move {
        if let Err(e) = refresh_badge(&core) {
            tracing::warn!("badge: {e:#}");
        }
        let mut interval = tokio::time::interval(TICK);
        loop {
            interval.tick().await;
            if let Err(e) = tick(&core).await {
                tracing::warn!("notify tick: {e:#}");
            }
        }
    });
}

/// One pass of the background checks; each alert fires once per period (keyed in notification_log).
pub async fn tick(core: &Core) -> anyhow::Result<()> {
    escalate(core).await?;
    let lang = i18n::lang(core);
    for b in crate::stats::budgets(core)?
        .into_iter()
        .filter(|b| b.exceeded)
    {
        let scope = BudgetScope::from_stats(&b.scope, b.project_id);
        let n = Notification {
            kind: NotificationKind::BudgetExceeded,
            title: Msg::BudgetExceeded(scope).text(lang),
            body: Msg::BudgetSpent {
                spent: b.spent_usd,
                limit: b.limit_usd,
            }
            .text(lang),
            link: Some("harness://stats".into()),
            issue_id: None,
            bot_id: None,
        };
        let key = format!(
            "budget:{}:{}:{}",
            b.scope,
            b.project_id.unwrap_or(0),
            b.period_start
        );
        let channels = routes(core, n.kind)?;
        deliver(core, &n, kind_str(n.kind), &channels, Some(key)).await?;
    }
    let threshold = core
        .db
        .setting::<f64>("quota_low_threshold")?
        .unwrap_or(0.9);
    for q in crate::stats::quota(core)?.into_iter().filter(|q| !q.stale) {
        if let Some((n, key)) = quota_alert(&q, threshold, now_ms(), lang) {
            let channels = routes(core, n.kind)?;
            deliver(core, &n, kind_str(n.kind), &channels, Some(key)).await?;
        }
    }
    Ok(())
}

/// The alert for one live quota window: exhausted (refusing requests) over low, once per window
/// period. The dedupe key rounds resets_at to the hour, since the usage endpoint and the response
/// headers report the same reset a few seconds apart.
pub(crate) fn quota_alert(
    q: &crate::stats::QuotaStatus,
    low_threshold: f64,
    now: i64,
    lang: Lang,
) -> Option<(Notification, String)> {
    let period = q.resets_at.map_or(0, |r| (r + 1_800_000) / 3_600_000);
    let resets = match q.resets_at {
        Some(r) if r > now => Some((i18n::wait(lang, r - now), router::quota::fmt_iso(r))),
        _ => None,
    };
    let (provider, window) = (q.provider.as_str(), q.window.as_str());
    let (kind, title, tag) = if q.limited {
        (
            NotificationKind::QuotaExhausted,
            Msg::QuotaExhausted { provider, window }.text(lang),
            "quota_exhausted",
        )
    } else if q.used_fraction >= low_threshold {
        (
            NotificationKind::QuotaLow,
            Msg::QuotaLow { provider, window }.text(lang),
            "quota",
        )
    } else {
        return None;
    };
    let body = Msg::QuotaUsed {
        pct: q.used_fraction * 100.0,
        resets: resets.as_ref().map(|(w, at)| (w.as_str(), at.as_str())),
    }
    .text(lang);
    let n = Notification {
        kind,
        title,
        body,
        link: Some("harness://stats".into()),
        issue_id: None,
        bot_id: None,
    };
    Some((n, format!("{tag}:{}:{}:{period}", q.provider, q.window)))
}

/// A turn started waiting for a usage limit (`limits.rs`). Shares the dedupe key of `quota_alert`'s
/// exhausted alert, so a window that stops several turns (or that the alert loop saw first) notifies once.
pub(crate) async fn limit_wait(core: &Core, w: &crate::limits::LimitWait) -> anyhow::Result<()> {
    let lang = i18n::lang(core);
    let now = now_ms();
    let resumes = w
        .resets_at
        .map(|r| (i18n::wait(lang, w.until - now), router::quota::fmt_iso(r)));
    let retry = i18n::wait(lang, crate::limits::RETRY_MS);
    let (provider, window) = (w.provider.as_str(), w.window.as_str());
    let n = Notification {
        kind: NotificationKind::QuotaExhausted,
        title: Msg::QuotaExhausted { provider, window }.text(lang),
        body: Msg::LimitWait {
            resumes: resumes.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
            retry: &retry,
        }
        .text(lang),
        link: Some("harness://stats".into()),
        issue_id: None,
        bot_id: None,
    };
    // Unknown reset: once per hour of waiting start, like quota_alert's hourly periods.
    let key = match w.resets_at {
        Some(r) => format!(
            "quota_exhausted:{provider}:{window}:{}",
            (r + 1_800_000) / 3_600_000
        ),
        None => format!("limit_wait:{provider}:{window}:{}", w.since / 3_600_000),
    };
    let channels = routes(core, n.kind)?;
    deliver(core, &n, kind_str(n.kind), &channels, Some(key)).await
}

/// needs_input unanswered longer than `escalate_after_min` -> Discord once per needs_input entry.
async fn escalate(core: &Core) -> anyhow::Result<()> {
    if webhook_url(core)?.is_none() {
        return Ok(());
    }
    let after_ms = core.db.setting::<i64>("escalate_after_min")?.unwrap_or(15) * 60_000;
    let cutoff = now_ms() - after_ms;
    let stale: Vec<(i64, String, i64)> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT i.id, i.title, (SELECT MAX(t.ts) FROM issue_transitions t WHERE t.issue_id = i.id AND t.to_state = 'needs_input') AS since
             FROM issues i WHERE i.state = 'needs_input' AND since IS NOT NULL AND since <= ?1",
        )?;
        let rows = st.query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })?;
    let lang = i18n::lang(core);
    for (id, title, since) in stale {
        let n = Notification {
            kind: NotificationKind::NeedsInput,
            title: Msg::StillWaiting { id, title: &title }.text(lang),
            body: Msg::NeedsInputFor {
                minutes: (now_ms() - since) / 60_000,
            }
            .text(lang),
            link: Some(format!("harness://issue/{id}")),
            issue_id: Some(id),
            bot_id: None,
        };
        deliver(
            core,
            &n,
            kind_str(n.kind),
            &[Channel::Discord],
            Some(format!("escalate:{id}:{since}")),
        )
        .await?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Channel {
    Os,
    Discord,
}

impl Channel {
    fn as_str(self) -> &'static str {
        match self {
            Channel::Os => "os",
            Channel::Discord => "discord",
        }
    }
}

fn kind_str(kind: NotificationKind) -> &'static str {
    match kind {
        NotificationKind::IssueDone => "issue_done",
        NotificationKind::IssueFailed => "issue_failed",
        NotificationKind::NeedsInput => "needs_input",
        NotificationKind::ReviewReady => "review_ready",
        NotificationKind::BudgetExceeded => "budget_exceeded",
        NotificationKind::QuotaLow => "quota_low",
        NotificationKind::QuotaExhausted => "quota_exhausted",
        NotificationKind::RoutineResult => "routine_result",
        NotificationKind::LongTaskDone => "long_task_done",
        NotificationKind::DiskLow => "disk_low",
    }
}

fn webhook_url(core: &Core) -> anyhow::Result<Option<String>> {
    Ok(core
        .db
        .setting::<String>("discord_webhook_url")?
        .filter(|u| !u.trim().is_empty()))
}

/// Channels for `kind`: `notify_routes[kind]` when set, else os (+ discord for actionable kinds).
/// Discord is dropped when no webhook is configured.
fn routes(core: &Core, kind: NotificationKind) -> anyhow::Result<Vec<Channel>> {
    let custom = core
        .db
        .setting::<HashMap<String, Vec<String>>>("notify_routes")?
        .unwrap_or_default();
    let mut channels = match custom.get(kind_str(kind)) {
        Some(names) => names
            .iter()
            .filter_map(|n| match n.as_str() {
                "os" => Some(Channel::Os),
                "discord" => Some(Channel::Discord),
                _ => None,
            })
            .collect(),
        None => {
            use NotificationKind::*;
            let mut v = vec![Channel::Os];
            if matches!(
                kind,
                IssueDone
                    | IssueFailed
                    | NeedsInput
                    | ReviewReady
                    | BudgetExceeded
                    | QuotaLow
                    | QuotaExhausted
                    | DiskLow
            ) {
                v.push(Channel::Discord);
            }
            v
        }
    };
    if webhook_url(core)?.is_none() {
        channels.retain(|c| *c != Channel::Discord);
    }
    Ok(channels)
}

/// Reserves log rows (dedupe check and insert under one lock), then delivers on each channel.
async fn deliver(
    core: &Core,
    n: &Notification,
    kind: &str,
    channels: &[Channel],
    key: Option<String>,
) -> anyhow::Result<()> {
    if channels.is_empty() {
        return Ok(());
    }
    let ts = now_ms();
    let reserved: Option<Vec<(Channel, i64)>> = core.db.with(|c| {
        let tx = c.transaction()?;
        let dup: Option<i64> = match &key {
            Some(k) => tx.query_row("SELECT 1 FROM notification_log WHERE dedupe_key = ?1 LIMIT 1", [k], |r| r.get(0)).optional()?,
            None if kind == "test" => None,
            None => tx
                .query_row(
                    "SELECT 1 FROM notification_log WHERE kind = ?1 AND issue_id IS ?2 AND bot_id IS ?3 AND ts > ?4 LIMIT 1",
                    rusqlite::params![kind, n.issue_id, n.bot_id, ts - DEDUPE_WINDOW_MS],
                    |r| r.get(0),
                )
                .optional()?,
        };
        if dup.is_some() {
            return Ok(None);
        }
        let mut ids = Vec::new();
        for ch in channels {
            tx.execute(
                "INSERT INTO notification_log (ts, kind, channel, issue_id, bot_id, ok, attempts, dedupe_key) VALUES (?1,?2,?3,?4,?5,0,0,?6)",
                rusqlite::params![ts, kind, ch.as_str(), n.issue_id, n.bot_id, key],
            )?;
            ids.push((*ch, tx.last_insert_rowid()));
        }
        tx.commit()?;
        Ok(Some(ids))
    })?;
    let Some(reserved) = reserved else {
        return Ok(());
    };

    for (ch, log_id) in reserved {
        let (attempts, result) = match ch {
            Channel::Os => {
                core.emit(CoreEvent::Notification(n.clone()));
                (1, Ok(()))
            }
            Channel::Discord => match webhook_url(core)? {
                Some(url) => {
                    let payload = embed(core, n)?;
                    post_discord(&url, &payload).await
                }
                None => (0, Err("no webhook configured".to_owned())),
            },
        };
        if let Err(e) = &result {
            tracing::warn!(
                "notification via {} failed after {attempts} attempts: {e}",
                ch.as_str()
            );
        }
        core.db.with(|c| {
            c.execute(
                "UPDATE notification_log SET ok = ?1, attempts = ?2, error = ?3 WHERE id = ?4",
                rusqlite::params![result.is_ok(), attempts, result.err(), log_id],
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

fn embed(core: &Core, n: &Notification) -> anyhow::Result<serde_json::Value> {
    use NotificationKind::*;
    let color = match n.kind {
        IssueDone | LongTaskDone | RoutineResult => 0x2ecc71,
        IssueFailed | BudgetExceeded | QuotaExhausted => 0xe74c3c,
        NeedsInput | ReviewReady | QuotaLow | DiskLow => 0xf1c40f,
    };
    // ponytail: the embed labels follow the language at delivery, the title and body the one at creation.
    let lang = i18n::lang(core);
    let mut fields = Vec::new();
    if let Some(issue) = n.issue_id {
        let (cost, started, finished): (f64, Option<i64>, Option<i64>) = core.db.with(|c| {
            let cost = c.query_row(
                "SELECT COALESCE(SUM(cost_total), 0) FROM requests WHERE issue_id = ?1",
                [issue],
                |r| r.get(0),
            )?;
            let times = c
                .query_row(
                    "SELECT started_at, finished_at FROM issues WHERE id = ?1",
                    [issue],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .unwrap_or((None, None));
            Ok((cost, times.0, times.1))
        })?;
        fields.push(serde_json::json!({
            "name": Msg::DiscordCost.text(lang),
            "value": format!("${cost:.2}"),
            "inline": true,
        }));
        if let (Some(s), Some(f)) = (started, finished) {
            let secs = ((f - s).max(0) / 1000) as u64;
            fields.push(serde_json::json!({
                "name": Msg::DiscordDuration.text(lang),
                "value": i18n::duration(lang, secs),
                "inline": true,
            }));
        }
    }
    if let Some(link) = &n.link {
        // Discord only links http(s) URLs, so the deep link is shown as text.
        fields.push(serde_json::json!({"name": Msg::DiscordOpen.text(lang), "value": link}));
    }
    Ok(serde_json::json!({
        "embeds": [{
            "title": truncate(&n.title, 256),
            "description": truncate(&n.body, 4096),
            "color": color,
            "fields": fields,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        }]
    }))
}

fn truncate(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// POSTs with retries: 429 waits `retry_after` (body seconds, else Retry-After header), 5xx/network back off
/// exponentially, other 4xx fail at once. Returns (attempts, result); errors carry status only.
async fn post_discord(url: &str, payload: &serde_json::Value) -> (u32, Result<(), String>) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => return (0, Err(format!("client: {e}"))),
    };
    let mut last_err = String::new();
    for attempt in 1..=DISCORD_ATTEMPTS {
        let mut wait = Duration::from_secs(1 << (attempt - 1));
        match client.post(url).json(payload).send().await {
            Ok(resp) if resp.status().is_success() => return (attempt, Ok(())),
            Ok(resp) if resp.status().as_u16() == 429 => {
                let header = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<f64>().ok());
                let body = resp.json::<serde_json::Value>().await.ok();
                let secs = body
                    .as_ref()
                    .and_then(|b| b.get("retry_after"))
                    .and_then(|v| v.as_f64())
                    .or(header);
                if let Some(secs) = secs {
                    wait = Duration::from_secs_f64(secs.clamp(0.0, 60.0));
                }
                last_err = "http 429".into();
            }
            Ok(resp) if resp.status().is_server_error() => {
                last_err = format!("http {}", resp.status().as_u16())
            }
            Ok(resp) => return (attempt, Err(format!("http {}", resp.status().as_u16()))),
            Err(e) => {
                last_err = if e.is_timeout() {
                    "timeout".into()
                } else {
                    "network".into()
                }
            }
        }
        if attempt < DISCORD_ATTEMPTS {
            tokio::time::sleep(wait).await;
        }
    }
    (DISCORD_ATTEMPTS, Err(last_err))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn core() -> Arc<Core> {
        let dir = std::env::temp_dir().join(format!("harness-notify-{}", std::process::id()));
        Core::open_in_memory(
            dir,
            Arc::new(router::ScriptedLlm::new([])),
            Arc::new(router::Catalog::from_models(vec![])),
        )
        .unwrap()
    }

    fn note(kind: NotificationKind, issue_id: Option<i64>) -> Notification {
        Notification {
            kind,
            title: "Issue #1 done".into(),
            body: "3 files changed".into(),
            link: Some("harness://issue/1".into()),
            issue_id,
            bot_id: None,
        }
    }

    /// Serves one scripted (status, body) per connection; returns the URL and the received JSON bodies.
    async fn mock_webhook(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/webhook", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for (status, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                while buf.len() < header_end + len {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                bodies.push(serde_json::from_slice(&buf[header_end..header_end + len]).unwrap());
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.ok();
            }
            bodies
        });
        (url, handle)
    }

    fn log_rows(core: &Core) -> Vec<(String, String, bool, i64)> {
        core.db
            .with(|c| {
                let mut st = c.prepare(
                    "SELECT kind, channel, ok, attempts FROM notification_log ORDER BY id",
                )?;
                let rows =
                    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    #[test]
    fn routing_defaults() {
        let core = core();
        assert_eq!(
            routes(&core, NotificationKind::IssueDone).unwrap(),
            vec![Channel::Os]
        );
        core.db
            .set_setting("discord_webhook_url", &"http://x")
            .unwrap();
        assert_eq!(
            routes(&core, NotificationKind::IssueDone).unwrap(),
            vec![Channel::Os, Channel::Discord]
        );
        assert_eq!(
            routes(&core, NotificationKind::QuotaLow).unwrap(),
            vec![Channel::Os, Channel::Discord]
        );
        assert_eq!(
            routes(&core, NotificationKind::RoutineResult).unwrap(),
            vec![Channel::Os]
        );
        let custom: HashMap<&str, Vec<&str>> =
            [("routine_result", vec!["discord"]), ("issue_done", vec![])].into();
        core.db.set_setting("notify_routes", &custom).unwrap();
        assert_eq!(
            routes(&core, NotificationKind::RoutineResult).unwrap(),
            vec![Channel::Discord]
        );
        assert!(
            routes(&core, NotificationKind::IssueDone)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            routes(&core, NotificationKind::NeedsInput).unwrap(),
            vec![Channel::Os, Channel::Discord]
        );
    }

    #[tokio::test]
    async fn dedupes_same_kind_and_issue() {
        let core = core();
        let mut rx = core.events.subscribe();
        send(&core, note(NotificationKind::IssueDone, Some(1)))
            .await
            .unwrap();
        send(&core, note(NotificationKind::IssueDone, Some(1)))
            .await
            .unwrap();
        send(&core, note(NotificationKind::IssueDone, Some(2)))
            .await
            .unwrap();
        send(&core, note(NotificationKind::IssueFailed, Some(1)))
            .await
            .unwrap();
        let mut n = 0;
        while let Ok(ev) = rx.try_recv() {
            assert!(matches!(ev, CoreEvent::Notification(_)));
            n += 1;
        }
        assert_eq!(n, 3);
        assert_eq!(log_rows(&core).len(), 3);
    }

    #[tokio::test]
    async fn discord_embed_and_429_retry_after() {
        let core = core();
        let (url, server) = mock_webhook(vec![
            (
                429,
                r#"{"message":"rate limited","retry_after":0.3,"global":false}"#,
            ),
            (204, ""),
        ])
        .await;
        core.db.set_setting("discord_webhook_url", &url).unwrap();
        let started = Instant::now();
        send(&core, note(NotificationKind::IssueDone, Some(7)))
            .await
            .unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "retry_after not honored"
        );
        let bodies = server.await.unwrap();
        assert_eq!(bodies.len(), 2);
        let e = &bodies[1]["embeds"][0];
        assert_eq!(e["title"], "Issue #1 done");
        assert_eq!(e["description"], "3 files changed");
        let fields = e["fields"].as_array().unwrap();
        assert!(
            fields
                .iter()
                .any(|f| f["name"] == "Cost" && f["value"] == "$0.00")
        );
        assert!(
            fields
                .iter()
                .any(|f| f["name"] == "Open" && f["value"] == "harness://issue/1")
        );
        assert_eq!(
            log_rows(&core),
            vec![
                ("issue_done".into(), "os".into(), true, 1),
                ("issue_done".into(), "discord".into(), true, 2)
            ]
        );
    }

    #[tokio::test]
    async fn discord_client_error_is_logged_not_retried() {
        let core = core();
        let (url, server) = mock_webhook(vec![(400, r#"{"code":50006}"#)]).await;
        core.db.set_setting("discord_webhook_url", &url).unwrap();
        assert!(test_send(&core, "discord").await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
        let (error, attempts): (String, i64) = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT error, attempts FROM notification_log WHERE channel = 'discord'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!((error.as_str(), attempts), ("http 400", 1));
    }

    #[tokio::test]
    async fn badge_counts_waiting_issues() {
        let core = core();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO projects (id, name, path, created_at) VALUES (1, 'p', '/tmp/p', 0);
                     INSERT INTO issues (project_id, title, state, created_at) VALUES
                       (1, 'a', 'needs_input', 0), (1, 'b', 'review', 0), (1, 'c', 'running', 0), (1, 'd', 'done', 0);",
                )?;
                Ok(())
            })
            .unwrap();
        let mut rx = core.events.subscribe();
        refresh_badge(&core).unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            CoreEvent::Badge { count: 2 }
        ));
    }

    #[tokio::test]
    async fn escalation_and_budget_fire_once() {
        let core = core();
        let (url, server) = mock_webhook(vec![(204, ""), (204, "")]).await;
        core.db.set_setting("discord_webhook_url", &url).unwrap();
        core.db.set_setting("budget_daily_usd", &1.0).unwrap();
        core.db
            .set_setting(
                "notify_routes",
                &HashMap::from([("budget_exceeded", vec!["discord"])]),
            )
            .unwrap();
        let old = now_ms() - 20 * 60_000;
        core.db
            .with(|c| {
                c.execute_batch("INSERT INTO projects (id, name, path, created_at) VALUES (1, 'p', '/tmp/p', 0);")?;
                c.execute("INSERT INTO issues (id, project_id, title, state, created_at) VALUES (5, 1, 'x', 'needs_input', 0)", [])?;
                c.execute("INSERT INTO issue_transitions (ts, issue_id, project_id, from_state, to_state) VALUES (?1, 5, 1, 'running', 'needs_input')", [old])?;
                c.execute(
                    "INSERT INTO requests (ts, thread_kind, provider, model, api, stop_reason, duration_ms, input_tokens, output_tokens,
                       cache_read_tokens, cache_write_tokens, cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total,
                       cost_no_cache, context_window) VALUES (?1, 'bot', 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 2.0, 2.0, 1)",
                    [now_ms()],
                )?;
                Ok(())
            })
            .unwrap();
        tick(&core).await.unwrap();
        tick(&core).await.unwrap();
        let bodies = server.await.unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(
            bodies[0]["embeds"][0]["title"]
                .as_str()
                .unwrap()
                .starts_with("Still waiting")
        );
        assert!(
            bodies[1]["embeds"][0]["title"]
                .as_str()
                .unwrap()
                .starts_with("Budget exceeded")
        );
        assert_eq!(log_rows(&core).len(), 2);
    }

    #[tokio::test]
    async fn quota_exhausted_notifies_once_per_window() {
        let core = core();
        let mut rx = core.events.subscribe();
        let reset = now_ms() + 2 * 3_600_000;
        let w = |used: f64, resets_at: i64, limited: bool| router::quota::QuotaWindow {
            provider: "anthropic".into(),
            window: "5h".into(),
            used_fraction: used,
            resets_at: Some(resets_at),
            limited,
        };
        crate::stats::record_quota(&core, &[w(0.5, reset, false)]).unwrap();
        tick(&core).await.unwrap();
        // Headers then report the rejection, with the reset a second off.
        crate::stats::record_quota_headers(&core, &[w(1.0, reset + 1_000, true)]).unwrap();
        tick(&core).await.unwrap();
        tick(&core).await.unwrap();
        let mut got = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let CoreEvent::Notification(n) = e {
                got.push(n);
            }
        }
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].kind, NotificationKind::QuotaExhausted);
        assert_eq!(got[0].title, "Limit reached: anthropic 5h");
        assert!(
            got[0].body.starts_with("100% used, resets in 2h 00m ("),
            "{}",
            got[0].body
        );

        // A window that already reset is not alerted.
        let q = crate::stats::QuotaStatus {
            provider: "anthropic".into(),
            window: "5h".into(),
            used_fraction: 0.95,
            resets_at: Some(10),
            ts: 0,
            burn_per_hour: None,
            exhausts_at: None,
            exhausts_before_reset: None,
            limited: false,
            stale: false,
        };
        let (n, key) = quota_alert(&q, 0.9, 0, Lang::En).unwrap();
        assert_eq!(
            (n.kind, key.as_str()),
            (NotificationKind::QuotaLow, "quota:anthropic:5h:0")
        );
        let (n, _) = quota_alert(&q, 0.9, 10 - 7_500_000, Lang::Ja).unwrap();
        assert_eq!(n.title, "サブスク枠の残りわずか: anthropic 5h");
        assert!(
            n.body.starts_with("95% 使用、2時間5分後に回復 ("),
            "{}",
            n.body
        );
        assert!(
            quota_alert(
                &crate::stats::QuotaStatus {
                    used_fraction: 0.5,
                    ..q
                },
                0.9,
                0,
                Lang::En
            )
            .is_none()
        );
    }
}
