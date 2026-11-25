//! OWNER: RouterAuth. Subscription quota windows (Claude, Codex, Copilot, Gemini, xAI).
//! Ported from omp `pi-ai/src/usage/{claude,openai-codex,github-copilot,gemini,xai-oauth}.ts`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AuthStore;
use crate::auth::oauth::{Net, now_ms};
use crate::auth::{OAuthCred, anthropic_user_agent, copilot_user_agent, gemini_cli_headers};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuotaWindow {
    pub provider: String,
    /// e.g. "5h", "weekly", "monthly-premium"
    pub window: String,
    pub used_fraction: f64,
    /// unix ms
    pub resets_at: Option<i64>,
}

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const GEMINI_QUOTA_URL: &str = "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota";
const XAI_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing";

/// Windows for every logged-in subscription; providers without a quota API are skipped.
pub async fn fetch_all(auth: &AuthStore) -> Vec<QuotaWindow> {
    let (a, b, c, d, e) = futures::join!(
        fetch_one(auth, "anthropic"),
        fetch_one(auth, "openai-codex"),
        fetch_one(auth, "github-copilot"),
        fetch_one(auth, "google-gemini-cli"),
        fetch_one(auth, "xai-oauth"),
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
        "google-gemini-cli" => fetch_gemini(net, &cred).await,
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
    let mut out = Vec::new();
    for (field, name) in [
        ("five_hour", "5h"),
        ("seven_day", "weekly"),
        ("seven_day_opus", "weekly-opus"),
        ("seven_day_sonnet", "weekly-sonnet"),
    ] {
        if let Some((used, resets)) = v.get(field).and_then(bucket) {
            out.push(window(P, name, used, resets));
        }
    }
    // Model-scoped weekly caps arrive only through `limits[]`.
    for entry in v
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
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

// ---- Gemini CLI ----

async fn fetch_gemini(net: &Net, cred: &OAuthCred) -> Result<Vec<QuotaWindow>> {
    let mut headers = vec![bearer(&cred.access)];
    let cli = gemini_cli_headers("gemini-3.1-pro-preview");
    headers.extend(cli.iter().map(|(k, v)| (k.as_str(), v.clone())));
    let body = match &cred.project_id {
        Some(p) => json!({ "project": p }),
        None => json!({}),
    };
    Ok(parse_gemini(
        &net.post_json(GEMINI_QUOTA_URL, &headers, &body).await?,
    ))
}

pub(crate) fn parse_gemini(v: &Value) -> Vec<QuotaWindow> {
    let mut out: Vec<QuotaWindow> = Vec::new();
    for b in v
        .get("buckets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(remaining) = b.get("remainingFraction").and_then(num) else {
            continue;
        };
        let name = b
            .get("modelId")
            .and_then(Value::as_str)
            .unwrap_or("quota")
            .to_string();
        let resets = b
            .get("resetTime")
            .and_then(Value::as_str)
            .and_then(parse_iso);
        let w = window("google-gemini-cli", name, 1.0 - remaining, resets);
        // Buckets repeat per token type; keep the most used one per model.
        match out.iter_mut().find(|o| o.window == w.window) {
            Some(o) if o.used_fraction < w.used_fraction => *o = w,
            Some(_) => {}
            None => out.push(w),
        }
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
