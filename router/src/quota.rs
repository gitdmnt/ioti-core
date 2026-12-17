//! OWNER: RouterAuth. Subscription quota windows (Claude, Codex, Copilot, xAI, Antigravity CLI).
//! Ported from omp `pi-ai/src/usage/{claude,openai-codex,github-copilot,xai-oauth,google-antigravity}.ts` (the last for the Antigravity CLI).

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::AuthStore;
use crate::auth::oauth::{Net, now_ms};
use crate::auth::{OAuthCred, anthropic_user_agent, antigravity_user_agent, copilot_user_agent};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuotaWindow {
    pub provider: String,
    /// e.g. "5h", "weekly", "monthly-premium"
    pub window: String,
    pub used_fraction: f64,
    /// unix ms
    pub resets_at: Option<i64>,
    /// The provider refuses requests in this window until `resets_at` (Claude `rejected`,
    /// Codex `usage_limit_reached`, or 100% used).
    #[serde(default)]
    pub limited: bool,
}

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const XAI_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing";

/// Windows for every logged-in subscription; providers without a quota API are skipped.
pub async fn fetch_all(auth: &AuthStore) -> Vec<QuotaWindow> {
    let (a, b, c, d, e) = futures::join!(
        fetch_one(auth, "anthropic"),
        fetch_one(auth, "openai-codex"),
        fetch_one(auth, "github-copilot"),
        fetch_one(auth, "xai-oauth"),
        fetch_one(auth, "antigravity-cli"),
    );
    [a, b, c, d, e].into_iter().flatten().collect()
}

async fn fetch_one(auth: &AuthStore, provider: &str) -> Vec<QuotaWindow> {
    let cred = match auth.oauth_fresh(provider).await {
        Ok(Some(c)) => c,
        Ok(None) => return Vec::new(),
        Err(e) => {
            tracing::warn!("quota: {e:#}");
            return Vec::new();
        }
    };
    let net = &auth.net;
    let result = match provider {
        "anthropic" => fetch_claude(net, &cred).await,
        "openai-codex" => fetch_codex(net, &cred).await,
        "github-copilot" => fetch_copilot(net, &cred).await,
        "antigravity-cli" => fetch_antigravity_cli(net, &cred).await,
        _ => fetch_xai(net, &cred).await,
    };
    result.unwrap_or_else(|e| {
        tracing::warn!("quota: {provider}: {e:#}");
        Vec::new()
    })
}

fn bearer(token: &str) -> (&'static str, String) {
    ("Authorization", format!("Bearer {token}"))
}

