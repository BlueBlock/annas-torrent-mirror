pub mod bencode;
pub mod json_feed;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::db::SqliteStore;
use crate::models::{Torrent, is_safe_http_url, normalize_btih};

#[derive(Debug, Default, Clone)]
pub struct IngestSummary {
    pub torrents_upserted: usize,
    pub skipped_invalid: usize,
    pub files_mirrored: usize,
    pub mirror_failures: usize,
}

/// Build an HTTP client with sane timeouts and rustls TLS.
pub fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("AnnasTorrentMirror/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building reqwest HTTP client")
}

/// Ingest a `torrents.json` feed from either a local file path, an HTTP(S) URL, or a
/// pipe-separated failover list of mirror candidates (e.g. `https://m1/torrents.json|https://m2/torrents.json|/backup.json`).
/// When multiple mirrors are provided, each remote candidate is probed with a short `HEAD` check
/// (falling back to `GET` on HTTP 405/501) and the first operational, parseable feed is used.
pub async fn ingest_json_feed(
    client: &reqwest::Client,
    store: &SqliteStore,
    feed_spec: &str,
    source_override: Option<&str>,
    mirror_dir: Option<&Path>,
) -> Result<IngestSummary> {
    let candidates: Vec<&str> = feed_spec
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if candidates.is_empty() {
        bail!("empty feed specification");
    }

    let is_failover = candidates.len() > 1;
    let mut errors = Vec::new();
    let mut parsed: Option<(String, Vec<Torrent>)> = None;

    for candidate in &candidates {
        match fetch_feed_bytes(client, candidate, is_failover).await {
            Ok(bytes) => {
                let source = source_override.unwrap_or(candidate);
                match json_feed::parse_json_feed(&bytes, source) {
                    Ok(torrents) => {
                        if is_failover {
                            info!(mirror = %candidate, count = torrents.len(), "selected operational feed mirror");
                        }
                        parsed = Some(((*candidate).to_string(), torrents));
                        break;
                    }
                    Err(e) => {
                        warn!(feed = %candidate, error = %e, "feed candidate returned unparseable JSON");
                        errors.push(format!("{candidate}: {e:#}"));
                    }
                }
            }
            Err(e) => {
                if is_failover {
                    warn!(feed = %candidate, error = %e, "feed mirror unavailable, trying next fallback");
                }
                errors.push(format!("{candidate}: {e:#}"));
            }
        }
    }

    let Some((_selected, torrents)) = parsed else {
        bail!("all feed candidates failed: {}", errors.join(" | "));
    };

    let report = {
        let store = store.clone();
        let batch = torrents.clone();
        tokio::task::spawn_blocking(move || store.upsert_torrents(&batch)).await??
    };

    let mut summary = IngestSummary {
        torrents_upserted: report.processed,
        skipped_invalid: report.skipped_invalid_btih,
        ..Default::default()
    };

    if let Some(dir) = mirror_dir {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("creating torrent mirror directory {}", dir.display()))?;
        mirror_missing_torrents(client, &torrents, dir, &mut summary).await;
    }

    Ok(summary)
}

