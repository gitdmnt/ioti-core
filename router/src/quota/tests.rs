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
        limited: used >= 1.0,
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

/// The live `/api/oauth/usage` shape (2026-11) while no 5-hour window runs: `five_hour` is null,
/// the shared weekly cap also arrives as `limits[]` `weekly_all`, many legacy buckets are null,
/// and `extra_usage` is enabled without a monthly limit. Values are made up.
#[test]
fn claude_usage_without_a_running_five_hour_window() {
    let v = json!({
        "five_hour": null,
        "seven_day": {
            "utilization": 15.0, "resets_at": "2026-12-02T09:00:00.123456+00:00",
            "limit_dollars": null, "used_dollars": null, "remaining_dollars": null, "locked_reason": null,
        },
        "seven_day_oauth_apps": null,
        "seven_day_opus": null,
        "seven_day_sonnet": null,
        "seven_day_cowork": null,
        "pace": null,
        "extra_usage": {
            "is_enabled": true, "monthly_limit": null, "used_credits": null, "utilization": null,
            "currency": null, "decimal_places": null, "disabled_reason": null, "user_disabled": false,
            "spend_limit_reached": false, "credits_can_pay": "no", "credits_ever_enabled": false,
            "daily": null, "weekly": null,
        },
        "limits": [
            { "kind": "weekly_all", "group": "weekly", "percent": 15, "severity": "normal",
              "resets_at": "2026-12-02T09:00:00.123456+00:00", "scope": null, "is_active": false },
            { "kind": "weekly_scoped", "group": "weekly", "percent": 6, "severity": "normal",
              "resets_at": "2026-12-02T09:00:00.123456+00:00",
              "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
              "is_active": false },
        ],
        "spend": { "used": { "amount_minor": 0, "currency": "USD", "exponent": 2 }, "limit": null,
                   "percent": 0, "severity": "normal", "enabled": true },
    });
    let reset = parse_iso("2026-12-02T09:00:00.123456Z");
    assert_eq!(
        parse_claude(&v),
        vec![
            w("anthropic", "5h", 0.0, None),
            w("anthropic", "weekly", 0.15, reset),
            w("anthropic", "weekly-fable", 0.06, reset),
        ]
    );
}

