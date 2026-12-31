use std::borrow::Cow;
use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::MultiGzDecoder;
use serde::Deserialize;

use crate::models::{Torrent, extract_trackers_from_magnet, normalize_btih};

/// Maximum decompressed size accepted when decoding gzipped JSON catalog feeds (64 MiB).
pub const MAX_JSON_FEED_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Forgiving JSON representation compatible with Anna's Archive `/dyn/torrents.json`,
/// Many Copies `archive-directory.json.gz`, and extended community continuation manifests.
#[derive(Debug, Deserialize)]
struct RawTorrent {
    #[serde(default)]
    url: Option<String>,
    /// Direct `.torrent` download URL used by Many Copies `archive-directory.json.gz`.
    #[serde(default)]
    torrent: Option<String>,
    #[serde(default)]
    top_level_group_name: Option<String>,
    /// Top-level category (`books`, `papers`, `metadata`, ...) in Many Copies directories.
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    group_name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    /// Torrent display name in Many Copies directories.
    #[serde(default)]
    name: Option<String>,
    #[serde(default, alias = "added_to_torrents_list")]
    added_to_torrents_list_at: Option<String>,
    #[serde(default)]
    is_metadata: Option<bool>,
    #[serde(default)]
    btih: Option<String>,
    /// Infohash field name in Many Copies directories.
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    magnet_link: Option<String>,
    /// Magnet URI field name in Many Copies directories.
    #[serde(default)]
    magnet: Option<String>,
    #[serde(default)]
    torrent_size: Option<i64>,
    #[serde(default)]
    num_files: Option<i64>,
    #[serde(default)]
    data_size: Option<i64>,
    /// Verified total payload size (when `.torrent` metadata is known) in Many Copies directories.
    #[serde(default)]
    size: Option<i64>,
    /// Listed payload size in Many Copies directories.
    #[serde(default, rename = "listedBytes")]
    listed_bytes: Option<i64>,
    #[serde(default)]
    aa_currently_seeding: Option<bool>,
    #[serde(default)]
    obsolete: Option<bool>,
    /// Historical/superseded marker in Many Copies directories.
    #[serde(default)]
    historical: Option<bool>,
    #[serde(default)]
    embargo: Option<bool>,
    /// Screened/excluded marker in Many Copies directories.
    #[serde(default)]
    flagged: Option<bool>,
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

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

fn maybe_decompress_gzip_with_limit(bytes: &[u8], max_bytes: usize) -> Result<Cow<'_, [u8]>> {
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let mut decoder = MultiGzDecoder::new(bytes).take(max_bytes.saturating_add(1) as u64);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .context("decompressing gzip JSON catalog payload")?;
        if out.len() > max_bytes {
            bail!("decompressed JSON catalog exceeds {max_bytes} byte limit");
        }
        Ok(Cow::Owned(out))
    } else {
        Ok(Cow::Borrowed(bytes))
    }
}