fn window(
    provider: &str,
    name: impl Into<String>,
    used_fraction: f64,
    resets_at: Option<i64>,
) -> QuotaWindow {
    QuotaWindow {
        provider: provider.into(),
        window: name.into(),
        used_fraction: used_fraction.clamp(0.0, 1.0),
        resets_at,
        limited: used_fraction >= 1.0,
    }
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

async fn fetch_antigravity_cli(net: &Net, cred: &OAuthCred) -> Result<Vec<QuotaWindow>> {
    let url = "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
    let headers = [
        bearer(&cred.access),
        ("User-Agent", antigravity_user_agent()),
    ];
    let body = match &cred.project_id {
        Some(project) => serde_json::json!({ "project": project }),
        None => serde_json::json!({}),
    };
    let value = net
        .post_json(url, &headers, &body)
        .await
        .map_err(|_| anyhow::anyhow!("Antigravity CLI quota request failed"))?;
    Ok(parse_antigravity_summary(&value))
}

fn parse_antigravity_summary(value: &Value) -> Vec<QuotaWindow> {
    let mut out = Vec::new();
    let mut add = |bucket: &Value, group: Option<&str>| {
        if bucket["disabled"].as_bool() == Some(true) {
            return;
        }
        let Some(remaining) = bucket
            .get("remainingFraction")
            .and_then(num)
            .filter(|n| n.is_finite())
        else {
            return;
        };
        let id = bucket["bucketId"].as_str().filter(|s| !s.is_empty());
        let name = id.map(slug).filter(|s| !s.is_empty()).unwrap_or_else(|| {
            slug(&format!(
                "{}-{}",
                group.unwrap_or(""),
                bucket["window"]
                    .as_str()
                    .or_else(|| bucket["displayName"].as_str())
                    .unwrap_or("")
            ))
        });
        if name.is_empty() || out.iter().any(|w: &QuotaWindow| w.window == name) {
            return;
        }
        out.push(window(
            "antigravity-cli",
            name,
            1.0 - remaining,
            bucket["resetTime"].as_str().and_then(parse_iso),
        ));
    };
    let groups = value["groups"].as_array();
    let grouped = groups.is_some_and(|gs| {
        gs.iter()
            .any(|g| g["buckets"].as_array().is_some_and(|b| !b.is_empty()))
    });
    if grouped {
        for group in groups.into_iter().flatten() {
            for bucket in group["buckets"].as_array().into_iter().flatten() {
                add(bucket, group["displayName"].as_str());
            }
        }
    } else {
        for bucket in value["buckets"].as_array().into_iter().flatten() {
            add(bucket, None);
        }
    }
    out
}

// ---- Claude ----

async fn fetch_claude(net: &Net, cred: &OAuthCred) -> Result<Vec<QuotaWindow>> {
    let headers = [
        bearer(&cred.access),
        ("Accept", "application/json, text/plain, */*".to_string()),
        ("anthropic-beta", "oauth-2025-04-20".to_string()),
        ("User-Agent", anthropic_user_agent()),
    ];
    Ok(parse_claude(
        &net.get_json(CLAUDE_USAGE_URL, &headers).await?,
    ))
}

pub(crate) fn parse_claude(v: &Value) -> Vec<QuotaWindow> {
    const P: &str = "anthropic";
    let bucket = |b: &Value| -> Option<(f64, Option<i64>)> {
        let util = num(b.get("utilization")?)?;
        Some((
            util / 100.0,
            b.get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_iso),
        ))
    };
    let limits: Option<&Vec<Value>> = v.get("limits").and_then(Value::as_array);
    let limit_row = |kind: &str| {
        limits?
            .iter()
            .find(|e| e.get("kind").and_then(Value::as_str) == Some(kind))
    };
    let mut out = Vec::new();
    // The shared gates fall back to their `limits[]` row (omp `CLAUDE_SHARED_GATES`).
    for (field, kind, name) in [
        ("five_hour", Some("session"), "5h"),
        ("seven_day", Some("weekly_all"), "weekly"),
        ("seven_day_opus", None, "weekly-opus"),
        ("seven_day_sonnet", None, "weekly-sonnet"),
    ] {
        let row = kind.and_then(limit_row);
        let found = v.get(field).and_then(bucket).or_else(|| {
            let row = row?;
            Some((
                num(row.get("percent")?)? / 100.0,
                row.get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(parse_iso),
            ))
        });
        if let Some((used, resets)) = found {
            out.push(window(P, name, used, resets));
        } else if field == "five_hour"
            && limits.is_some()
            && v.get(field).is_some_and(Value::is_null)
        {
            // `five_hour: null` with no `session` row (omp `declaredInactiveSharedGates`): Anthropic
            // reports no 5-hour window. Checked 2026-11 on a Max account: `?at_wall=1` says the same
            // and the messages API sends only `anthropic-ratelimit-unified-7d-*`. The row with
            // nothing used and no reset is what the UI shows as "no report", not as 0% used.
            out.push(window(P, name, 0.0, None));
        }
    }
    // Model-scoped weekly caps arrive only through `limits[]`.
    for entry in limits.into_iter().flatten() {
        if entry.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
            continue;
        }
        let Some(name) = entry
            .pointer("/scope/model/display_name")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(pct) = entry.get("percent").and_then(num) else {
            continue;
        };
        let name = format!("weekly-{}", slug(name));
        if out.iter().any(|w: &QuotaWindow| w.window == name) {
            continue;
        }
        let resets = entry
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_iso);
        out.push(window(P, name, pct / 100.0, resets));
    }
    if let Some(extra) = v
        .get("extra_usage")
        .filter(|e| e.get("is_enabled").and_then(Value::as_bool) == Some(true))
        && let (Some(used), Some(limit)) = (
            extra.get("used_credits").and_then(num),
            extra.get("monthly_limit").and_then(num),
        )
        && limit > 0.0
    {
        out.push(window(P, "monthly-extra", used / limit, None));
    }
    out
}

