use std::collections::HashSet;
use std::str::FromStr;

use jiff::tz::TimeZone;
use jiff::{Timestamp, civil};
use serde::{Deserialize, Serialize};
use url::Url;

/// Canonical torrent record persisted in SQLite and exposed over `/json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Torrent {
    pub url: String,
    pub top_level_group_name: String,
    pub group_name: String,
    pub display_name: String,
    pub added_to_torrents_list_at: String,
    pub is_metadata: bool,
    pub btih: String,
    pub magnet_link: String,
    pub torrent_size: i64,
    pub num_files: i64,
    pub data_size: i64,
    pub aa_currently_seeding: bool,
    pub obsolete: bool,
    pub embargo: bool,
    pub seeders: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_seeders: Option<i64>,
    pub leechers: i64,
    pub completed: i64,
    pub stats_scraped_at: String,
    pub partially_broken: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trackers: Vec<String>,
}

/// Grouped catalog section displayed on the index page.
#[derive(Debug, Clone, Serialize)]
pub struct GroupData {
    pub top_level_group_name: String,
    pub group_name: String,
    pub torrents: Vec<TorrentView>,
    pub total_count: usize,
    pub total_size_formatted: String,
    pub low_seeder_count: usize,
}

/// Pre-formatted view model for Askama HTML templates.
#[derive(Debug, Clone, Serialize)]
pub struct TorrentView {
    pub btih: String,
    pub url: String,
    pub top_level_group_name: String,
    pub group_name: String,
    pub display_name: String,
    pub added_date: String,
    pub added_raw: String,
    pub data_size: i64,
    pub data_size_formatted: String,
    pub num_files: i64,
    pub metadata_label: &'static str,
    pub magnet_link: String,
    pub has_safe_magnet: bool,
    pub has_safe_url: bool,
    pub obsolete: bool,
    pub embargo: bool,
    pub partially_broken: bool,
    pub aa_currently_seeding: bool,
    pub seeders: i64,
    pub seeder_delta: Option<i64>,
    pub seeder_delta_label: String,
    pub is_stuck: bool,
    pub is_dropping: bool,
    pub leechers: i64,
    pub completed: i64,
    pub formatted_seeders: String,
    pub formatted_leechers: String,
    pub status_level: &'static str,
    pub status_dot: &'static str,
    pub scraped_ago: String,
    pub stats_scraped_at: String,
    pub source: String,
}

impl TorrentView {
    pub fn from_torrent(t: &Torrent) -> Self {
        let status_level = if t.seeders < 2 {
            "critical"
        } else if t.seeders < 4 {
            "low"
        } else if t.seeders <= 10 {
            "medium"
        } else {
            "healthy"
        };

        let status_dot = match status_level {
            "critical" => "🔴",
            "low" | "medium" => "🟡",
            _ => "🟢",
        };

        let seeder_delta = t.prev_seeders.map(|prev| t.seeders - prev);
        let is_dropping = seeder_delta.is_some_and(|d| d < 0);
        let seeder_delta_label = match seeder_delta {
            Some(d) if d < 0 => format!("↓{}", d.saturating_abs()),
            Some(d) if d > 0 => format!("↑{d}"),
            _ => String::new(),
        };
        let is_stuck = t.seeders == 0 && t.leechers > 0;

        Self {
            btih: t.btih.clone(),
            url: t.url.clone(),
            top_level_group_name: t.top_level_group_name.clone(),
            group_name: t.group_name.clone(),
            display_name: t.display_name.clone(),
            added_date: format_date(&t.added_to_torrents_list_at),
            added_raw: t.added_to_torrents_list_at.clone(),
            data_size: t.data_size,
            data_size_formatted: format_data_size(t.data_size),
            num_files: t.num_files,
            metadata_label: if t.is_metadata { "metadata" } else { "data" },
            has_safe_magnet: is_safe_magnet(&t.magnet_link),
            has_safe_url: is_safe_http_url(&t.url),
            magnet_link: t.magnet_link.clone(),
            obsolete: t.obsolete,
            embargo: t.embargo,
            partially_broken: t.partially_broken,
            aa_currently_seeding: t.aa_currently_seeding,
            seeders: t.seeders,
            seeder_delta,
            seeder_delta_label,
            is_stuck,
            is_dropping,
            leechers: t.leechers,
            completed: t.completed,
            formatted_seeders: format_number(t.seeders),
            formatted_leechers: format_number(t.leechers),
            status_level,
            status_dot,
            scraped_ago: format_time_since(&t.stats_scraped_at),
            stats_scraped_at: t.stats_scraped_at.clone(),
            source: t.source.clone(),
        }
    }
}

/// Daily aggregate TB buckets exposed by `/seeder-stats`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DailySeederStat {
    pub date: String,
    #[serde(rename = "lowSeedersTB")]
    pub low_seeders_tb: f64,
    #[serde(rename = "mediumSeedersTB")]
    pub medium_seeders_tb: f64,
    #[serde(rename = "highSeedersTB")]
    pub high_seeders_tb: f64,
}

