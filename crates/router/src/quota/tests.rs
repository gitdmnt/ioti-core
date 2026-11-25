use serde_json::json;

use super::*;
use crate::auth::oauth::now_ms;
use crate::auth::testutil::{json_handler, serve};

fn w(provider: &str, window: &str, used: f64, resets_at: Option<i64>) -> QuotaWindow {
    QuotaWindow {
        provider: provider.into(),
        window: window.into(),
        used_fraction: used,
        resets_at,
    }
}

#[test]
fn iso_timestamps() {
    assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_iso("2026-11-25"), Some(1_795_564_800_000));
    assert_eq!(
        parse_iso("2026-11-25T10:30:00.250Z"),
        Some(1_795_564_800_000 + 37_800_250)
    );
    assert_eq!(
        parse_iso("2026-11-25T19:30:00+09:00"),
        parse_iso("2026-11-25T10:30:00Z")
    );
    assert_eq!(
        parse_iso("2026-11-25T10:30:00.123456+00:00"),
        Some(1_795_564_800_000 + 37_800_123)
    );
    assert_eq!(parse_iso("nope"), None);
}

#[test]
fn claude_usage() {
    let v = json!({
        "five_hour": { "utilization": 42.0, "resets_at": "2026-11-25T15:00:00Z" },
        "seven_day": { "utilization": 10, "resets_at": "2026-11-30T00:00:00+00:00" },
        "seven_day_opus": null,
        "limits": [
            { "kind": "session", "percent": 42 },
            { "kind": "weekly_scoped", "percent": 77, "resets_at": "2026-11-30T00:00:00Z", "scope": { "model": { "display_name": "Fable" } } },
        ],
        "extra_usage": { "is_enabled": true, "monthly_limit": 2000, "used_credits": 500 },
    });
    assert_eq!(
        parse_claude(&v),
        vec![
            w("anthropic", "5h", 0.42, parse_iso("2026-11-25T15:00:00Z")),
            w(
                "anthropic",
                "weekly",
                0.10,
                parse_iso("2026-11-30T00:00:00Z")
            ),
            w(
                "anthropic",
                "weekly-fable",
                0.77,
                parse_iso("2026-11-30T00:00:00Z")
            ),
            w("anthropic", "monthly-extra", 0.25, None),
        ]
    );
}

