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

/// Recomputes needs_input + review count and emits CoreEvent::Badge.
pub fn refresh_badge(core: &Core) -> anyhow::Result<()> {
    let count: i64 = core
        .db
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM issues WHERE state IN ('needs_input', 'review')", [], |r| r.get(0))?))?;
    core.emit(CoreEvent::Badge { count: count as u32 });
    Ok(())
}

/// Sends a test message on one channel ("os" | "discord") and returns the delivery error, if any.
pub async fn test_send(core: &Core, channel: &str) -> anyhow::Result<()> {
    let n = Notification {
        kind: NotificationKind::RoutineResult,
        title: "my-herness test notification".into(),
        body: "If you can read this, notifications work.".into(),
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
        Ok(c.query_row("SELECT ok, error FROM notification_log WHERE kind = 'test' ORDER BY id DESC LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?)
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
    for b in crate::stats::budgets(core)?.into_iter().filter(|b| b.exceeded) {
        let scope = match b.project_id {
            Some(p) => format!("project {p}"),
            None => b.scope.clone(),
        };
        let n = Notification {
            kind: NotificationKind::BudgetExceeded,
            title: format!("Budget exceeded: {scope}"),
            body: format!("${:.2} spent of ${:.2}", b.spent_usd, b.limit_usd),
            link: Some("herness://stats".into()),
            issue_id: None,
            bot_id: None,
        };
        let key = format!("budget:{}:{}:{}", b.scope, b.project_id.unwrap_or(0), b.period_start);
        let channels = routes(core, n.kind)?;
        deliver(core, &n, kind_str(n.kind), &channels, Some(key)).await?;
    }
    let threshold = core.db.setting::<f64>("quota_low_threshold")?.unwrap_or(0.9);
    for q in crate::stats::quota(core)?.into_iter().filter(|q| q.used_fraction >= threshold) {
        let n = Notification {
            kind: NotificationKind::QuotaLow,
            title: format!("Quota low: {} {}", q.provider, q.window),
            body: format!("{:.0}% used", q.used_fraction * 100.0),
            link: Some("herness://stats".into()),
            issue_id: None,
            bot_id: None,
        };
        let key = format!("quota:{}:{}:{}", q.provider, q.window, q.resets_at.unwrap_or(0));
        let channels = routes(core, n.kind)?;
        deliver(core, &n, kind_str(n.kind), &channels, Some(key)).await?;
    }
    Ok(())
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
    for (id, title, since) in stale {
        let n = Notification {
            kind: NotificationKind::NeedsInput,
            title: format!("Still waiting for you: #{id} {title}"),
            body: format!("Needs input for {} min", (now_ms() - since) / 60_000),
            link: Some(format!("herness://issue/{id}")),
            issue_id: Some(id),
            bot_id: None,
        };
        deliver(core, &n, kind_str(n.kind), &[Channel::Discord], Some(format!("escalate:{id}:{since}"))).await?;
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
        NotificationKind::RoutineResult => "routine_result",
        NotificationKind::LongTaskDone => "long_task_done",
    }
}

fn webhook_url(core: &Core) -> anyhow::Result<Option<String>> {
    Ok(core.db.setting::<String>("discord_webhook_url")?.filter(|u| !u.trim().is_empty()))
}

/// Channels for `kind`: `notify_routes[kind]` when set, else os (+ discord for actionable kinds).
/// Discord is dropped when no webhook is configured.
fn routes(core: &Core, kind: NotificationKind) -> anyhow::Result<Vec<Channel>> {
    let custom = core.db.setting::<HashMap<String, Vec<String>>>("notify_routes")?.unwrap_or_default();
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
            if matches!(kind, IssueDone | IssueFailed | NeedsInput | ReviewReady | BudgetExceeded | QuotaLow) {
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
async fn deliver(core: &Core, n: &Notification, kind: &str, channels: &[Channel], key: Option<String>) -> anyhow::Result<()> {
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
    let Some(reserved) = reserved else { return Ok(()) };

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
            tracing::warn!("notification via {} failed after {attempts} attempts: {e}", ch.as_str());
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
        IssueFailed | BudgetExceeded => 0xe74c3c,
        NeedsInput | ReviewReady | QuotaLow => 0xf1c40f,
    };
    let mut fields = Vec::new();
    if let Some(issue) = n.issue_id {
        let (cost, started, finished): (f64, Option<i64>, Option<i64>) = core.db.with(|c| {
            let cost = c.query_row("SELECT COALESCE(SUM(cost_total), 0) FROM requests WHERE issue_id = ?1", [issue], |r| r.get(0))?;
            let times = c
                .query_row("SELECT started_at, finished_at FROM issues WHERE id = ?1", [issue], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
                .unwrap_or((None, None));
            Ok((cost, times.0, times.1))
        })?;
        fields.push(serde_json::json!({"name": "Cost", "value": format!("${cost:.2}"), "inline": true}));
        if let (Some(s), Some(f)) = (started, finished) {
            let secs = (f - s).max(0) / 1000;
            fields.push(serde_json::json!({"name": "Duration", "value": format!("{}m {}s", secs / 60, secs % 60), "inline": true}));
        }
    }
    if let Some(link) = &n.link {
        // Discord only links http(s) URLs, so the deep link is shown as text.
        fields.push(serde_json::json!({"name": "Open", "value": link}));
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
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(15)).build() {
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
                let secs = body.as_ref().and_then(|b| b.get("retry_after")).and_then(|v| v.as_f64()).or(header);
                if let Some(secs) = secs {
                    wait = Duration::from_secs_f64(secs.clamp(0.0, 60.0));
                }
                last_err = "http 429".into();
            }
            Ok(resp) if resp.status().is_server_error() => last_err = format!("http {}", resp.status().as_u16()),
            Ok(resp) => return (attempt, Err(format!("http {}", resp.status().as_u16()))),
            Err(e) => last_err = if e.is_timeout() { "timeout".into() } else { "network".into() },
        }
        if attempt < DISCORD_ATTEMPTS {
            tokio::time::sleep(wait).await;
        }
    }
    (DISCORD_ATTEMPTS, Err(last_err))
}