// ---- Codex ----

async fn fetch_codex(net: &Net, cred: &OAuthCred) -> Result<Vec<QuotaWindow>> {
    let mut headers = vec![
        bearer(&cred.access),
        ("User-Agent", crate::auth::codex_user_agent()),
    ];
    if let Some(id) = cred
        .account_id
        .clone()
        .or_else(|| crate::auth::codex_account_id(&cred.access))
    {
        headers.push(("ChatGPT-Account-Id", id));
    }
    Ok(parse_codex(
        &net.get_json(CODEX_USAGE_URL, &headers).await?,
        now_ms(),
    ))
}

fn window_name(seconds: Option<f64>, fallback: &str) -> String {
    match seconds.map(|s| s as i64) {
        Some(18_000) => "5h".into(),
        Some(604_800) => "weekly".into(),
        Some(s) if s > 0 && s % 86_400 == 0 => format!("{}d", s / 86_400),
        Some(s) if s > 0 && s % 3_600 == 0 => format!("{}h", s / 3_600),
        _ => fallback.into(),
    }
}

pub(crate) fn parse_codex(v: &Value, now: i64) -> Vec<QuotaWindow> {
    const P: &str = "openai-codex";
    let mut out = Vec::new();
    let mut push = |prefix: &str, rate: &Value| {
        for (key, fallback) in [
            ("primary_window", "primary"),
            ("secondary_window", "secondary"),
        ] {
            let Some(w) = rate.get(key).filter(|w| w.is_object()) else {
                continue;
            };
            let Some(pct) = w.get("used_percent").and_then(num) else {
                continue;
            };
            let resets = w
                .get("reset_at")
                .and_then(num)
                .map(|s| (s * 1000.0) as i64)
                .or_else(|| {
                    w.get("reset_after_seconds")
                        .and_then(num)
                        .map(|s| now + (s * 1000.0) as i64)
                });
            let name = window_name(w.get("limit_window_seconds").and_then(num), fallback);
            out.push(window(P, format!("{prefix}{name}"), pct / 100.0, resets));
        }
    };
    if let Some(rate) = v.get("rate_limit").filter(|r| r.is_object()) {
        push("", rate);
    }
    for extra in v
        .get("additional_rate_limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(rate) = extra.get("rate_limit").filter(|r| r.is_object()) else {
            continue;
        };
        let label = extra
            .get("limit_name")
            .or_else(|| extra.get("metered_feature"))
            .and_then(Value::as_str)
            .unwrap_or("extra");
        push(&format!("{}-", slug(label)), rate);
    }
    out
}

// ---- response headers ----

/// Claude `anthropic-ratelimit-unified-<key>-*` window keys: (header key, window name, claim name).
/// The claim is what `anthropic-ratelimit-unified-representative-claim` names when that window binds.
const CLAUDE_UNIFIED: &[(&str, &str, &str)] = &[
    ("5h", "5h", "five_hour"),
    ("7d", "weekly", "seven_day"),
    ("7d_oi", "weekly-fable", "seven_day_overage_included"),
    ("7d_opus", "weekly-opus", "seven_day_opus"),
    ("7d_sonnet", "weekly-sonnet", "seven_day_sonnet"),
];

/// Subscription windows carried on model responses: Claude `anthropic-ratelimit-unified-*` and Codex
/// `x-codex-{primary,secondary}-*` (keys lowercase). Ported from omp `parseClaudeRateLimitHeaders` and
/// `parseCodexRateLimitHeaders` (`pi-ai/src/usage/{claude,openai-codex}.ts`). Window names match the
/// usage endpoints, so both sources update the same rows.
pub fn from_headers(headers: &BTreeMap<String, String>, now: i64) -> Vec<QuotaWindow> {
    let mut out = claude_headers(headers);
    out.extend(codex_headers(headers, now));
    out
}

fn header_num(headers: &BTreeMap<String, String>, key: &str) -> Option<f64> {
    headers.get(key)?.trim().parse::<f64>().ok()
}

