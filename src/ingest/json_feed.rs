use anyhow::{Context, Result};
use serde::Deserialize;

use crate::models::{Torrent, extract_trackers_from_magnet, normalize_btih};

/// Forgiving JSON representation compatible with Anna's Archive `/dyn/torrents.json`
/// as well as extended community continuation manifests.
#[derive(Debug, Deserialize)]
struct RawTorrent {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    top_level_group_name: Option<String>,
    #[serde(default)]
    group_name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default, alias = "added_to_torrents_list")]
    added_to_torrents_list_at: Option<String>,
    #[serde(default)]
    is_metadata: Option<bool>,
    #[serde(default)]
    btih: Option<String>,
    #[serde(default)]
    magnet_link: Option<String>,
    #[serde(default)]
    torrent_size: Option<i64>,
    #[serde(default)]
    num_files: Option<i64>,
    #[serde(default)]
    data_size: Option<i64>,
    #[serde(default)]
    aa_currently_seeding: Option<bool>,
    #[serde(default)]
    obsolete: Option<bool>,
    #[serde(default)]
    embargo: Option<bool>,
    #[serde(default)]
    seeders: Option<i64>,
    #[serde(default)]
    leechers: Option<i64>,
    #[serde(default)]
    completed: Option<i64>,
    #[serde(default)]
    stats_scraped_at: Option<String>,
    #[serde(default)]
    partially_broken: Option<bool>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    trackers: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FeedDocument {
    Array(Vec<RawTorrent>),
    Wrapped { torrents: Vec<RawTorrent> },
}

/// Parse a `torrents.json` document (either a raw JSON array or `{ "torrents": [...] }`).
pub fn parse_json_feed(bytes: &[u8], default_source: &str) -> Result<Vec<Torrent>> {
    let doc: FeedDocument =
        serde_json::from_slice(bytes).context("decoding torrents.json catalog payload")?;

    let raw_items = match doc {
        FeedDocument::Array(v) => v,
        FeedDocument::Wrapped { torrents } => torrents,
    };

    let mut out = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let Some(btih_raw) = raw.btih.as_deref() else {
            continue;
        };
        let Some(btih) = normalize_btih(btih_raw) else {
            continue;
        };

        let magnet_link = raw.magnet_link.unwrap_or_default();
        let mut trackers = raw.trackers.unwrap_or_default();
        if trackers.is_empty() {
            trackers = extract_trackers_from_magnet(&magnet_link);
        }

        let display_name = raw
            .display_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{btih}.torrent"));

        out.push(Torrent {
            url: raw.url.unwrap_or_default(),
            top_level_group_name: raw
                .top_level_group_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "uncategorized".to_string()),
            group_name: raw
                .group_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "general".to_string()),
            display_name,
            added_to_torrents_list_at: raw.added_to_torrents_list_at.unwrap_or_default(),
            is_metadata: raw.is_metadata.unwrap_or(false),
            btih,
            magnet_link,
            torrent_size: raw.torrent_size.unwrap_or(0).max(0),
            num_files: raw.num_files.unwrap_or(0).max(0),
            data_size: raw.data_size.unwrap_or(0).max(0),
            aa_currently_seeding: raw.aa_currently_seeding.unwrap_or(false),
            obsolete: raw.obsolete.unwrap_or(false),
            embargo: raw.embargo.unwrap_or(false),
            seeders: raw.seeders.unwrap_or(0).max(0),
            prev_seeders: None,
            leechers: raw.leechers.unwrap_or(0).max(0),
            completed: raw.completed.unwrap_or(0).max(0),
            stats_scraped_at: raw.stats_scraped_at.unwrap_or_default(),
            partially_broken: raw.partially_broken.unwrap_or(false),
            source: raw
                .source
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| default_source.to_string()),
            trackers,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_array_with_nulls() {
        let json = br#"[
            {
                "btih": "12C4DAC26E6642FABB9B06A38A404CE302B60E5D",
                "display_name": "books.torrent",
                "group_name": "libgen",
                "top_level_group_name": "external",
                "data_size": 123456,
                "seeders": 4,
                "url": null,
                "magnet_link": "magnet:?xt=urn:btih:12c4dac26e6642fabb9b06a38a404ce302b60e5d&tr=udp://tracker.opentrackr.org:1337/announce"
            },
            {
                "btih": "not-a-valid-hash",
                "display_name": "bad"
            }
        ]"#;

        let parsed = parse_json_feed(json, "snapshot").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].btih, "12c4dac26e6642fabb9b06a38a404ce302b60e5d");
        assert_eq!(parsed[0].source, "snapshot");
        assert_eq!(parsed[0].trackers.len(), 1);
    }

    #[test]
    fn parses_wrapped_object_format() {
        let json = br#"{"torrents":[{"btih":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","display_name":"new.torrent"}]}"#;
        let parsed = parse_json_feed(json, "community").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].group_name, "general");
    }
}
