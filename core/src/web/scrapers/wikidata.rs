//! Wikidata entities via the EntityData API (omp `scrapers/wikidata.ts`).

use std::collections::HashMap;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_number, load_page,
    now_iso, try_parse_json,
};

/// Common property IDs mapped to readable names.
const PROPERTY_LABELS: &[(&str, &str)] = &[
    ("P31", "Instance of"),
    ("P279", "Subclass of"),
    ("P17", "Country"),
    ("P131", "Located in"),
    ("P625", "Coordinates"),
    ("P18", "Image"),
    ("P154", "Logo"),
    ("P571", "Founded"),
    ("P576", "Dissolved"),
    ("P169", "CEO"),
    ("P112", "Founded by"),
    ("P159", "Headquarters"),
    ("P452", "Industry"),
    ("P1128", "Employees"),
    ("P2139", "Revenue"),
    ("P856", "Website"),
    ("P21", "Sex/Gender"),
    ("P27", "Citizenship"),
    ("P569", "Born"),
    ("P570", "Died"),
    ("P19", "Birthplace"),
    ("P20", "Death place"),
    ("P106", "Occupation"),
    ("P108", "Employer"),
    ("P69", "Educated at"),
    ("P22", "Father"),
    ("P25", "Mother"),
    ("P26", "Spouse"),
    ("P40", "Child"),
    ("P166", "Award"),
    ("P136", "Genre"),
    ("P495", "Country of origin"),
    ("P577", "Publication date"),
    ("P50", "Author"),
    ("P123", "Publisher"),
    ("P364", "Original language"),
    ("P86", "Composer"),
    ("P57", "Director"),
    ("P161", "Cast member"),
    ("P170", "Creator"),
    ("P178", "Developer"),
    ("P275", "License"),
    ("P306", "Operating system"),
    ("P277", "Programming language"),
    ("P348", "Version"),
    ("P1566", "GeoNames ID"),
    ("P214", "VIAF ID"),
    ("P227", "GND ID"),
    ("P213", "ISNI"),
    ("P496", "ORCID"),
];
const NOTABLE_SITES: [&str; 6] = ["enwiki", "dewiki", "frwiki", "eswiki", "jawiki", "zhwiki"];
const MAX_PROPS: usize = 50;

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

/// Preferred language, else the first available value.
fn get_localized_value(values: Option<&Value>, lang: &str) -> Option<String> {
    let map = values?.as_object()?;
    if let Some(v) = map.get(lang).filter(|v| !v.is_null()) {
        return Some(js(v.get("value")));
    }
    map.values()
        .next()
        .and_then(|v| v.get("value"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn get_localized_aliases(aliases: Option<&Value>, lang: &str) -> Vec<String> {
    aliases
        .and_then(|a| a.get(lang))
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|x| js(x.get("value"))).collect())
        .unwrap_or_default()
}

/// Labels for entity IDs via wbgetentities, in batches of 50; failed batches are skipped.
async fn resolve_entity_labels(
    ids: &[String],
    timeout: f64,
    cx: &WebCx,
) -> Result<HashMap<String, String>, Aborted> {
    let mut labels = HashMap::new();
    for batch in ids.chunks(50) {
        let api_url = format!(
            "https://www.wikidata.org/w/api.php?action=wbgetentities&ids={}&props=labels&languages=en&format=json",
            batch.join("|")
        );
        let result = load_page(
            &api_url,
            &LoadPageOptions::timeout(timeout.min(10.0)),
            &cx.cancel,
        )
        .await?;
        if !result.ok {
            continue;
        }
        let Some(data) = try_parse_json::<Value>(&result.content) else {
            continue;
        };
        for (id, entity) in data
            .get("entities")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(label) = entity
                .pointer("/labels/en/value")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                labels.insert(id.clone(), label.to_string());
            }
        }
    }
    Ok(labels)
}

/// `+YYYY-MM-DDT…` at precision 9 (year), 10 (month) or 11 (day).
fn format_wikidata_time(time: &str, precision: f64) -> String {
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([+-]?\d+)-(\d{2})-(\d{2})").unwrap());
    let Some(c) = TIME.captures(time) else {
        return time.to_string();
    };
    let year: i64 = c[1].parse().unwrap_or(0);
    let abs_year = year.abs();
    let era = if year < 0 { " BCE" } else { "" };
    if precision >= 11.0 {
        format!("{}/{}/{abs_year}{era}", &c[3], &c[2])
    } else if precision >= 10.0 {
        format!("{}/{abs_year}{era}", &c[2])
    } else {
        format!("{abs_year}{era}")
    }
}