/// Epoch seconds (or ms) to unix ms; 0 and negatives mean "not reported".
fn epoch_ms(v: f64) -> Option<i64> {
    match v {
        v if v >= 1e12 => Some(v as i64),
        v if v > 0.0 => Some((v * 1000.0) as i64),
        _ => None,
    }
}

fn claude_headers(headers: &BTreeMap<String, String>) -> Vec<QuotaWindow> {
    const P: &str = "anthropic";
    const PREFIX: &str = "anthropic-ratelimit-unified-";
    let get = |k: &str| headers.get(&format!("{PREFIX}{k}")).map(|v| v.trim());
    let mut out = Vec::new();
    for (key, name, _) in CLAUDE_UNIFIED {
        let used = header_num(headers, &format!("{PREFIX}{key}-utilization"));
        let resets = header_num(headers, &format!("{PREFIX}{key}-reset")).and_then(epoch_ms);
        let Some(used) = used else { continue };
        let mut w = window(P, *name, used, resets);
        w.limited |= get(&format!("{key}-status")) == Some("rejected");
        out.push(w);
    }
    // A rejection names the binding window; a 429 may carry only these three headers.
    if get("status") == Some("rejected") {
        let claim = get("representative-claim").unwrap_or("five_hour");
        let name = CLAUDE_UNIFIED
            .iter()
            .find(|(_, _, c)| *c == claim)
            .map_or_else(
                || format!("unified-{}", slug(claim)),
                |(_, n, _)| n.to_string(),
            );
        let resets = header_num(headers, &format!("{PREFIX}reset")).and_then(epoch_ms);
        match out.iter_mut().find(|w| w.window == name) {
            Some(w) => {
                w.limited = true;
                w.resets_at = w.resets_at.or(resets);
            }
            None => out.push(window(P, name, 1.0, resets)),
        }
    }
    out
}

fn codex_headers(headers: &BTreeMap<String, String>, now: i64) -> Vec<QuotaWindow> {
    const P: &str = "openai-codex";
    let mut out = Vec::new();
    for key in ["primary", "secondary"] {
        let field = |f: &str| header_num(headers, &format!("x-codex-{key}-{f}"));
        let Some(pct) = field("used-percent") else {
            continue;
        };
        let resets = field("reset-at")
            .and_then(epoch_ms)
            .or_else(|| field("reset-after-seconds").map(|s| now + (s.max(0.0) * 1000.0) as i64));
        let name = window_name(field("window-minutes").map(|m| m * 60.0), key);
        out.push(window(P, name, pct / 100.0, resets));
    }
    out
}

/// Marks the exhausted window of a 429 body: Codex `{"error":{"type":"usage_limit_reached",
/// "resets_at":<epoch s>}}` (codex-rs `api_bridge.rs`). Claude rejections already arrive in headers.
pub fn apply_rejection(windows: &mut Vec<QuotaWindow>, body: &str) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let Some(err) = v.get("error") else { return };
    if err.get("type").and_then(Value::as_str) != Some("usage_limit_reached") {
        return;
    }
    let resets = err.get("resets_at").and_then(num).and_then(epoch_ms);
    let mut codex: Vec<&mut QuotaWindow> = windows
        .iter_mut()
        .filter(|w| w.provider == "openai-codex")
        .collect();
    if codex.iter().any(|w| w.limited) {
        return;
    }
    // The window whose reset the body names, else the fullest one.
    let near = |w: &QuotaWindow| match (w.resets_at, resets) {
        (Some(a), Some(b)) => (a - b).abs() <= 120_000,
        _ => false,
    };
    let target = match codex.iter().position(|w| near(w)) {
        Some(i) => Some(i),
        None => (0..codex.len())
            .max_by(|&a, &b| codex[a].used_fraction.total_cmp(&codex[b].used_fraction)),
    };
    match target {
        Some(i) => {
            let w = &mut codex[i];
            w.limited = true;
            w.resets_at = w.resets_at.or(resets);
        }
        None => windows.push(window("openai-codex", "usage-limit", 1.0, resets)),
    }
}