/// Daily average seeder count for a single torrent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SeederHistoryPoint {
    pub date: String,
    pub seeders: f64,
}

/// High-level catalog metrics for dashboard & `/api/stats`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CatalogSummary {
    pub total_torrents: i64,
    pub active_torrents: i64,
    pub total_data_bytes: i64,
    pub low_seeder_torrents: i64,
    pub zero_seeder_torrents: i64,
    #[serde(default)]
    pub stuck_torrents: i64,
    #[serde(default)]
    pub dropping_torrents: i64,
    pub group_count: i64,
    pub last_scraped_at: Option<String>,
}

/// Seeding-list prioritization strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityMode {
    /// Deterministic: lowest seeders first, breaking ties by largest payload.
    #[default]
    Seeders,
    /// Archived Anna's Archive formula with random jitter to spread volunteers:
    /// `(seeders + 0.1 * leechers) * (data_size / avg_data_size) + random(0, 2)` ascending.
    Aa,
}

impl PriorityMode {
    pub fn parse_opt(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("aa") | Some("weighted") | Some("aa_weighted") | Some("aa-weighted") => Self::Aa,
            _ => Self::Seeders,
        }
    }
}

/// Compute the archived Anna's Archive seeding priority score (lower = more urgent).
pub fn aa_priority_score(
    seeders: i64,
    leechers: i64,
    data_size: i64,
    avg_data_size: f64,
    jitter: f64,
) -> f64 {
    let size_ratio = if avg_data_size > 0.0 {
        (data_size.max(0) as f64) / avg_data_size
    } else {
        1.0
    };
    ((seeders.max(0) as f64) + 0.1 * (leechers.max(0) as f64)) * size_ratio + jitter
}

/// One row in a generated seeding list (`/generate-torrent-list`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeneratedTorrentEntry {
    pub btih: String,
    pub display_name: String,
    pub data_size: i64,
    pub torrent_size: i64,
    pub seeders: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magnet_link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torrent_url: Option<String>,
}

/// Scrape outcome for a single infohash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrapeResult {
    pub seeders: i64,
    pub leechers: i64,
    pub completed: i64,
}

/// Normalize and validate a BitTorrent v1 infohash (40 lowercase hex chars).
pub fn normalize_btih(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Produce a single-component, cross-platform safe `.torrent` filename from an untrusted
/// `display_name` with deterministic fallback to `{btih}.torrent`.
pub fn sanitize_torrent_filename(display_name: &str, btih: &str) -> String {
    // Take only the final path component in case display_name contains slashes.
    let base = display_name.rsplit(['/', '\\']).next().unwrap_or("").trim();

    let mut cleaned = String::with_capacity(base.len().min(180) + 8);
    let mut prev_underscore = false;
    for ch in base.chars() {
        let is_bad = ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\0'
            );
        if is_bad {
            if !prev_underscore {
                cleaned.push('_');
                prev_underscore = true;
            }
        } else {
            cleaned.push(ch);
            prev_underscore = false;
        }
    }

    // Neutralize path traversal sequences and trim leading/trailing dots/spaces/underscores.
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '_');

    let stem = trimmed
        .strip_suffix(".torrent")
        .or_else(|| trimmed.strip_suffix(".TORRENT"))
        .unwrap_or(trimmed)
        .trim_matches(|c: char| c.is_whitespace() || c == '.');

    let safe_stem: String = stem.chars().take(180).collect();
    let fallback = normalize_btih(btih).unwrap_or_else(|| "torrent".to_string());

    if safe_stem.is_empty() || is_windows_reserved_name(&safe_stem) {
        format!("{fallback}.torrent")
    } else {
        format!("{safe_stem}.torrent")
    }
}

/// Allocate a case-insensitively unique, sanitized `.torrent` filename across a batch
/// (safe for both ZIP archives and case-insensitive Windows/macOS filesystems).
pub fn unique_torrent_filename(
    used_lower: &mut HashSet<String>,
    display_name: &str,
    btih: &str,
) -> String {
    let candidate = sanitize_torrent_filename(display_name, btih);
    let key = candidate.to_ascii_lowercase();
    if used_lower.insert(key) {
        return candidate;
    }

    let stem = candidate.strip_suffix(".torrent").unwrap_or(&candidate);
    let short_hash = normalize_btih(btih)
        .map(|h| h[..8].to_string())
        .unwrap_or_else(|| "dup".to_string());
    let mut attempt = format!("{stem}_{short_hash}.torrent");
    if used_lower.insert(attempt.to_ascii_lowercase()) {
        return attempt;
    }

    let mut counter = 2usize;
    loop {
        attempt = format!("{stem}_{short_hash}_{counter}.torrent");
        if used_lower.insert(attempt.to_ascii_lowercase()) {
            return attempt;
        }
        counter += 1;
    }
}