#[test]
fn claude_usage_shared_gates_from_limits() {
    // Legacy buckets missing: the `session` and `weekly_all` rows stand in for them.
    let v = json!({
        "five_hour": null,
        "limits": [
            { "kind": "session", "percent": 30, "resets_at": "2026-11-25T15:00:00Z" },
            { "kind": "weekly_all", "percent": "12", "resets_at": "2026-11-30T00:00:00Z" },
        ],
    });
    assert_eq!(
        parse_claude(&v),
        vec![
            w("anthropic", "5h", 0.3, parse_iso("2026-11-25T15:00:00Z")),
            w(
                "anthropic",
                "weekly",
                0.12,
                parse_iso("2026-11-30T00:00:00Z")
            ),
        ]
    );
    // Without `limits[]` a null bucket proves nothing: no row.
    assert!(parse_claude(&json!({ "five_hour": null })).is_empty());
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

#[test]
fn antigravity_summary_windows() {
    let v = json!({"groups": [{"displayName": "Gemini Models", "buckets": [
        {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.75, "resetTime": "2026-11-25T15:00:00Z"},
        {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0},
        {"bucketId": "disabled", "remainingFraction": 0, "disabled": true},
        {"bucketId": "unknown", "remainingAmount": 5}
    ]}, {"displayName": "Claude and GPT models", "buckets": [
        {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1},
        {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.5}
    ]}]});
    assert_eq!(
        parse_antigravity_summary(&v),
        vec![
            w(
                "antigravity-cli",
                "gemini-5h",
                0.25,
                parse_iso("2026-11-25T15:00:00Z")
            ),
            w("antigravity-cli", "gemini-weekly", 1.0, None),
            w("antigravity-cli", "3p-5h", 0.0, None),
            w("antigravity-cli", "3p-weekly", 0.5, None),
        ]
    );
    assert_eq!(
        parse_antigravity_summary(
            &json!({"buckets": [{"window":"weekly", "remainingFraction":1}]})
        ),
        vec![w("antigravity-cli", "weekly", 0.0, None)]
    );
}

#[tokio::test]
async fn fetch_antigravity_cli_quota_without_project() {
    let (base, log) = serve(json_handler(|r| match r.path.as_str() {
        _ if !r.headers.contains("user-agent: antigravity/hub/") => (403, "{}".into()),
        "/v1internal:retrieveUserQuotaSummary" => (
            200,
            json!({"buckets":[{"bucketId":"weekly", "remainingFraction":0.5}]}).to_string(),
        ),
        _ => (404, "{}".into()),
    }))
    .await;
    let mut store = AuthStore::in_memory();
    store
        .net
        .redirect("https://daily-cloudcode-pa.googleapis.com", &base);
    store.insert_oauth(
        "antigravity-cli",
        crate::auth::OAuthCred {
            access: "a".into(),
            refresh: "r".into(),
            expires: now_ms() + 3_600_000,
            ..Default::default()
        },
    );
    assert_eq!(
        fetch_all(&store).await,
        vec![w("antigravity-cli", "weekly", 0.5, None)]
    );
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert!(log[0].headers.contains("authorization: bearer a"));
    assert_eq!(log[0].method, "POST");
    assert_eq!(log[0].body, "{}");
    assert!(log[0].headers.contains("user-agent: antigravity/hub/"));
}

#[tokio::test]
async fn fetch_all_queries_logged_in_providers() {
    let (base, log) = serve(json_handler(|r| match r.path.as_str() {
        "/api/oauth/usage" => (
            200,
            json!({ "five_hour": { "utilization": 50, "resets_at": "2026-11-25T15:00:00Z" } })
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
    store
        .net
        .redirect("https://daily-cloudcode-pa.googleapis.com", &base);
    let cred = |project: Option<&str>| crate::auth::OAuthCred {
        access: "a".into(),
        refresh: "r".into(),
        expires: now_ms() + 3_600_000,
        project_id: project.map(str::to_owned),
        ..Default::default()
    };
    store.insert_oauth("anthropic", cred(None));
    // Logins without a quota API here (Antigravity) are skipped.
    store.insert_oauth("google-antigravity", cred(Some("proj-9")));

    let out = fetch_all(&store).await;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].provider, "anthropic");
    assert_eq!(out[0].window, "5h");
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].path, "/api/oauth/usage");
    assert!(log[0].headers.contains("authorization: bearer a"));
}

fn hmap(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn claude_unified_headers() {
    // Shape of a live Claude Max response (2026-11-25), plus a 5h window.
    let h = hmap(&[
        ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
        ("anthropic-ratelimit-unified-5h-reset", "1795640400"),
        ("anthropic-ratelimit-unified-5h-status", "allowed"),
        ("anthropic-ratelimit-unified-7d-utilization", "0.12"),
        ("anthropic-ratelimit-unified-7d-reset", "1796191200"),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("anthropic-ratelimit-unified-fallback-percentage", "0.5"),
        ("anthropic-ratelimit-unified-overage-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day",
        ),
        ("anthropic-ratelimit-unified-reset", "1796191200"),
        ("anthropic-ratelimit-unified-status", "allowed"),
    ]);
    assert_eq!(
        from_headers(&h, 0),
        vec![
            w("anthropic", "5h", 0.42, Some(1_795_640_400_000)),
            w("anthropic", "weekly", 0.12, Some(1_796_191_200_000)),
        ]
    );
    assert!(from_headers(&hmap(&[("anthropic-ratelimit-requests-limit", "50")]), 0).is_empty());
}

#[test]
fn claude_rejection_marks_the_binding_window() {
    let h = hmap(&[
        ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
        ("anthropic-ratelimit-unified-5h-reset", "1795640400"),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-utilization", "0.5"),
        ("anthropic-ratelimit-unified-7d-reset", "1796191200"),
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour",
        ),
        ("anthropic-ratelimit-unified-reset", "1795640400"),
    ]);
    let out = from_headers(&h, 0);
    assert!(out[0].limited && out[0].window == "5h");
    assert!(!out[1].limited);
    assert_eq!(limit_hit(&out).unwrap().window, "5h");

    // A 429 carrying only the rejection triple still yields the window.
    let h = hmap(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day",
        ),
        ("anthropic-ratelimit-unified-reset", "1796191200"),
    ]);
    assert_eq!(
        from_headers(&h, 0),
        vec![w("anthropic", "weekly", 1.0, Some(1_796_191_200_000))]
    );
}

