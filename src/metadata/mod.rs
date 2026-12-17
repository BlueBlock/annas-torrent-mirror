pub mod bep9;
pub mod peers;

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use jiff::Timestamp;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::db::SqliteStore;
use crate::ingest::bencode::{compute_infohash, encode_torrent_from_info};
use crate::models::normalize_btih;

#[derive(Debug, Clone)]
pub struct MetadataFetchOptions {
    pub limit: usize,
    pub concurrency: usize,
    pub group: Option<String>,
    pub fallback_trackers: Vec<String>,
}

impl Default for MetadataFetchOptions {
    fn default() -> Self {
        Self {
            limit: 50,
            concurrency: 4,
            group: None,
            fallback_trackers: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct MetadataFetchSummary {
    pub candidates: usize,
    pub fetched: usize,
    pub failed: usize,
    pub skipped_existing: usize,
}

fn build_peer_id() -> [u8; 20] {
    let mut id = *b"-AM0200-000000000000";
    let nanos = Timestamp::now().as_nanosecond() as u64;
    let hex_tail = format!("{nanos:012x}");
    let tail_bytes = hex_tail.as_bytes();
    let copy_len = tail_bytes.len().min(12);
    id[8..8 + copy_len].copy_from_slice(&tail_bytes[tail_bytes.len() - copy_len..]);
    id
}

/// Fetch missing `.torrent` files directly from BitTorrent swarm peers using BEP 9 (`ut_metadata`)
/// without downloading any payload pieces. Every fetched `info` dict is SHA-1 verified against
/// the catalog `btih` and written atomically to `{torrents_dir}/{btih}.torrent`.
pub async fn fetch_missing_metadata(
    store: &SqliteStore,
    http_client: &reqwest::Client,
    torrents_dir: &Path,
    opts: &MetadataFetchOptions,
) -> Result<MetadataFetchSummary> {
    tokio::fs::create_dir_all(torrents_dir)
        .await
        .with_context(|| format!("creating torrents dir {}", torrents_dir.display()))?;

    // Pull a wider pool so we still fill `opts.limit` after skipping already-mirrored files.
    let fetch_pool = if opts.limit == 0 {
        0
    } else {
        opts.limit.saturating_mul(10).max(500)
    };
    let group_clone = opts.group.clone();
    let store_clone = store.clone();
    let raw_candidates = tokio::task::spawn_blocking(move || {
        store_clone.fetch_metadata_candidates(group_clone.as_deref(), fetch_pool)
    })
    .await??;

    let mut summary = MetadataFetchSummary::default();
    let mut missing = Vec::new();
    for (btih, mut trackers) in raw_candidates {
        let Some(norm) = normalize_btih(&btih) else {
            continue;
        };
        let target = torrents_dir.join(format!("{norm}.torrent"));
        if tokio::fs::try_exists(&target).await.unwrap_or(false) {
            summary.skipped_existing += 1;
            continue;
        }
        if trackers.is_empty() {
            trackers = opts.fallback_trackers.clone();
        } else {
            for fb in &opts.fallback_trackers {
                if !trackers.iter().any(|t| t == fb) {
                    trackers.push(fb.clone());
                }
            }
        }
        missing.push((norm, trackers));
        if opts.limit > 0 && missing.len() >= opts.limit {
            break;
        }
    }

    summary.candidates = missing.len();
    if missing.is_empty() {
        return Ok(summary);
    }

    info!(
        candidates = summary.candidates,
        skipped_existing = summary.skipped_existing,
        concurrency = opts.concurrency.clamp(1, 16),
        "starting BEP 9 metadata materialization pass"
    );

    let sem = Arc::new(Semaphore::new(opts.concurrency.clamp(1, 16)));
    let peer_id = build_peer_id();
    let mut tasks = JoinSet::new();

    for (btih, trackers) in missing {
        let permit = sem.clone().acquire_owned().await?;
        let client = http_client.clone();
        let dir = torrents_dir.to_path_buf();
        tasks.spawn(async move {
            let _permit = permit;
            let res = materialize_one(&client, &dir, &btih, &trackers, peer_id).await;
            (btih, res)
        });
    }

    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((btih, Ok(bytes_len))) => {
                summary.fetched += 1;
                debug!(btih = %btih, torrent_bytes = bytes_len, "materialized verified .torrent via BEP 9");
            }
            Ok((btih, Err(e))) => {
                summary.failed += 1;
                debug!(btih = %btih, error = %e, "BEP 9 metadata fetch did not succeed");
            }
            Err(e) => {
                summary.failed += 1;
                warn!(error = %e, "BEP 9 metadata worker task failed");
            }
        }
    }

    info!(
        candidates = summary.candidates,
        fetched = summary.fetched,
        failed = summary.failed,
        skipped_existing = summary.skipped_existing,
        "completed BEP 9 metadata materialization pass"
    );
    Ok(summary)
}

async fn materialize_one(
    http_client: &reqwest::Client,
    torrents_dir: &Path,
    btih: &str,
    trackers: &[String],
    peer_id: [u8; 20],
) -> Result<usize> {
    let raw_hash = hex::decode(btih).context("decoding BTIH hex")?;
    let info_hash: [u8; 20] = raw_hash
        .try_into()
        .map_err(|_| anyhow::anyhow!("BTIH must be 20 bytes"))?;

    let peers = peers::discover_peers(http_client, info_hash, trackers, peer_id, 24).await;
    if peers.is_empty() {
        anyhow::bail!("no responsive peers returned by trackers");
    }

    let mut info_bytes: Option<Vec<u8>> = None;
    for peer in peers.into_iter().take(12) {
        if let Ok(bytes) = bep9::fetch_info_dict_from_peer(peer, info_hash, peer_id).await {
            info_bytes = Some(bytes);
            break;
        }
    }

    let Some(info_bytes) = info_bytes else {
        anyhow::bail!("no peer supplied verified BEP 9 metadata");
    };

    let torrent_bytes = encode_torrent_from_info(&info_bytes, trackers)
        .context("encoding BEP 3 .torrent wrapper")?;
    let verified = compute_infohash(&torrent_bytes).context("verifying encoded .torrent")?;
    if verified != btih {
        anyhow::bail!("encoded .torrent infohash mismatch: got {verified}, expected {btih}");
    }

    let dest = torrents_dir.join(format!("{btih}.torrent"));
    let tmp = torrents_dir.join(format!("{btih}.torrent.tmp"));
    tokio::fs::write(&tmp, &torrent_bytes)
        .await
        .with_context(|| format!("writing temp .torrent {}", tmp.display()))?;
    tokio::fs::rename(&tmp, &dest)
        .await
        .with_context(|| format!("renaming verified .torrent to {}", dest.display()))?;

    Ok(torrent_bytes.len())
}
