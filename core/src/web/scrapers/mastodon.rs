//! Mastodon / Fediverse posts and profiles (omp `web/scrapers/mastodon.ts`) via `/api/v1`,
//! after probing `/api/v1/instance` to confirm the host runs Mastodon.

use std::sync::LazyLock;
use std::time::Duration;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::utils::{PlatformProbeCache, is_conclusive_probe_status};
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, cancellable, format_number,
    html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

static MASTODON_PROBES: PlatformProbeCache = PlatformProbeCache::new();

/// Shared probe deadline (seconds); fixed so no single caller's budget decides the verdict for all.
const MASTODON_PROBE_TIMEOUT_S: f64 = 5.0;

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// Whether `hostname` runs Mastodon; conclusive verdicts are memoized per host. The probe runs
/// detached, carrying no caller's cancel or timeout; the caller's cancel or deadline ends only its
/// own wait (`Ok(None)` on deadline, like omp's rejected wait).
async fn is_mastodon_instance(
    hostname: &str,
    timeout: f64,
    cancel: &CancellationToken,
) -> Result<Option<bool>, Aborted> {
    let host = hostname.to_string();
    let probe = crate::web::guard::spawn(async move {
        let probe_host = host.clone();
        MASTODON_PROBES
            .resolve(&host, async move {
                let opts = LoadPageOptions::timeout(MASTODON_PROBE_TIMEOUT_S)
                    .header("Accept", "application/json");
                let Ok(result) = load_page(
                    &format!("https://{probe_host}/api/v1/instance"),
                    &opts,
                    &CancellationToken::new(),
                )
                .await
                else {
                    return Ok(None);
                };
                if !result.ok {
                    return Ok(is_conclusive_probe_status(result.status).then_some(false));
                }
                // Mastodon instances return a uri/domain field
                let data = try_parse_json::<Value>(&result.content).unwrap_or(Value::Null);
                let truthy = |v: &Value| match v {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                };
                Ok(Some(
                    truthy(&data["uri"]) || truthy(&data["domain"]) || truthy(&data["title"]),
                ))
            })
            .await
    });
    let deadline = Duration::from_secs_f64(timeout.clamp(0.0, MASTODON_PROBE_TIMEOUT_S));
    match cancellable(cancel, tokio::time::timeout(deadline, probe)).await? {
        Ok(Ok(Ok(v))) => Ok(Some(v)),
        _ => Ok(None),
    }
}

/// `toLocaleDateString("en-US", {year, month: "short", day, hour: "2-digit", minute: "2-digit"})`.
fn format_date(iso_date: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(iso_date) {
        Ok(d) => d
            .with_timezone(&chrono::Local)
            .format("%b %-d, %Y, %I:%M %p")
            .to_string(),
        Err(_) => "Invalid Date".into(),
    }
}

fn s<'v>(v: &'v Value, key: &str) -> &'v str {
    v[key].as_str().unwrap_or("")
}

fn or_username(account: &Value) -> &str {
    Some(s(account, "display_name"))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| s(account, "username"))
}

fn n(v: &Value, key: &str) -> f64 {
    v[key].as_f64().unwrap_or(0.0)
}

fn int(f: f64) -> String {
    if f.fract() == 0.0 {
        format!("{}", f as i64)
    } else {
        f.to_string()
    }
}

/// Format a status/post as markdown.
fn format_status(status: &Value, is_reblog: bool) -> String {
    // Handle reblogs (boosts)
    if status["reblog"].is_object() && !is_reblog {
        let mut md = format!("🔁 **{}** boosted:\n\n", or_username(&status["account"]));
        md.push_str(&format_status(&status["reblog"], true));
        return md;
    }
    let account = &status["account"];
    let mut md = String::new();
    if !is_reblog {
        md.push_str(&format!("# Post by {}\n\n", or_username(account)));
    }
    md.push_str(&format!("**@{}**", s(account, "acct")));
    if account["bot"].as_bool() == Some(true) {
        md.push_str(" 🤖");
    }
    md.push_str(&format!(" · {}", format_date(s(status, "created_at"))));
    let visibility = status["visibility"].as_str().unwrap_or("undefined");
    if visibility != "public" {
        md.push_str(&format!(" · {visibility}"));
    }
    md.push_str("\n\n");

    let spoiler = s(status, "spoiler_text");
    if !spoiler.is_empty() {
        md.push_str(&format!("> ⚠️ **CW:** {spoiler}\n\n"));
    }
    md.push_str(&format!(
        "{}\n\n",
        html_to_basic_markdown(s(status, "content"))
    ));

    let poll = &status["poll"];
    if poll.is_object() {
        md.push_str("**Poll:**\n");
        let total = n(poll, "votes_count");
        for option in poll["options"].as_array().into_iter().flatten() {
            let votes = n(option, "votes_count");
            let pct = if total > 0.0 {
                format!("{:.1}", votes / total * 100.0)
            } else {
                "0".into()
            };
            md.push_str(&format!(
                "- {} ({pct}%, {} votes)\n",
                s(option, "title"),
                int(votes)
            ));
        }
        let closed = if poll["expired"].as_bool() == Some(true) {
            " (closed)"
        } else {
            ""
        };
        md.push_str(&format!("Total: {} votes{closed}\n\n", int(total)));
    }

    if let Some(media) = status["media_attachments"].as_array()
        && !media.is_empty()
    {
        md.push_str("**Attachments:**\n");
        for m in media {
            let desc = Some(s(m, "description"))
                .filter(|d| !d.is_empty())
                .map(|d| format!(" - {d}"))
                .unwrap_or_default();
            md.push_str(&format!("- [{}]({}){desc}\n", s(m, "type"), s(m, "url")));
        }
        md.push('\n');
    }

    md.push_str("---\n");
    md.push_str(&format!(
        "💬 {} replies · ",
        format_number(n(status, "replies_count"))
    ));
    md.push_str(&format!(
        "🔁 {} boosts · ",
        format_number(n(status, "reblogs_count"))
    ));
    md.push_str(&format!(
        "⭐ {} favorites\n",
        format_number(n(status, "favourites_count"))
    ));
    md
}