/// The first exhausted window, for the error text of a refused request.
pub fn limit_hit(windows: &[QuotaWindow]) -> Option<&QuotaWindow> {
    windows.iter().find(|w| w.limited)
}

/// `2026-11-25T10:30:00Z` from unix ms (UTC, second precision).
pub fn fmt_iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// ---- GitHub Copilot ----

async fn fetch_copilot(net: &Net, cred: &OAuthCred) -> Result<Vec<QuotaWindow>> {
    let api = cred.enterprise_url.as_deref().map_or_else(
        || "https://api.github.com".to_string(),
        |d| format!("https://api.{d}"),
    );
    let headers = [
        bearer(&cred.access),
        ("Accept", "application/json".to_string()),
        ("User-Agent", copilot_user_agent()),
    ];
    Ok(parse_copilot(
        &net.get_json(&format!("{api}/copilot_internal/user"), &headers)
            .await?,
    ))
}

pub(crate) fn parse_copilot(v: &Value) -> Vec<QuotaWindow> {
    const P: &str = "github-copilot";
    let resets = v
        .get("quota_reset_date")
        .and_then(Value::as_str)
        .and_then(parse_iso);
    let mut out = Vec::new();
    for (key, name) in [
        ("premium_interactions", "monthly-premium"),
        ("chat", "monthly-chat"),
        ("completions", "monthly-completions"),
    ] {
        let Some(q) = v.pointer(&format!("/quota_snapshots/{key}")) else {
            continue;
        };
        if q.get("unlimited").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let used = match (
            q.get("entitlement").and_then(num),
            q.get("remaining").and_then(num),
        ) {
            (Some(ent), Some(rem)) if ent > 0.0 => (ent - rem) / ent,
            _ => match q.get("percent_remaining").and_then(num) {
                Some(p) => 1.0 - p / 100.0,
                None => continue,
            },
        };
        out.push(window(P, name, used, resets));
    }
    out
}

// ---- xAI ----

async fn fetch_xai(net: &Net, cred: &OAuthCred) -> Result<Vec<QuotaWindow>> {
    let headers = [
        bearer(&cred.access),
        ("Accept", "application/json".to_string()),
        ("X-XAI-Token-Auth", "xai-grok-cli".to_string()),
    ];
    let credits = net
        .get_json(&format!("{XAI_BILLING_URL}?format=credits"), &headers)
        .await
        .ok();
    let unified = credits
        .as_ref()
        .and_then(|c| c.pointer("/config/isUnifiedBillingUser"))
        .and_then(Value::as_bool)
        == Some(true);
    let weekly_ok = credits
        .as_ref()
        .is_some_and(|c| !parse_xai_weekly(c, now_ms()).is_empty());
    let monthly = if !weekly_ok || unified {
        net.get_json(XAI_BILLING_URL, &headers).await.ok()
    } else {
        None
    };
    if credits.is_none() && monthly.is_none() {
        anyhow::bail!("xAI billing endpoints returned no data");
    }
    Ok(parse_xai(credits.as_ref(), monthly.as_ref(), now_ms()))
}

pub(crate) fn parse_xai(
    credits: Option<&Value>,
    monthly: Option<&Value>,
    now: i64,
) -> Vec<QuotaWindow> {
    let weekly = credits
        .map(|c| parse_xai_weekly(c, now))
        .unwrap_or_default();
    let monthly = monthly.map(parse_xai_monthly).unwrap_or_default();
    // An unreported weekly percentage on a unified account is a placeholder when monthly data exists.
    let inferred = credits
        .and_then(|c| c.pointer("/config/creditUsagePercent"))
        .is_none_or(Value::is_null);
    let unified = credits
        .and_then(|c| c.pointer("/config/isUnifiedBillingUser"))
        .and_then(Value::as_bool)
        == Some(true);
    let mut out = if inferred && unified && !monthly.is_empty() {
        Vec::new()
    } else {
        weekly
    };
    for w in monthly {
        if !out.iter().any(|o| o.window == w.window) {
            out.push(w);
        }
    }
    out
}