/// Parse a `torrents.json` or `archive-directory.json` document (plain JSON or `.json.gz`,
/// either a raw JSON array or `{ "torrents": [...] }`).
pub fn parse_json_feed(bytes: &[u8], default_source: &str) -> Result<Vec<Torrent>> {
    let payload = maybe_decompress_gzip_with_limit(bytes, MAX_JSON_FEED_DECOMPRESSED_BYTES)?;
    let doc: FeedDocument =
        serde_json::from_slice(&payload).context("decoding torrents.json catalog payload")?;

    let raw_items = match doc {
        FeedDocument::Array(v) => v,
        FeedDocument::Wrapped { torrents } => torrents,
    };

    let mut out = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        // Many Copies directory entries use `hash` instead of `btih` and reserve `url`
        // for direct payload web-seeds (e.g. `.zip` volumes) while `.torrent` URLs live in `torrent`.
        let is_manycopies_entry = raw.btih.is_none() && raw.hash.is_some();
        let Some(btih_raw) = raw.btih.as_deref().or(raw.hash.as_deref()) else {
            continue;
        };
        let Some(btih) = normalize_btih(btih_raw) else {
            continue;
        };

        let magnet_link = non_empty(raw.magnet_link)
            .or_else(|| non_empty(raw.magnet))
            .unwrap_or_default();
        let mut trackers = raw.trackers.unwrap_or_default();
        if trackers.is_empty() {
            trackers = extract_trackers_from_magnet(&magnet_link);
        }

        let display_name = non_empty(raw.display_name)
            .or_else(|| non_empty(raw.name))
            .unwrap_or_else(|| format!("{btih}.torrent"));

        let torrent_url = non_empty(raw.torrent)
            .or_else(|| {
                (!is_manycopies_entry)
                    .then_some(raw.url)
                    .and_then(non_empty)
            })
            .unwrap_or_default();

        let category = non_empty(raw.category);
        let is_metadata = raw.is_metadata.unwrap_or_else(|| {
            category
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("metadata"))
        });

        let top_level_group_name = non_empty(raw.top_level_group_name)
            .or(category)
            .unwrap_or_else(|| "uncategorized".to_string());

        let raw_source = non_empty(raw.source);
        let group_name = non_empty(raw.group_name)
            .or_else(|| is_manycopies_entry.then(|| raw_source.clone()).flatten())
            .unwrap_or_else(|| "general".to_string());

        let source = raw_source.unwrap_or_else(|| default_source.to_string());

        let data_size = raw
            .data_size
            .or(raw.size)
            .or(raw.listed_bytes)
            .unwrap_or(0)
            .max(0);

        out.push(Torrent {
            url: torrent_url,
            top_level_group_name,
            group_name,
            display_name,
            added_to_torrents_list_at: raw.added_to_torrents_list_at.unwrap_or_default(),
            is_metadata,
            btih,
            magnet_link,
            torrent_size: raw.torrent_size.unwrap_or(0).max(0),
            num_files: raw.num_files.unwrap_or(0).max(0),
            data_size,
            aa_currently_seeding: raw.aa_currently_seeding.unwrap_or(false),
            obsolete: raw.obsolete.or(raw.historical).unwrap_or(false),
            embargo: raw.embargo.or(raw.flagged).unwrap_or(false),
            seeders: raw.seeders.unwrap_or(0).max(0),
            prev_seeders: None,
            leechers: raw.leechers.unwrap_or(0).max(0),
            completed: raw.completed.unwrap_or(0).max(0),
            stats_scraped_at: raw.stats_scraped_at.unwrap_or_default(),
            partially_broken: raw.partially_broken.unwrap_or(false),
            source,
            trackers,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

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

    #[test]
    fn parses_manycopies_archive_directory_and_gzip() {
        let json = br#"[
            {
                "hash": "91b283d7d5c301ddd27b0e7cf8755d264def6db0",
                "name": "manycopies-pmc-02ed59f3d73660892235.zip",
                "source": "pmc",
                "category": "papers",
                "listedBytes": 985078099,
                "historical": false,
                "flagged": false,
                "size": 985078099,
                "magnet": "magnet:?xt=urn:btih:91b283d7d5c301ddd27b0e7cf8755d264def6db0",
                "torrent": "https://swarm.manycopies.org/release/torrents/91b283d7d5c301ddd27b0e7cf8755d264def6db0.torrent",
                "url": "https://swarm.manycopies.org/volumes/manycopies-pmc-02ed59f3d73660892235.zip"
            },
            {
                "hash": "47ac1ce69f07fb667fe364abf2961ffc90d81a64",
                "name": "annas_archive_meta__duxiu.torrent",
                "source": "duxiu",
                "category": "metadata",
                "listedBytes": 10015727486,
                "historical": true,
                "flagged": false,
                "size": null,
                "magnet": "magnet:?xt=urn:btih:47ac1ce69f07fb667fe364abf2961ffc90d81a64",
                "url": "https://swarm.manycopies.org/volumes/should-not-become-torrent-url.zip"
            },
            {
                "hash": "a26abb4fb5680ddf1a78d24d3ae68ddc271f44b3",
                "name": "Flagged Entry",
                "source": "game_candidates",
                "category": "software",
                "listedBytes": 2029999999,
                "historical": false,
                "flagged": true,
                "size": null,
                "magnet": "magnet:?xt=urn:btih:a26abb4fb5680ddf1a78d24d3ae68ddc271f44b3"
            }
        ]"#;

        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(json).unwrap();
        let gz = enc.finish().unwrap();

        let parsed = parse_json_feed(&gz, "manycopies").unwrap();
        assert_eq!(parsed.len(), 3);

        // PMC row: uses `torrent` URL (not payload `url`), preserves category/source hierarchy.
        assert_eq!(parsed[0].btih, "91b283d7d5c301ddd27b0e7cf8755d264def6db0");
        assert_eq!(
            parsed[0].url,
            "https://swarm.manycopies.org/release/torrents/91b283d7d5c301ddd27b0e7cf8755d264def6db0.torrent"
        );
        assert_eq!(parsed[0].top_level_group_name, "papers");
        assert_eq!(parsed[0].group_name, "pmc");
        assert_eq!(parsed[0].data_size, 985_078_099);
        assert!(!parsed[0].is_metadata);
        assert!(!parsed[0].obsolete);
        assert!(!parsed[0].embargo);

        // Metadata historical row: never copies payload `url` when `torrent` is absent.
        assert_eq!(parsed[1].url, "");
        assert_eq!(parsed[1].top_level_group_name, "metadata");
        assert_eq!(parsed[1].group_name, "duxiu");
        assert_eq!(parsed[1].data_size, 10_015_727_486);
        assert!(parsed[1].is_metadata);
        assert!(parsed[1].obsolete);
        assert!(!parsed[1].embargo);

        // Flagged row: mapped to `embargo = true` so seeding packs exclude it by default.
        assert!(!parsed[2].obsolete);
        assert!(parsed[2].embargo);
    }

    #[test]
    fn rejects_corrupt_and_oversized_gzip_payloads() {
        // Corrupt gzip header/body fails cleanly.
        assert!(parse_json_feed(&[0x1f, 0x8b, 0x08, 0x00, 0xff], "bad").is_err());

        // Gzip bomb exceeding byte cap is rejected before full allocation.
        let big = vec![b' '; 2048];
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&big).unwrap();
        let gz = enc.finish().unwrap();
        assert!(gz.len() < 128);
        assert!(maybe_decompress_gzip_with_limit(&gz, 1024).is_err());
        assert!(maybe_decompress_gzip_with_limit(&gz, 2048).is_ok());
    }
}