/// Format an account/profile as markdown.
fn format_account(account: &Value) -> String {
    let mut md = format!("# {}\n\n", or_username(account));
    md.push_str(&format!("**@{}**", s(account, "acct")));
    if account["bot"].as_bool() == Some(true) {
        md.push_str(" 🤖 Bot");
    }
    md.push_str("\n\n");

    let note = s(account, "note");
    if !note.is_empty() {
        let bio = html_to_basic_markdown(note);
        if !bio.is_empty() && bio != s(account, "display_name") {
            md.push_str(&format!("{bio}\n\n"));
        }
    }

    md.push_str(&format!(
        "**Followers:** {} · ",
        format_number(n(account, "followers_count"))
    ));
    md.push_str(&format!(
        "**Following:** {} · ",
        format_number(n(account, "following_count"))
    ));
    md.push_str(&format!(
        "**Posts:** {}\n\n",
        format_number(n(account, "statuses_count"))
    ));
    md.push_str(&format!(
        "**Joined:** {}\n",
        format_date(s(account, "created_at"))
    ));
    md.push_str(&format!("**Profile:** {}\n", s(account, "url")));

    if let Some(fields) = account["fields"].as_array()
        && !fields.is_empty()
    {
        md.push_str("\n**Profile Fields:**\n");
        for field in fields {
            md.push_str(&format!(
                "- **{}:** {}\n",
                s(field, "name"),
                html_to_basic_markdown(s(field, "value"))
            ));
        }
    }
    md
}

/// JS `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static POST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/@([^/]+)/(\d+)$").unwrap());
    static PROFILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/@([^/]+)$").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let post_match = POST.captures(parsed.path());
    let profile_match = PROFILE.captures(parsed.path());
    if post_match.is_none() && profile_match.is_none() {
        return Ok(None);
    }
    let instance = parsed.host_str().unwrap_or("").to_string();
    if is_mastodon_instance(&instance, timeout, &cx.cancel).await? != Some(true) {
        return Ok(None);
    }
    let fetched_at = now_iso();
    let opts = LoadPageOptions::timeout(timeout).header("Accept", "application/json");
    let note = vec![format!("Fetched via Mastodon API ({instance})")];

    if let Some(m) = post_match {
        let api_url = format!("https://{instance}/api/v1/statuses/{}", &m[2]);
        let result = load_page(&api_url, &opts, &cx.cancel).await?;
        if !result.ok {
            return Ok(None);
        }
        let Some(status) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let md = format_status(&status, false);
        let final_url = Some(s(&status, "url"))
            .filter(|u| !u.is_empty())
            .unwrap_or(url);
        return Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                final_url: Some(final_url),
                method: "mastodon",
                fetched_at: &fetched_at,
                notes: note,
                ..Default::default()
            },
        )));
    }

    let Some(m) = profile_match else {
        return Ok(None);
    };
    let lookup_url = format!(
        "https://{instance}/api/v1/accounts/lookup?acct={}",
        encode_uri_component(&m[1])
    );
    let result = load_page(&lookup_url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(account) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let account_id = match &account["id"] {
        Value::String(id) => id.clone(),
        Value::Null => "undefined".into(),
        other => other.to_string(),
    };
    let statuses_url = format!(
        "https://{instance}/api/v1/accounts/{account_id}/statuses?limit=5&exclude_replies=true"
    );
    let statuses_result = load_page(&statuses_url, &opts, &cx.cancel).await?;

    let mut md = format_account(&account);
    if statuses_result.ok
        && let Some(Value::Array(statuses)) = try_parse_json::<Value>(&statuses_result.content)
        && !statuses.is_empty()
    {
        md.push_str("\n---\n\n## Recent Posts\n\n");
        for status in statuses.iter().take(5) {
            md.push_str(&format!("### {}\n\n", format_date(s(status, "created_at"))));
            md.push_str(&format!(
                "{}\n\n",
                html_to_basic_markdown(s(status, "content"))
            ));
            md.push_str(&format!(
                "💬 {} · 🔁 {} · ⭐ {}\n\n",
                int(n(status, "replies_count")),
                int(n(status, "reblogs_count")),
                int(n(status, "favourites_count"))
            ));
        }
    }
    let final_url = Some(s(&account, "url"))
        .filter(|u| !u.is_empty())
        .unwrap_or(url);
    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(final_url),
            method: "mastodon",
            fetched_at: &fetched_at,
            notes: note,
            ..Default::default()
        },
    )))
}