#[test]
fn codex_headers() {
    // Live ChatGPT Plus response headers (2026-11-25).
    let h = hmap(&[
        ("x-codex-active-limit", "premium"),
        ("x-codex-plan-type", "plus"),
        ("x-codex-primary-over-secondary-limit-percent", "0"),
        ("x-codex-primary-reset-after-seconds", "13206"),
        ("x-codex-primary-reset-at", "1795634541"),
        ("x-codex-primary-used-percent", "0"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-secondary-reset-after-seconds", "243150"),
        ("x-codex-secondary-reset-at", "1795864486"),
        ("x-codex-secondary-used-percent", "7"),
        ("x-codex-secondary-window-minutes", "10080"),
    ]);
    assert_eq!(
        from_headers(&h, 0),
        vec![
            w("openai-codex", "5h", 0.0, Some(1_795_634_541_000)),
            w("openai-codex", "weekly", 0.07, Some(1_795_864_486_000)),
        ]
    );
    // reset-after-seconds is the fallback; an unknown window keeps its slot name.
    let h = hmap(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-after-seconds", "60"),
    ]);
    let out = from_headers(&h, 1_000);
    assert_eq!(out, vec![w("openai-codex", "primary", 1.0, Some(61_000))]);
    assert!(out[0].limited);
}

#[test]
fn codex_usage_limit_body() {
    let body = r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_at":1795864486}}"#;
    // The window whose reset the body names.
    let mut ws = vec![
        w("openai-codex", "5h", 0.4, Some(1_795_634_541_000)),
        w("openai-codex", "weekly", 0.98, Some(1_795_864_486_000)),
    ];
    apply_rejection(&mut ws, body);
    assert_eq!(
        ws.iter().map(|w| w.limited).collect::<Vec<_>>(),
        [false, true]
    );
    // Without a matching reset, the fullest window.
    let mut ws = vec![
        w("openai-codex", "5h", 0.9, None),
        w("openai-codex", "weekly", 0.3, None),
    ];
    apply_rejection(&mut ws, body);
    assert!(ws[0].limited && !ws[1].limited);
    assert_eq!(ws[0].resets_at, Some(1_795_864_486_000));
    // No headers at all.
    let mut ws = Vec::new();
    apply_rejection(&mut ws, body);
    assert_eq!(
        ws,
        vec![w(
            "openai-codex",
            "usage-limit",
            1.0,
            Some(1_795_864_486_000)
        )]
    );
    // A plain throttle is not a usage limit.
    let mut ws = vec![w("openai-codex", "5h", 0.2, None)];
    apply_rejection(&mut ws, r#"{"error":{"type":"rate_limit_exceeded"}}"#);
    apply_rejection(&mut ws, "slow down");
    assert!(limit_hit(&ws).is_none());
}

#[test]
fn iso_formatting() {
    assert_eq!(fmt_iso(0), "1970-01-01T00:00:00Z");
    assert_eq!(fmt_iso(1_796_191_200_000), "2026-12-02T06:00:00Z");
    assert_eq!(
        parse_iso(&fmt_iso(1_795_640_400_000)),
        Some(1_795_640_400_000)
    );
}
