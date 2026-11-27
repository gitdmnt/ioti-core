//! Stack Exchange network questions (omp `web/scrapers/stackoverflow.ts`) via the
//! `api.stackexchange.com/2.3` API: stackoverflow.com, `*.stackexchange.com`, superuser.com, ...

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date_ms,
    html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

/// Standalone SE network sites (not `*.stackexchange.com` subdomains).
const STANDALONE_SE_SITES: [(&str, &str); 6] = [
    ("stackoverflow.com", "stackoverflow"),
    ("superuser.com", "superuser"),
    ("serverfault.com", "serverfault"),
    ("askubuntu.com", "askubuntu"),
    ("mathoverflow.net", "mathoverflow"),
    ("stackapps.com", "stackapps"),
];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// API `site` parameter of a Stack Exchange hostname.
fn site_param(hostname: &str) -> Option<String> {
    static SE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([a-z0-9-]+)\.stackexchange\.com$").unwrap());
    let host = hostname.strip_prefix("www.").unwrap_or(hostname);
    if let Some((_, site)) = STANDALONE_SE_SITES.iter().find(|(h, _)| *h == host) {
        return Some(site.to_string());
    }
    SE.captures(host).map(|c| c[1].to_string())
}

fn num(v: &Value) -> String {
    match v.as_f64() {
        Some(n) if n.fract() == 0.0 => format!("{}", n as i64),
        Some(n) => n.to_string(),
        None => "undefined".into(),
    }
}

fn name(v: &Value) -> &str {
    v["owner"]["display_name"].as_str().unwrap_or("undefined")
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static QID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/questions/(\d+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let Some(site) = site_param(parsed.host_str().unwrap_or("")) else {
        return Ok(None);
    };
    let Some(m) = QID.captures(parsed.path()) else {
        return Ok(None);
    };
    let question_id = &m[1];
    let fetched_at = now_iso();
    let opts = LoadPageOptions::timeout(timeout);

    let api_url = format!(
        "https://api.stackexchange.com/2.3/questions/{question_id}?order=desc&sort=votes&site={site}&filter=withbody"
    );
    let q_result = load_page(&api_url, &opts, &cx.cancel).await?;
    if !q_result.ok {
        return Ok(None);
    }
    let Some(q_data) = try_parse_json::<Value>(&q_result.content) else {
        return Ok(None);
    };
    let Some(question) = q_data["items"].as_array().and_then(|a| a.first()) else {
        return Ok(None);
    };

    let tags: Vec<&str> = question["tags"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut md = format!(
        "# {}\n\n",
        question["title"].as_str().unwrap_or("undefined")
    );
    md.push_str(&format!(
        "**Score:** {} · **Answers:** {}",
        num(&question["score"]),
        num(&question["answer_count"])
    ));
    if question["is_answered"].as_bool() == Some(true) {
        md.push_str(" (Answered)");
    }
    md.push_str(&format!("\n**Tags:** {}\n", tags.join(", ")));
    let created = question["creation_date"].as_i64().unwrap_or(0) * 1000;
    md.push_str(&format!(
        "**Asked by:** {} · {}\n\n",
        name(question),
        format_iso_date_ms(created)
    ));
    md.push_str(&format!(
        "---\n\n## Question\n\n{}\n\n",
        html_to_basic_markdown(question["body"].as_str().unwrap_or(""))
    ));

    let a_url = format!(
        "https://api.stackexchange.com/2.3/questions/{question_id}/answers?order=desc&sort=votes&site={site}&filter=withbody"
    );
    let a_result = load_page(&a_url, &opts, &cx.cancel).await?;
    if a_result.ok
        && let Some(a_data) = try_parse_json::<Value>(&a_result.content)
        && let Some(items) = a_data["items"].as_array()
        && !items.is_empty()
    {
        md.push_str("---\n\n## Answers\n\n");
        for answer in items.iter().take(5) {
            let accepted = if answer["is_accepted"].as_bool() == Some(true) {
                " (Accepted)"
            } else {
                ""
            };
            md.push_str(&format!(
                "### Score: {}{accepted} · by {}\n\n",
                num(&answer["score"]),
                name(answer)
            ));
            md.push_str(&format!(
                "{}\n\n---\n\n",
                html_to_basic_markdown(answer["body"].as_str().unwrap_or(""))
            ));
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "stackexchange",
            fetched_at: &fetched_at,
            notes: vec![format!("Fetched via Stack Exchange API (site={site})")],
            ..Default::default()
        },
    )))
}