async fn fetch_feed_bytes(
    client: &reqwest::Client,
    candidate: &str,
    probe_head_first: bool,
) -> Result<Vec<u8>> {
    if !is_safe_http_url(candidate) {
        info!(feed = candidate, "reading local JSON catalog feed");
        return tokio::fs::read(candidate)
            .await
            .with_context(|| format!("reading local feed file {candidate}"));
    }

    if probe_head_first {
        let head = client
            .head(candidate)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .with_context(|| format!("HEAD probe {candidate}"))?;
        let status = head.status();
        // Proceed to GET on 2xx/3xx or when a server does not implement HEAD (405/501).
        if !status.is_success()
            && !status.is_redirection()
            && status != reqwest::StatusCode::METHOD_NOT_ALLOWED
            && status != reqwest::StatusCode::NOT_IMPLEMENTED
        {
            bail!("HEAD probe {candidate} returned HTTP {status}");
        }
    }

    info!(feed = candidate, "fetching remote JSON catalog feed");
    let mut resp = client
        .get(candidate)
        .send()
        .await
        .with_context(|| format!("GET {candidate}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("feed {candidate} returned HTTP {status}");
    }
    let max_bytes = json_feed::MAX_JSON_FEED_DECOMPRESSED_BYTES;
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        bail!("feed {candidate} exceeds {max_bytes} byte limit");
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("reading response body from {candidate}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("feed {candidate} exceeds {max_bytes} byte limit");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Recursively scan a local directory for `*.torrent` files, parse them with pure-Rust bencode,
/// upsert them into SQLite, and optionally copy them into `mirror_dir/<btih>.torrent`.
pub async fn ingest_torrent_directory(
    store: &SqliteStore,
    dir: &Path,
    top_level_group: &str,
    group_name: &str,
    source_override: Option<&str>,
    mirror_dir: Option<&Path>,
) -> Result<IngestSummary> {
    if !dir.exists() {
        bail!("torrent directory does not exist: {}", dir.display());
    }

    if let Some(mdir) = mirror_dir {
        tokio::fs::create_dir_all(mdir).await?;
    }

    let source_label = source_override
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("dir:{}", dir.display()));

    let mut parsed_torrents = Vec::new();
    let mut skipped_invalid = 0usize;
    let mut files_mirrored = 0usize;

    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&current)
            .await
            .with_context(|| format!("reading directory {}", current.display()))?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("torrent") {
                continue;
            }
            let bytes = match tokio::fs::read(&path).await {
                Ok(b) => b,
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "failed reading .torrent file");
                    skipped_invalid += 1;
                    continue;
                }
            };
            let fallback_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown.torrent");

            match bencode::parse_torrent_file(
                &bytes,
                fallback_name,
                top_level_group,
                group_name,
                &source_label,
            ) {
                Ok(t) => {
                    if let Some(mdir) = mirror_dir {
                        let dest = mdir.join(format!("{}.torrent", t.btih));
                        if !dest.exists() && tokio::fs::write(&dest, &bytes).await.is_ok() {
                            files_mirrored += 1;
                        }
                    }
                    parsed_torrents.push(t);
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "skipping invalid .torrent file");
                    skipped_invalid += 1;
                }
            }
        }
    }

    let report = {
        let store = store.clone();
        let batch = parsed_torrents;
        tokio::task::spawn_blocking(move || store.upsert_torrents(&batch)).await??
    };

    Ok(IngestSummary {
        torrents_upserted: report.processed,
        skipped_invalid: skipped_invalid + report.skipped_invalid_btih,
        files_mirrored,
        mirror_failures: 0,
    })
}

async fn mirror_missing_torrents(
    client: &reqwest::Client,
    torrents: &[Torrent],
    mirror_dir: &Path,
    summary: &mut IngestSummary,
) {
    for t in torrents {
        let Some(btih) = normalize_btih(&t.btih) else {
            continue;
        };
        if !is_safe_http_url(&t.url) {
            continue;
        }
        let dest = mirror_dir.join(format!("{btih}.torrent"));
        if dest.exists() {
            continue;
        }
        match download_verified_torrent(client, &t.url, &btih, &dest).await {
            Ok(_) => summary.files_mirrored += 1,
            Err(e) => {
                warn!(btih = %btih, url = %t.url, error = %e, "failed mirroring torrent file");
                summary.mirror_failures += 1;
            }
        }
    }
}

/// Download a `.torrent` file from `url`, verify its bencode structure and SHA-1 `btih` infohash,
/// and write it atomically to `dest`. Returns the file size in bytes.
pub async fn download_verified_torrent(
    client: &reqwest::Client,
    url: &str,
    expected_btih: &str,
    dest: &Path,
) -> Result<usize> {
    let expected = normalize_btih(expected_btih)
        .ok_or_else(|| anyhow::anyhow!("invalid expected BTIH: {expected_btih}"))?;
    let resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    let bytes = resp.bytes().await?;
    verify_torrent_bytes(&bytes, &expected)?;

    atomic_write_file(dest, &bytes).await?;
    Ok(bytes.len())
}

/// Verify that `bytes` is a valid bencoded `.torrent` whose BEP 3 SHA-1 infohash equals `expected_btih`.
pub fn verify_torrent_bytes(bytes: &[u8], expected_btih: &str) -> Result<()> {
    let actual = bencode::compute_infohash(bytes)
        .map_err(|e| anyhow::anyhow!("downloaded payload is not a valid .torrent file: {e}"))?;
    if actual != expected_btih {
        bail!("infohash mismatch: expected {expected_btih}, got {actual}");
    }
    Ok(())
}

/// Write `bytes` atomically to `dest` via a sibling `.part` file.
pub async fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<()> {
    let mut part_name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "file".into());
    part_name.push(".part");
    let tmp = dest.with_file_name(part_name);
    tokio::fs::write(&tmp, bytes).await?;
    if let Err(e) = tokio::fs::rename(&tmp, dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok(())
}
