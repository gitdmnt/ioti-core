//! OpenCorporates company pages via the OpenCorporates API (omp `scrapers/opencorporates.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn s<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => true,
    }
}

fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/companies/([^/]+)/([^/]+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed
        .host_str()
        .unwrap_or("")
        .contains("opencorporates.com")
    {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let (Ok(jurisdiction), Ok(company_number)) =
        (urlencoding::decode(&m[1]), urlencoding::decode(&m[2]))
    else {
        return Ok(None);
    };
    let (jurisdiction, company_number) = (jurisdiction.into_owned(), company_number.into_owned());
    let fetched_at = now_iso();

    let fallback = |message: &str, note: &str| {
        Ok(Some(build_result(
            &format!(
                "# OpenCorporates Company\n\n**Jurisdiction:** {}\n**Company Number:** {company_number}\n\n{message}\n",
                jurisdiction.to_uppercase()
            ),
            ResultOpts {
                url,
                method: "opencorporates",
                fetched_at: &fetched_at,
                notes: vec![note.into()],
                ..Default::default()
            },
        )))
    };

    let api_url =
        format!("https://api.opencorporates.com/v0.4/companies/{jurisdiction}/{company_number}");
    let result = load_page(
        &api_url,
        &LoadPageOptions::timeout(timeout).header("Accept", "application/json"),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return fallback(
            "OpenCorporates API request failed. Company details are currently unavailable.",
            "OpenCorporates API request failed",
        );
    }
    let Some(data) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return fallback(
            "OpenCorporates response could not be parsed.",
            "OpenCorporates API response parsing failed",
        );
    };
    let Some(company) = data.pointer("/results/company").filter(|c| truthy(Some(c))) else {
        return fallback(
            "Company details were not available from the OpenCorporates API.",
            "OpenCorporates company payload was missing",
        );
    };
    // omp throws (→ null) when `jurisdiction_code` is missing.
    let Some(jurisdiction_code) = company.get("jurisdiction_code").and_then(Value::as_str) else {
        return Ok(None);
    };

    let mut md = format!("# {}\n\n", js(company.get("name")));
    md += "| Field | Value |\n|-------|-------|\n";
    md += &format!(
        "| **Company Number** | {} |\n",
        js(company.get("company_number"))
    );
    md += &format!(
        "| **Jurisdiction** | {} |\n",
        jurisdiction_code.to_uppercase()
    );
    for (k, label) in [
        ("current_status", "Status"),
        ("company_type", "Company Type"),
        ("incorporation_date", "Incorporated"),
        ("dissolution_date", "Dissolved"),
    ] {
        if let Some(v) = s(company, k) {
            md += &format!("| **{label}** | {v} |\n");
        }
    }
    if let Some(b) = s(company, "branch") {
        let status = s(company, "branch_status")
            .map(|st| format!(" ({st})"))
            .unwrap_or_default();
        md += &format!("| **Branch** | {b}{status} |\n");
    }
    if let Some(n) = s(company, "native_company_number")
        && Some(n) != company.get("company_number").and_then(Value::as_str)
    {
        md += &format!("| **Native Number** | {n} |\n");
    }
    md += "\n";

    if let Some(full) = s(company, "registered_address_in_full") {
        md += &format!("## Registered Address\n\n{full}\n\n");
    } else if let Some(addr) = company
        .get("registered_address")
        .filter(|a| truthy(Some(a)))
    {
        let parts: Vec<&str> = [
            "street_address",
            "locality",
            "region",
            "postal_code",
            "country",
        ]
        .iter()
        .filter_map(|k| s(addr, k))
        .collect();
        if !parts.is_empty() {
            md += &format!("## Registered Address\n\n{}\n\n", parts.join(", "));
        }
    }

    if let Some(agent) = s(company, "agent_name") {
        md += &format!("## Registered Agent\n\n**{agent}**");
        if let Some(a) = s(company, "agent_address") {
            md += &format!("\n{a}");
        }
        md += "\n\n";
    }

    let officers: Vec<&Value> = arr(company.get("officers"))
        .iter()
        .filter_map(|o| o.get("officer").filter(|v| v.is_object()))
        .collect();
    if !officers.is_empty() {
        let inactive = |o: &Value| truthy(o.get("inactive")) || truthy(o.get("end_date"));
        let active: Vec<&Value> = officers.iter().copied().filter(|o| !inactive(o)).collect();
        let former: Vec<&Value> = officers.iter().copied().filter(|o| inactive(o)).collect();
        if !active.is_empty() {
            md += &format!("## Current Officers ({})\n\n", active.len());
            for o in &active {
                md += &format!("- **{}**", js(o.get("name")));
                if let Some(p) = s(o, "position") {
                    md += &format!(" - {p}");
                }
                if let Some(d) = s(o, "start_date") {
                    md += &format!(" (since {d})");
                }
                if let Some(oc) = s(o, "occupation") {
                    md += &format!(" [{oc}]");
                }
                if let Some(n) = s(o, "nationality") {
                    md += &format!(" ({n})");
                }
                md += "\n";
            }
            md += "\n";
        }
        if !former.is_empty() {
            md += &format!("## Former Officers ({})\n\n", former.len());
            for o in former.iter().take(10) {
                md += &format!("- **{}**", js(o.get("name")));
                if let Some(p) = s(o, "position") {
                    md += &format!(" - {p}");
                }
                match (s(o, "start_date"), s(o, "end_date")) {
                    (Some(st), Some(e)) => md += &format!(" ({st} to {e})"),
                    (None, Some(e)) => md += &format!(" (until {e})"),
                    _ => {}
                }
                md += "\n";
            }
            if former.len() > 10 {
                md += &format!("\n[…{} former officers elided…]\n", former.len() - 10);
            }
            md += "\n";
        }
    }

    let codes = arr(company.get("industry_codes"));
    if !codes.is_empty() {
        md += "## Industry Codes\n\n";
        for ic in codes {
            md += &format!("- **{}**", js(ic.get("code")));
            if let Some(d) = s(ic, "description") {
                md += &format!(": {d}");
            }
            if let Some(c) = s(ic, "code_scheme_name") {
                md += &format!(" ({c})");
            }
            md += "\n";
        }
        md += "\n";
    }

    let ids = arr(company.get("identifiers"));
    if !ids.is_empty() {
        md += "## Identifiers\n\n";
        for id in ids {
            let system = s(id, "identifier_system_name")
                .map(str::to_string)
                .unwrap_or_else(|| js(id.get("identifier_system_code")));
            md += &format!("- **{system}**: {}\n", js(id.get("identifier_uid")));
        }
        md += "\n";
    }

    let previous = arr(company.get("previous_names"));
    if !previous.is_empty() {
        md += "## Previous Names\n\n";
        for pn in previous {
            md += &format!("- {}", js(pn.get("company_name")));
            if let Some(d) = s(pn, "con_date") {
                md += &format!(" (until {d})");
            }
            md += "\n";
        }
        md += "\n";
    }

    let alternative = arr(company.get("alternative_names"));
    if !alternative.is_empty() {
        md += "## Alternative Names\n\n";
        for an in alternative {
            md += &format!("- {}", js(an.get("company_name")));
            if let Some(t) = s(an, "type") {
                md += &format!(" ({t})");
            }
            md += "\n";
        }
        md += "\n";
    }

    md += "---\n\n";
    if let Some(source) = company.get("source")
        && let Some(p) = s(source, "publisher")
    {
        md += &format!("**Source:** {p}");
        if let Some(u) = s(source, "url") {
            md += &format!(" ([registry]({u}))");
        }
        md += "\n";
    }
    if let Some(r) = s(company, "registry_url") {
        md += &format!("**Official Registry:** {r}\n");
    }
    if let Some(r) = s(company, "retrieved_at") {
        md += &format!("**Data Retrieved:** {r}\n");
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            final_url: Some(s(company, "opencorporates_url").unwrap_or(url)),
            method: "opencorporates",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via OpenCorporates API".into()],
            ..Default::default()
        },
    )))
}
