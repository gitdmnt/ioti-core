//! CoinGecko coin pages via the CoinGecko API (omp `scrapers/coingecko.ts`).

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// `n.toLocaleString("en-US", { maximumFractionDigits: 2 })`.
fn locale_number(n: f64) -> String {
    let fixed = format!("{:.2}", n.abs());
    let (int, frac) = fixed.split_once('.').unwrap_or((&fixed, ""));
    let frac = frac.trim_end_matches('0');
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let sign = if n < 0.0 { "-" } else { "" };
    if frac.is_empty() {
        format!("{sign}{grouped}")
    } else {
        format!("{sign}{grouped}.{frac}")
    }
}

/// Price with decimals scaled to its magnitude.
fn format_price(price: f64) -> String {
    if price >= 1000.0 {
        locale_number(price)
    } else if price >= 1.0 {
        format!("{price:.2}")
    } else if price >= 0.01 {
        format!("{price:.4}")
    } else if price >= 0.0001 {
        format!("{price:.6}")
    } else {
        format!("{price:.8}")
    }
}

fn simple(url: &str, md: &str, fetched_at: &str, note: &str) -> Option<RenderResult> {
    Some(build_result(
        md,
        ResultOpts {
            url,
            method: "coingecko",
            fetched_at,
            notes: vec![note.into()],
            ..Default::default()
        },
    ))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:/[a-z]{2})?/coins/([^/?#]+)").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("coingecko.com") {
        return Ok(None);
    }
    let Some(m) = PATH.captures(parsed.path()) else {
        return Ok(None);
    };
    let Ok(coin_id) = urlencoding::decode(&m[1]) else {
        return Ok(None);
    };
    let coin_id = coin_id.into_owned();
    let fetched_at = now_iso();

    let api_url = format!(
        "https://api.coingecko.com/api/v3/coins/{coin_id}?localization=false&tickers=false&community_data=false&developer_data=false"
    );
    let result = load_page(
        &api_url,
        &LoadPageOptions::timeout(timeout).header("Accept", "application/json"),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(simple(
            url,
            &format!(
                "# {coin_id}\n\nCoinGecko market data is currently unavailable for this asset.\n"
            ),
            &fetched_at,
            "CoinGecko API request failed",
        ));
    }
    let Some(coin) = try_parse_json::<Value>(&result.content).filter(|v| !v.is_null()) else {
        return Ok(simple(
            url,
            &format!("# {coin_id}\n\nCoinGecko response could not be parsed for this asset.\n"),
            &fetched_at,
            "CoinGecko API response parsing failed",
        ));
    };
    // omp throws (→ null) when `symbol` is missing.
    let Some(symbol) = coin.get("symbol").and_then(Value::as_str) else {
        return Ok(None);
    };
    let name = match coin.get("name") {
        Some(Value::String(s)) => s.clone(),
        None => "undefined".into(),
        Some(v) => v.to_string(),
    };
    let market = coin.get("market_data");
    let num = |p: &str| market.and_then(|m| m.pointer(p)).and_then(Value::as_f64);
    let truthy_num = |p: &str| num(p).filter(|n| *n != 0.0);

    let mut md = format!("# {name} ({})\n\n", symbol.to_uppercase());
    if let Some(price) = num("/current_price/usd") {
        md += &format!("**Price:** ${}", format_price(price));
        if let Some(change) = num("/price_change_percentage_24h") {
            let sign = if change >= 0.0 { "+" } else { "" };
            md += &format!(" ({sign}{change:.2}% 24h)");
        }
        md += "\n";
    }
    if let Some(cap) = truthy_num("/market_cap/usd") {
        md += &format!("**Market Cap:** ${}\n", format_number(cap));
    }
    if let Some(vol) = truthy_num("/total_volume/usd") {
        md += &format!("**24h Volume:** ${}\n", format_number(vol));
    }
    if let Some(ath) = num("/ath/usd") {
        md += &format!("**All-Time High:** ${}", format_price(ath));
        if let Some(date) = market
            .and_then(|m| m.pointer("/ath_date/usd"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let formatted = chrono::DateTime::parse_from_rfc3339(date)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%b %-d, %Y")
                        .to_string()
                })
                .unwrap_or_else(|_| "Invalid Date".into());
            md += &format!(" ({formatted})");
        }
        md += "\n";
    }
    md += "\n";

    if let Some(circ) = truthy_num("/circulating_supply") {
        md += &format!("**Circulating Supply:** {}", format_number(circ.round()));
        if let Some(max) = truthy_num("/max_supply") {
            md += &format!(
                " / {} ({:.1}%)",
                format_number(max.round()),
                circ / max * 100.0
            );
        } else if let Some(total) = truthy_num("/total_supply") {
            md += &format!(" / {} total", format_number(total.round()));
        }
        md += "\n";
    }
    if let Some(g) = coin
        .get("genesis_date")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        md += &format!("**Launch Date:** {g}\n");
    }
    if let Some(cats) = coin
        .get("categories")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let c: Vec<String> = cats
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect();
        md += &format!("**Categories:** {}\n", c.join(", "));
    }

    let first = |p: &str| {
        coin.pointer(p)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let mut links: Vec<String> = Vec::new();
    if let Some(h) = first("/links/homepage/0") {
        links.push(format!("[Website]({h})"));
    }
    if let Some(b) = first("/links/blockchain_site/0") {
        links.push(format!("[Explorer]({b})"));
    }
    if let Some(g) = first("/links/repos_url/github/0") {
        links.push(format!("[GitHub]({g})"));
    }
    if !links.is_empty() {
        md += &format!("**Links:** {}\n", links.join(" · "));
    }

    if let Some(en) = first("/description/en") {
        let desc = TAG.replace_all(en, "").replace("\r\n", "\n");
        let desc = desc.trim();
        if !desc.is_empty() {
            md += &format!("\n## About\n\n{desc}\n");
        }
    }

    Ok(simple(url, &md, &fetched_at, "Fetched via CoinGecko API"))
}