#[test]
fn codex_usage() {
    let v = json!({
        "rate_limit": {
            "primary_window": { "used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1_800_000_000 },
            "secondary_window": { "used_percent": 55.5, "limit_window_seconds": 604800, "reset_after_seconds": 60 },
        },
        "additional_rate_limits": [
            { "limit_name": "GPT-5.5 Codex Spark", "rate_limit": { "primary_window": { "used_percent": 3, "limit_window_seconds": 18000 } } },
        ],
    });
    assert_eq!(
        parse_codex(&v, 1_000),
        vec![
            w("openai-codex", "5h", 0.12, Some(1_800_000_000_000)),
            w("openai-codex", "weekly", 0.555, Some(61_000)),
            w("openai-codex", "gpt-5-5-codex-spark-5h", 0.03, None),
        ]
    );
}

#[test]
fn copilot_usage() {
    let v = json!({
        "copilot_plan": "individual",
        "quota_reset_date": "2026-12-01",
        "quota_snapshots": {
            "premium_interactions": { "entitlement": 300, "remaining": 225, "percent_remaining": 75.0, "unlimited": false },
            "chat": { "entitlement": 0, "remaining": 0, "percent_remaining": 100.0, "unlimited": true },
            "completions": { "percent_remaining": 40.0, "unlimited": false },
        },
    });
    let reset = parse_iso("2026-12-01");
    assert_eq!(
        parse_copilot(&v),
        vec![
            w("github-copilot", "monthly-premium", 0.25, reset),
            w("github-copilot", "monthly-completions", 0.6, reset)
        ]
    );
}

#[test]
fn gemini_usage() {
    let v = json!({ "buckets": [
        { "modelId": "gemini-2.5-pro", "tokenType": "REQUESTS", "remainingFraction": 0.8, "resetTime": "2026-11-26T00:00:00Z" },
        { "modelId": "gemini-2.5-pro", "tokenType": "TOKENS", "remainingFraction": 0.5, "resetTime": "2026-11-26T00:00:00Z" },
        { "modelId": "gemini-2.5-flash", "remainingFraction": 1 },
        { "modelId": "broken" },
    ] });
    let out = parse_gemini(&v);
    assert_eq!(out.len(), 2);
    assert_eq!(
        out[0],
        w(
            "google-gemini-cli",
            "gemini-2.5-pro",
            0.5,
            parse_iso("2026-11-26T00:00:00Z")
        )
    );
    assert_eq!(out[1].window, "gemini-2.5-flash");
    assert!(out[1].used_fraction.abs() < 1e-9);
}

#[test]
fn xai_usage() {
    let now = parse_iso("2026-11-25T00:00:00Z").unwrap();
    let credits = json!({ "config": {
        "currentPeriod": { "start": "2026-11-23T00:00:00Z", "end": "2026-11-30T00:00:00Z", "type": "BILLING_PERIOD_TYPE_WEEKLY" },
        "creditUsagePercent": 30,
        "productUsage": [{ "product": "GrokBuild", "usagePercent": 20 }, { "product": "Api" }],
        "onDemandCap": { "val": 1000 }, "onDemandUsed": { "val": 100 },
    } });
    let end = parse_iso("2026-11-30T00:00:00Z");
    assert_eq!(
        parse_xai(Some(&credits), None, now),
        vec![
            w("xai-oauth", "weekly", 0.3, end),
            w("xai-oauth", "weekly-grokbuild", 0.2, end),
            w("xai-oauth", "weekly-api", 0.0, end),
            w("xai-oauth", "on-demand", 0.1, None),
        ]
    );

    // Unified billing without a reported weekly percentage: the monthly counter is authoritative.
    let unified = json!({ "config": {
        "isUnifiedBillingUser": true,
        "currentPeriod": { "start": "2026-11-23T00:00:00Z", "end": "2026-11-30T00:00:00Z", "type": "WEEKLY" },
    } });
    let monthly = json!({ "config": {
        "billingPeriodStart": "2026-11-01T00:00:00Z", "billingPeriodEnd": "2026-12-01T00:00:00Z",
        "monthlyLimit": { "val": 5000 }, "used": { "val": 1250 },
    } });
    assert_eq!(
        parse_xai(Some(&unified), Some(&monthly), now),
        vec![w(
            "xai-oauth",
            "monthly",
            0.25,
            parse_iso("2026-12-01T00:00:00Z")
        )]
    );
}

#[tokio::test]
async fn fetch_all_queries_logged_in_providers() {
    let (base, log) = serve(json_handler(|r| match r.path.as_str() {
        "/api/oauth/usage" => (
            200,
            json!({ "five_hour": { "utilization": 50, "resets_at": "2026-11-25T15:00:00Z" } })
                .to_string(),
        ),
        "/v1internal:retrieveUserQuota" => (
            200,
            json!({ "buckets": [{ "modelId": "gemini-2.5-pro", "remainingFraction": 0.9 }] })
                .to_string(),
        ),
        _ => (404, "{}".into()),
    }))
    .await;
    let mut store = AuthStore::in_memory();
    store.net.redirect("https://api.anthropic.com", &base);
    store
        .net
        .redirect("https://cloudcode-pa.googleapis.com", &base);
    let cred = |project: Option<&str>| crate::auth::OAuthCred {
        access: "a".into(),
        refresh: "r".into(),
        expires: now_ms() + 3_600_000,
        project_id: project.map(str::to_owned),
        ..Default::default()
    };
    store.insert_oauth("anthropic", cred(None));
    store.insert_oauth("google-gemini-cli", cred(Some("proj-9")));

    let mut out = fetch_all(&store).await;
    out.sort_by(|a, b| a.provider.cmp(&b.provider));
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].provider, "anthropic");
    assert_eq!(out[0].window, "5h");
    assert_eq!(out[1].provider, "google-gemini-cli");
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2);
    let gemini = log
        .iter()
        .find(|r| r.path.starts_with("/v1internal"))
        .unwrap();
    assert_eq!(gemini.method, "POST");
    assert!(gemini.body.contains("proj-9"));
    assert!(
        log.iter()
            .all(|r| r.headers.contains("authorization: bearer a"))
    );
}