fn format_claim_value(claim: &Value, labels: &HashMap<String, String>) -> Option<String> {
    static UNIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Q\d+$").unwrap());
    let snak = claim.get("mainsnak")?;
    if snak.get("snaktype").and_then(Value::as_str) != Some("value") {
        return None;
    }
    let dv = snak.get("datavalue").filter(|d| !d.is_null())?;
    let value = dv.get("value");
    match dv.get("type").and_then(Value::as_str)? {
        "wikibase-entityid" => {
            let id = js(value.and_then(|v| v.get("id")));
            Some(labels.get(&id).cloned().unwrap_or(id))
        }
        "string" => Some(js(value)),
        "time" => {
            let v = value?;
            Some(format_wikidata_time(
                &js(v.get("time")),
                v.get("precision")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::NAN),
            ))
        }
        "quantity" => {
            let v = value?;
            let amount = v.get("amount")?.as_str()?;
            let amount = amount.strip_prefix('+').unwrap_or(amount);
            let unit = v
                .get("unit")?
                .as_str()
                .and_then(|u| UNIT.find(u))
                .and_then(|m| labels.get(m.as_str()))
                .filter(|s| !s.is_empty());
            Some(match unit {
                Some(u) => format!("{amount} {u}"),
                None => amount.to_string(),
            })
        }
        "monolingualtext" => Some(js(value.and_then(|v| v.get("text")))),
        "globecoordinate" => {
            let v = value?;
            let lat = v.get("latitude")?.as_f64()?;
            let lon = v.get("longitude")?.as_f64()?;
            Some(format!("{lat:.4}, {lon:.4}"))
        }
        _ => None,
    }
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    static QID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)/(?:wiki|entity)/(Q\d+)").unwrap());
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if !parsed.host_str().unwrap_or("").contains("wikidata.org") {
        return Ok(None);
    }
    let Some(qid) = QID.captures(parsed.path()).map(|c| c[1].to_uppercase()) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    let api_url = format!("https://www.wikidata.org/wiki/Special:EntityData/{qid}.json");
    let result = load_page(&api_url, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let Some(entity) = data
        .get("entities")
        .and_then(|e| e.get(&qid))
        .filter(|e| e.is_object())
    else {
        return Ok(None);
    };

    let label = get_localized_value(entity.get("labels"), "en")
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| qid.clone());
    let description =
        get_localized_value(entity.get("descriptions"), "en").filter(|d| !d.is_empty());
    let aliases = get_localized_aliases(entity.get("aliases"), "en");

    let mut md = format!("# {label} ({qid})\n\n");
    if let Some(d) = description {
        md += &format!("*{d}*\n\n");
    }
    if !aliases.is_empty() {
        md += &format!("**Also known as:** {}\n\n", aliases.join(", "));
    }
    let sitelinks = entity.get("sitelinks").and_then(Value::as_object);
    let sitelink_count = sitelinks.map_or(0, |s| s.len());
    if sitelink_count > 0 {
        md += &format!(
            "**Wikipedia articles:** {} languages\n\n",
            format_number(sitelink_count as f64)
        );
    }

    if let Some(claims) = entity
        .get("claims")
        .and_then(Value::as_object)
        .filter(|c| !c.is_empty())
    {
        md += "## Properties\n\n";
        let mut ids: Vec<String> = Vec::new();
        for list in claims.values() {
            for claim in list.as_array().into_iter().flatten() {
                if claim
                    .pointer("/mainsnak/datavalue/type")
                    .and_then(Value::as_str)
                    == Some("wikibase-entityid")
                {
                    let id = js(claim.pointer("/mainsnak/datavalue/value/id"));
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        ids.truncate(50);
        let labels = resolve_entity_labels(&ids, timeout, cx).await?;

        let mut processed: Vec<String> = Vec::new();
        for (prop_id, list) in claims {
            let prop_label = PROPERTY_LABELS
                .iter()
                .find(|(id, _)| id == prop_id)
                .map_or(prop_id.as_str(), |(_, l)| l);
            let mut values: Vec<String> = Vec::new();
            for claim in list.as_array().into_iter().flatten() {
                if claim.get("rank").and_then(Value::as_str) == Some("deprecated") {
                    continue;
                }
                if let Some(v) = format_claim_value(claim, &labels).filter(|v| !v.is_empty())
                    && !values.contains(&v)
                {
                    values.push(v);
                }
            }
            if !values.is_empty() {
                let overflow = if values.len() > 10 {
                    format!(" […{} values elided…]", values.len() - 10)
                } else {
                    String::new()
                };
                processed.push(format!(
                    "- **{prop_label}:** {}{overflow}",
                    values[..values.len().min(10)].join(", ")
                ));
            }
        }

        // Known properties first, then alphabetical (≈ localeCompare).
        let known = |s: &str| {
            PROPERTY_LABELS
                .iter()
                .any(|(_, l)| s.contains(&format!("**{l}:**")))
        };
        processed.sort_by(|a, b| {
            known(b)
                .cmp(&known(a))
                .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
                .then_with(|| a.cmp(b))
        });
        md += &processed[..processed.len().min(MAX_PROPS)].join("\n");
        if processed.len() > MAX_PROPS {
            md += &format!("\n\n[…{} properties elided…]", processed.len() - MAX_PROPS);
        }
        md += "\n";
    }

    if let Some(sitelinks) = sitelinks {
        let links: Vec<String> = NOTABLE_SITES
            .iter()
            .filter_map(|site| {
                let link = sitelinks.get(*site).filter(|l| !l.is_null())?;
                let lang = site.replacen("wiki", "", 1);
                let title = js(link.get("title"));
                Some(format!(
                    "[{}](https://{lang}.wikipedia.org/wiki/{})",
                    lang.to_uppercase(),
                    urlencoding::encode(&title)
                ))
            })
            .collect();
        if !links.is_empty() {
            md += &format!("\n## Wikipedia Links\n\n{}\n", links.join(" · "));
        }
    }

    Ok(Some(build_result(
        &md,
        ResultOpts {
            url,
            method: "wikidata",
            fetched_at: &fetched_at,
            notes: vec!["Fetched via Wikidata EntityData API".into()],
            ..Default::default()
        },
    )))
}
