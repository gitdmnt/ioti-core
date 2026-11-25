//! SEC EDGAR company pages via the data.sec.gov submissions API (omp `scrapers/sec-edgar.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

/// SEC requires an identifying User-Agent.
const USER_AGENT: &str = concat!("harness/", env!("CARGO_PKG_VERSION"));
const KEY_FORMS: [&str; 6] = ["10-K", "10-K/A", "10-Q", "10-Q/A", "8-K", "8-K/A"];

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// Digits only, left-padded to 10.
fn normalize_cik(cik: &str) -> String {
    let cleaned: String = cik.chars().filter(char::is_ascii_digit).collect();
    format!("{cleaned:0>10}")
}

fn extract_cik(parsed: &url::Url) -> Option<String> {
    static CIK_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)/cik/(\d+)").unwrap());
    static SUBMISSIONS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)/submissions/CIK(\d+)\.json").unwrap());
    static ARCHIVES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/Archives/edgar/data/(\d+)/?$").unwrap());
    if !parsed.host_str().unwrap_or("").contains("sec.gov") {
        return None;
    }
    let param = |name: &str| {
        parsed
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
            .filter(|v| !v.is_empty())
    };
    if let Some(c) = param("CIK").or_else(|| param("cik")) {
        return Some(normalize_cik(&c));
    }
    let path = parsed.path();
    if let Some(c) = CIK_PATH
        .captures(path)
        .or_else(|| SUBMISSIONS.captures(path))
    {
        return Some(normalize_cik(&c[1]));
    }
    // Company-name search: no CIK yet.
    if path.contains("/cgi-bin/browse-edgar") && param("company").is_some() {
        return None;
    }
    // Only the company's filing directory; deeper paths name a filing the generic reader fetches.
    ARCHIVES.captures(path).map(|c| normalize_cik(&c[1]))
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

fn format_address(addr: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    for k in ["street1", "street2"] {
        if let Some(v) = s(addr, k) {
            parts.push(v.to_string());
        }
    }
    let city: Vec<&str> = ["city", "stateOrCountry", "zipCode"]
        .iter()
        .filter_map(|k| s(addr, k))
        .collect();
    if !city.is_empty() {
        parts.push(city.join(", "));
    }
    parts.join("\n")
}

struct Filing {
    accession_number: String,
    filing_date: String,
    form: String,
    primary_document: String,
    primary_doc_description: Option<String>,
}

fn get_recent_filings(recent: &Value, form_types: &[&str], limit: usize) -> Vec<Filing> {
    let col = |k: &str, i: usize| recent.get(k).and_then(|a| a.get(i));
    let forms = recent
        .get("form")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for (i, form) in forms.iter().enumerate() {
        if out.len() >= limit {
            break;
        }
        let form = js(Some(form));
        if form_types.is_empty() || form_types.contains(&form.as_str()) {
            out.push(Filing {
                accession_number: js(col("accessionNumber", i)),
                filing_date: js(col("filingDate", i)),
                primary_document: js(col("primaryDocument", i)),
                primary_doc_description: col("primaryDocDescription", i)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                form,
            });
        }
    }
    out
}

fn build_filing_url(cik: &str, accession: &str, document: &str) -> String {
    let cik_num = cik.parse::<u64>().unwrap_or(0);
    format!(
        "https://www.sec.gov/Archives/edgar/data/{cik_num}/{}/{document}",
        accession.replace('-', "")
    )
}

fn filing_table(md: &mut String, cik: &str, filings: &[Filing]) {
    *md += "| Date | Form | Description |\n";
    *md += "|------|------|-------------|\n";
    for f in filings {
        let url = build_filing_url(cik, &f.accession_number, &f.primary_document);
        let desc = f.primary_doc_description.as_deref().unwrap_or(&f.form);
        *md += &format!("| {} | [{}]({url}) | {desc} |\n", f.filing_date, f.form);
    }
    *md += "\n";
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let Some(cik) = extract_cik(&parsed) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!("https://data.sec.gov/submissions/CIK{cik}.json");
    let result = load_page(
        &api_url,
        &LoadPageOptions::timeout(timeout)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json"),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(company) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    // omp throws (→ null) without `filings.recent.form`.
    let Some(recent) = company
        .pointer("/filings/recent")
        .filter(|r| r.get("form").is_some_and(Value::is_array))
    else {
        return Ok(None);
    };
    let name = js(company.get("name"));
    let list = |k: &str| -> Vec<String> {
        company
            .get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| js(Some(v))).collect())
            .unwrap_or_default()
    };

    let mut md = format!("# {name}\n\n");
    md += &format!("**CIK:** {}", js(company.get("cik")));
    let tickers = list("tickers");
    if !tickers.is_empty() {
        let plural = if tickers.len() > 1 { "s" } else { "" };
        md += &format!(" · **Ticker{plural}:** {}", tickers.join(", "));
    }
    let exchanges = list("exchanges");
    if !exchanges.is_empty() {
        md += &format!(" ({})", exchanges.join(", "));
    }
    md += "\n";
    if let Some(e) = s(&company, "entityType") {
        md += &format!("**Entity Type:** {e}\n");
    }
    if let Some(sic) = s(&company, "sic") {
        md += &format!("**SIC:** {sic} - {}\n", js(company.get("sicDescription")));
    }
    if let Some(st) = s(&company, "stateOfIncorporation") {
        md += &format!("**State of Incorporation:** {st}\n");
    }
    if let Some(ein) = s(&company, "ein") {
        md += &format!("**EIN:** {ein}\n");
    }
    if let Some(fy) = s(&company, "fiscalYearEnd") {
        let split = fy.char_indices().nth(2).map_or(fy.len(), |(i, _)| i);
        md += &format!("**Fiscal Year End:** {}/{}\n", &fy[..split], &fy[split..]);
    }
    md += "\n";

    if let Some(business) = company
        .pointer("/addresses/business")
        .filter(|b| b.is_object())
    {
        let addr = format_address(business);
        if !addr.is_empty() {
            md += &format!("## Business Address\n\n{addr}\n\n");
        }
    }

    let key_filings = get_recent_filings(recent, &KEY_FORMS, 15);
    if !key_filings.is_empty() {
        md += "## Recent Filings (10-K, 10-Q, 8-K)\n\n";
        filing_table(&mut md, &cik, &key_filings);
    }
    let all_filings = get_recent_filings(recent, &[], 20);
    if !all_filings.is_empty() {
        md += "## All Recent Filings\n\n";
        filing_table(&mut md, &cik, &all_filings);
    }

    md += "## Links\n\n";
    md += &format!(
        "- [SEC EDGAR Filings](https://www.sec.gov/cgi-bin/browse-edgar?action=getcompany&CIK={cik}&type=&dateb=&owner=include&count=40)\n"
    );
    md += &format!(
        "- [Company Search](https://www.sec.gov/cgi-bin/browse-edgar?company={}&CIK=&type=&owner=include&count=40&action=getcompany)\n",
        urlencoding::encode(&name)
    );

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "sec-edgar",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via SEC EDGAR API".into()],
            ..Default::default()
        },
    )))
}