fn xai_on_demand(cfg: &Value) -> Option<QuotaWindow> {
    let cap = cfg.pointer("/onDemandCap/val").and_then(num)?;
    let used = cfg.pointer("/onDemandUsed/val").and_then(num)?;
    (cap > 0.0).then(|| window("xai-oauth", "on-demand", used / cap, None))
}

fn parse_xai_weekly(v: &Value, now: i64) -> Vec<QuotaWindow> {
    const P: &str = "xai-oauth";
    let Some(cfg) = v.get("config") else {
        return Vec::new();
    };
    let start = cfg
        .pointer("/currentPeriod/start")
        .and_then(Value::as_str)
        .and_then(parse_iso);
    let end = cfg
        .pointer("/currentPeriod/end")
        .and_then(Value::as_str)
        .and_then(parse_iso);
    let kind = cfg
        .pointer("/currentPeriod/type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (Some(start), Some(end)) = (start, end) else {
        return Vec::new();
    };
    if end <= start || !kind.to_uppercase().contains("WEEK") {
        return Vec::new();
    }
    let pct = match cfg.get("creditUsagePercent").filter(|p| !p.is_null()) {
        Some(p) => num(p),
        None => (end > now).then_some(0.0),
    };
    let Some(pct) = pct.filter(|p| (0.0..=100.0).contains(p)) else {
        return Vec::new();
    };
    let mut out = vec![window(P, "weekly", pct / 100.0, Some(end))];
    for item in cfg
        .get("productUsage")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let product = item
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let used = item
            .get("usagePercent")
            .filter(|p| !p.is_null())
            .map_or(Some(0.0), num);
        if let Some(used) = used.filter(|p| (0.0..=100.0).contains(p))
            && !slug(product).is_empty()
        {
            out.push(window(
                P,
                format!("weekly-{}", slug(product)),
                used / 100.0,
                Some(end),
            ));
        }
    }
    out.extend(xai_on_demand(cfg));
    out
}

fn parse_xai_monthly(v: &Value) -> Vec<QuotaWindow> {
    let Some(cfg) = v.get("config") else {
        return Vec::new();
    };
    let start = cfg
        .get("billingPeriodStart")
        .and_then(Value::as_str)
        .and_then(parse_iso);
    let end = cfg
        .get("billingPeriodEnd")
        .and_then(Value::as_str)
        .and_then(parse_iso);
    let limit = cfg.pointer("/monthlyLimit/val").and_then(num);
    let used = cfg.pointer("/used/val").and_then(num);
    let (Some(start), Some(end), Some(limit), Some(used)) = (start, end, limit, used) else {
        return Vec::new();
    };
    if end <= start || limit <= 0.0 {
        return Vec::new();
    }
    let mut out = vec![window("xai-oauth", "monthly", used / limit, Some(end))];
    out.extend(xai_on_demand(cfg));
    out
}

// ---- time ----

/// RFC 3339 / ISO 8601 (`2026-11-25`, `2026-11-25T10:00:00.123Z`, `…+09:00`) to unix ms.
pub(crate) fn parse_iso(s: &str) -> Option<i64> {
    let s = s.trim();
    let date = s.get(..10)?;
    let mut it = date.split('-');
    let (y, m, d): (i64, i64, i64) = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    let rest = &s[10..];
    if rest.is_empty() {
        return Some(days * 86_400_000);
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let (time, offset_ms) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
        (t, 0)
    } else if let Some(pos) = rest.rfind(['+', '-']) {
        let (t, off) = rest.split_at(pos);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let off = off[1..].replace(':', "");
        let (oh, om): (i64, i64) = (
            off.get(..2)?.parse().ok()?,
            off.get(2..4).unwrap_or("00").parse().ok()?,
        );
        (t, sign * (oh * 3_600_000 + om * 60_000))
    } else {
        (rest, 0)
    };
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut parts = hms.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let mi: i64 = parts.next()?.parse().ok()?;
    let sec: i64 = parts.next().unwrap_or("0").parse().ok()?;
    let ms: i64 = if frac.is_empty() {
        0
    } else {
        format!("{:0<3}", &frac[..frac.len().min(3)]).parse().ok()?
    };
    Some(days * 86_400_000 + h * 3_600_000 + mi * 60_000 + sec * 1000 + ms - offset_ms)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests;
