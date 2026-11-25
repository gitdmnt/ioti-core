//! Shared search helpers (omp `web/search/utils.ts`).

use super::query::parse_date_ms;
use super::types::Recency;

/// Age in seconds from an ISO date string; `None` on invalid input.
pub fn date_to_age_seconds(date: &str) -> Option<i64> {
    if date.is_empty() {
        return None;
    }
    let ms = parse_date_ms(date)?;
    Some((chrono::Utc::now().timestamp_millis() - ms).div_euclid(1000))
}

/// Clamp a result count to `[1, max]`, returning `default` when absent or zero.
pub fn clamp_num_results(value: Option<u32>, default: u32, max: u32) -> u32 {
    match value {
        None | Some(0) => default,
        Some(v) => v.max(1).min(max),
    }
}

/// UTC `YYYY-MM-DD` lower bound for a relative recency window.
pub fn recency_after_date(recency: Recency) -> String {
    (chrono::Utc::now() - chrono::Duration::days(recency.days()))
        .format("%Y-%m-%d")
        .to_string()
}
