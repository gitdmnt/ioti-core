//! Browser navigation header fingerprints (omp `providers/browser-headers.ts`).
//!
//! omp draws from a statistical header generator; here a fixed set of coherent desktop Chrome,
//! Firefox, and Safari profiles (en-US) is sampled instead. `Accept-Encoding` is left to reqwest,
//! which only decodes encodings it negotiated itself.

/// Stable desktop Mac Chrome navigation fingerprint for non-randomized calls.
const CHROME_FALLBACK_HEADERS: &[(&str, &str)] = &[
    (
        "Accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
    ),
    ("Accept-Language", "en-US,en;q=0.9"),
    ("Cache-Control", "max-age=0"),
    ("Priority", "u=0, i"),
    (
        "Sec-Ch-Ua",
        r#""Google Chrome";v="149", "Chromium";v="149", ";Not A Brand";v="99""#,
    ),
    ("Sec-Ch-Ua-Mobile", "?0"),
    ("Sec-Ch-Ua-Platform", r#""macOS""#),
    ("Sec-Fetch-Dest", "document"),
    ("Sec-Fetch-Mode", "navigate"),
    ("Sec-Fetch-Site", "none"),
    ("Sec-Fetch-User", "?1"),
    ("Upgrade-Insecure-Requests", "1"),
    (
        "User-Agent",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
    ),
];

const CHROME_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
const FIREFOX_ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8";
const SAFARI_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// (platform hint, UA OS token) for Chrome profiles.
const CHROME_PLATFORMS: &[(&str, &str)] = &[
    (r#""macOS""#, "Macintosh; Intel Mac OS X 10_15_7"),
    (r#""Windows""#, "Windows NT 10.0; Win64; x64"),
    (r#""Linux""#, "X11; Linux x86_64"),
];
const CHROME_VERSIONS: &[u32] = &[147, 148, 149];
const FIREFOX_OS: &[&str] = &[
    "Macintosh; Intel Mac OS X 10.15",
    "Windows NT 10.0; Win64; x64",
    "X11; Linux x86_64",
];
const FIREFOX_VERSIONS: &[u32] = &[143, 144, 145];
const SAFARI_VERSIONS: &[&str] = &["18.6", "26.0", "26.1"];

fn pick<T: Copy>(items: &[T]) -> T {
    items[rand::random_range(0..items.len())]
}

fn chrome() -> Vec<(String, String)> {
    let (platform, os) = pick(CHROME_PLATFORMS);
    let v = pick(CHROME_VERSIONS);
    let mut headers: Vec<(String, String)> = CHROME_FALLBACK_HEADERS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (k, value) in &mut headers {
        match k.as_str() {
            "Accept" => *value = CHROME_ACCEPT.into(),
            "Sec-Ch-Ua" => {
                *value =
                    format!(r#""Google Chrome";v="{v}", "Chromium";v="{v}", ";Not A Brand";v="99""#)
            }
            "Sec-Ch-Ua-Platform" => *value = platform.into(),
            "User-Agent" => {
                *value = format!(
                    "Mozilla/5.0 ({os}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{v}.0.0.0 Safari/537.36"
                )
            }
            _ => {}
        }
    }
    headers
}

fn firefox() -> Vec<(String, String)> {
    let os = pick(FIREFOX_OS);
    let v = pick(FIREFOX_VERSIONS);
    [
        ("Accept", FIREFOX_ACCEPT.to_string()),
        ("Accept-Language", "en-US,en;q=0.5".into()),
        ("Priority", "u=0, i".into()),
        ("Sec-Fetch-Dest", "document".into()),
        ("Sec-Fetch-Mode", "navigate".into()),
        ("Sec-Fetch-Site", "none".into()),
        ("Sec-Fetch-User", "?1".into()),
        ("TE", "trailers".into()),
        ("Upgrade-Insecure-Requests", "1".into()),
        (
            "User-Agent",
            format!("Mozilla/5.0 ({os}; rv:{v}.0) Gecko/20100101 Firefox/{v}.0"),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn safari() -> Vec<(String, String)> {
    let v = pick(SAFARI_VERSIONS);
    [
        ("Accept", SAFARI_ACCEPT.to_string()),
        ("Accept-Language", "en-US,en;q=0.9".into()),
        ("Priority", "u=0, i".into()),
        ("Sec-Fetch-Dest", "document".into()),
        ("Sec-Fetch-Mode", "navigate".into()),
        ("Sec-Fetch-Site", "none".into()),
        (
            "User-Agent",
            format!(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{v} Safari/605.1.15"
            ),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// Fresh, internally consistent desktop navigation fingerprint for one request. Randomized across
/// Chrome/Firefox/Safari by default; `randomized = false` keeps the stable Mac Chrome identity.
pub fn build_browser_navigation_headers(randomized: bool) -> Vec<(String, String)> {
    if !randomized {
        return CHROME_FALLBACK_HEADERS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    }
    match rand::random_range(0..3u8) {
        0 => chrome(),
        1 => firefox(),
        _ => safari(),
    }
}