fn is_windows_reserved_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Extract unique tracker URLs (`tr=` query parameters) from a magnet URI.
pub fn extract_trackers_from_magnet(magnet: &str) -> Vec<String> {
    let Ok(parsed) = Url::parse(magnet) else {
        return Vec::new();
    };
    if parsed.scheme() != "magnet" {
        return Vec::new();
    }
    let mut trackers = Vec::new();
    for (k, v) in parsed.query_pairs() {
        if k == "tr" {
            let trimmed = v.trim();
            if (trimmed.starts_with("udp://")
                || trimmed.starts_with("http://")
                || trimmed.starts_with("https://"))
                && !trackers.iter().any(|t| t == trimmed)
            {
                trackers.push(trimmed.to_string());
            }
        }
    }
    trackers
}

pub fn is_safe_magnet(s: &str) -> bool {
    s.trim().starts_with("magnet:?")
}

pub fn is_safe_http_url(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("https://") || t.starts_with("http://")
}

pub fn format_date(date_str: &str) -> String {
    if date_str.len() >= 10 {
        date_str[..10].to_string()
    } else {
        date_str.to_string()
    }
}

pub fn format_number(n: i64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

pub fn format_data_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    const PB: f64 = TB * 1024.0;

    if bytes >= PB {
        format!("{:.2} PB", bytes / PB)
    } else if bytes >= TB {
        format!("{:.2} TB", bytes / TB)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes / MB)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes / KB)
    } else {
        format!("{bytes:.0} B")
    }
}

/// Parse timestamps produced by both legacy Go sqlite3 (`2024-08-20 18:23:21.9950108+07:00`)
/// and RFC 3339 (`2026-12-17T14:00:00Z`).
pub fn parse_timestamp(s: &str) -> Option<Timestamp> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(ts) = Timestamp::from_str(trimmed) {
        return Some(ts);
    }

    // Naive ISO / SQLite CURRENT_TIMESTAMP formats assumed UTC.
    if let Ok(dt) = civil::DateTime::from_str(trimmed)
        && let Ok(zoned) = dt.to_zoned(TimeZone::UTC)
    {
        return Some(zoned.timestamp());
    }

    None
}

pub fn format_time_since(date_str: &str) -> String {
    let Some(parsed) = parse_timestamp(date_str) else {
        return if date_str.is_empty() {
            "never".to_string()
        } else {
            date_str.to_string()
        };
    };

    let secs = Timestamp::now().duration_since(parsed).as_secs();
    if secs < 0 {
        return "just now".to_string();
    }
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_btih() {
        assert_eq!(
            normalize_btih("  12C4DAC26E6642FABB9B06A38A404CE302B60E5D "),
            Some("12c4dac26e6642fabb9b06a38a404ce302b60e5d".to_string())
        );
        assert_eq!(normalize_btih("../etc/passwd"), None);
        assert_eq!(normalize_btih("zzzz"), None);
        assert_eq!(normalize_btih(""), None);
    }

    #[test]
    fn parses_legacy_go_and_rfc3339_timestamps() {
        assert!(parse_timestamp("2024-08-20 18:23:21.9950108+07:00").is_some());
        assert!(parse_timestamp("2024-08-20T09:43:05").is_some());
        assert!(parse_timestamp("2026-12-17T14:00:00Z").is_some());
        assert!(parse_timestamp("").is_none());
    }

    #[test]
    fn extracts_trackers_from_magnet() {
        let magnet = "magnet:?xt=urn:btih:12c4dac26e6642fabb9b06a38a404ce302b60e5d&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&tr=https%3A%2F%2Ftracker.example.org%2Fannounce&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        let trackers = extract_trackers_from_magnet(magnet);
        assert_eq!(
            trackers,
            vec![
                "udp://tracker.opentrackr.org:1337/announce",
                "https://tracker.example.org/announce"
            ]
        );
    }

    #[test]
    fn formats_sizes_cleanly() {
        assert_eq!(format_data_size(512), "512 B");
        assert_eq!(format_data_size(1024 * 1024 * 5), "5.00 MB");
        assert_eq!(format_data_size(2 * 1024 * 1024 * 1024), "2.00 GB");
        assert_eq!(format_data_size(3 * 1024 * 1024 * 1024 * 1024), "3.00 TB");
    }

    #[test]
    fn sanitizes_untrusted_torrent_filenames() {
        let btih = "12c4dac26e6642fabb9b06a38a404ce302b60e5d";
        assert_eq!(
            sanitize_torrent_filename("f_1582000.torrent", btih),
            "f_1582000.torrent"
        );
        assert_eq!(
            sanitize_torrent_filename("../../etc/passwd", btih),
            "passwd.torrent"
        );
        assert_eq!(
            sanitize_torrent_filename("..", btih),
            format!("{btih}.torrent")
        );
        assert_eq!(
            sanitize_torrent_filename("CON", btih),
            format!("{btih}.torrent")
        );
        assert_eq!(
            sanitize_torrent_filename("bad:name*with?chars", btih),
            "bad_name_with_chars.torrent"
        );
    }
}
