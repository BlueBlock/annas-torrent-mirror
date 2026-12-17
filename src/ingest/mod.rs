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

/// Ingest a `torrents.json` feed from either a local file path or an HTTP(S) URL.
pub async fn ingest_json_feed(
    client: &reqwest::Client,
    store: &SqliteStore,
    feed_spec: &str,
    source_override: Option<&str>,
    mirror_dir: Option<&Path>,
) -> Result<IngestSummary> {
    let default_source = source_override.unwrap_or(feed_spec);
    let bytes = if is_safe_http_url(feed_spec) {
        info!(feed = feed_spec, "fetching remote JSON catalog feed");
        let resp = client
            .get(feed_spec)
            .send()
            .await
            .with_context(|| format!("GET {feed_spec}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("feed {feed_spec} returned HTTP {status}");
        }
        resp.bytes()
            .await
            .with_context(|| format!("reading response body from {feed_spec}"))?
            .to_vec()
    } else {
        info!(feed = feed_spec, "reading local JSON catalog feed");
        tokio::fs::read(feed_spec)
            .await
            .with_context(|| format!("reading local feed file {feed_spec}"))?
    };

    let torrents = json_feed::parse_json_feed(&bytes, default_source)?;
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
        match download_verified_torrent(client, &t.url, &dest).await {
            Ok(()) => summary.files_mirrored += 1,
            Err(e) => {
                warn!(btih = %btih, url = %t.url, error = %e, "failed mirroring torrent file");
                summary.mirror_failures += 1;
            }
        }
    }
}

async fn download_verified_torrent(client: &reqwest::Client, url: &str, dest: &Path) -> Result<()> {
    let resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    let bytes = resp.bytes().await?;
    // Sanity check: a valid bencoded torrent file always begins with 'd' (dictionary).
    if bytes.first() != Some(&b'd') {
        bail!("downloaded payload is not a valid bencoded torrent file");
    }

    let tmp = dest.with_extension("torrent.part");
    tokio::fs::write(&tmp, &bytes).await?;
    tokio::fs::rename(&tmp, dest).await?;
    Ok(())
}
