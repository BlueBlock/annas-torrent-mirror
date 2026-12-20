use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

use crate::db::SqliteStore;
use crate::ingest::{atomic_write_file, download_verified_torrent, verify_torrent_bytes};
use crate::models::{
    GeneratedTorrentEntry, PriorityMode, format_data_size, is_safe_http_url, normalize_btih,
    unique_torrent_filename,
};

#[derive(Debug, Clone)]
pub struct PackOptions {
    pub out_dir: PathBuf,
    pub mirror_dir: PathBuf,
    pub max_tb: Option<f64>,
    pub group: Option<String>,
    pub include_zero_seeders: bool,
    pub priority: PriorityMode,
    pub local_only: bool,
    pub write_magnets: Option<PathBuf>,
    pub concurrency: usize,
    pub dry_run: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PackSummary {
    pub selected: usize,
    pub total_data_bytes: i64,
    pub copied_local: usize,
    pub downloaded: usize,
    pub skipped_existing: usize,
    pub missing_or_failed: usize,
    pub magnets_written: usize,
}

enum ItemOutcome {
    SkippedExisting { filename: String },
    CopiedLocal { filename: String, file_bytes: usize },
    Downloaded { filename: String, file_bytes: usize },
    Failed { filename: String, reason: String },
}

/// Select prioritized low-seeder torrents up to `opts.max_tb` (or unlimited when `None`) and
/// materialize verified `.torrent` files into `opts.out_dir` (e.g. a BitTorrent client watch folder).
pub async fn pack_seeding_torrents(
    client: &reqwest::Client,
    store: &SqliteStore,
    opts: &PackOptions,
) -> Result<PackSummary> {
    if let Some(tb) = opts.max_tb
        && (!tb.is_finite() || tb <= 0.0 || tb > 10_000.0)
    {
        bail!("--max-tb must be a positive number up to 10000 (or omitted for no limit)");
    }

    let entries = {
        let store = store.clone();
        let max_tb = opts.max_tb;
        let group = opts.group.clone();
        let include_zero = opts.include_zero_seeders;
        let priority = opts.priority;
        tokio::task::spawn_blocking(move || {
            store.generate_torrent_list_with_priority(
                max_tb,
                "both",
                group.as_deref(),
                include_zero,
                false,
                priority,
            )
        })
        .await??
    };

    let total_data_bytes: i64 = entries.iter().map(|e| e.data_size.max(0)).sum();
    let selected = entries.len();

    let mut used_names = HashSet::new();
    let planned: Vec<(String, GeneratedTorrentEntry)> = entries
        .into_iter()
        .map(|entry| {
            let name = unique_torrent_filename(&mut used_names, &entry.display_name, &entry.btih);
            (name, entry)
        })
        .collect();

    if opts.dry_run {
        for (idx, (filename, entry)) in planned.iter().enumerate() {
            println!(
                "[dry-run] {}/{}: {} (data: {}, seeders: {})",
                idx + 1,
                selected,
                filename,
                format_data_size(entry.data_size),
                entry.seeders
            );
        }
        return Ok(PackSummary {
            selected,
            total_data_bytes,
            ..Default::default()
        });
    }

    tokio::fs::create_dir_all(&opts.out_dir)
        .await
        .with_context(|| format!("creating output directory {}", opts.out_dir.display()))?;

    let mut summary = PackSummary {
        selected,
        total_data_bytes,
        ..Default::default()
    };

    if let Some(magnets_path) = &opts.write_magnets {
        let mut lines = String::new();
        let mut count = 0usize;
        for (_, entry) in &planned {
            if let Some(m) = entry
                .magnet_link
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                lines.push_str(m.trim());
                lines.push('\n');
                count += 1;
            }
        }
        if let Some(parent) = magnets_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        atomic_write_file(magnets_path, lines.as_bytes()).await?;
        summary.magnets_written = count;
    }

    let sem = Arc::new(Semaphore::new(opts.concurrency.max(1)));
    let mut join_set = JoinSet::new();

    for (filename, entry) in planned {
        let permit = sem.clone().acquire_owned().await?;
        let client = client.clone();
        let out_dir = opts.out_dir.clone();
        let mirror_dir = opts.mirror_dir.clone();
        let local_only = opts.local_only;

        join_set.spawn(async move {
            let _permit = permit;
            materialize_one(&client, &out_dir, &mirror_dir, local_only, filename, entry).await
        });
    }

    let mut completed = 0usize;
    while let Some(joined) = join_set.join_next().await {
        completed += 1;
        match joined? {
            ItemOutcome::SkippedExisting { filename } => {
                summary.skipped_existing += 1;
                println!("{completed}/{selected}: {filename} [skipped: already exists]");
            }
            ItemOutcome::CopiedLocal {
                filename,
                file_bytes,
            } => {
                summary.copied_local += 1;
                println!(
                    "{completed}/{selected}: {filename} ({}) [local mirror]",
                    format_data_size(file_bytes as i64)
                );
            }
            ItemOutcome::Downloaded {
                filename,
                file_bytes,
            } => {
                summary.downloaded += 1;
                println!(
                    "{completed}/{selected}: {filename} ({}) [downloaded]",
                    format_data_size(file_bytes as i64)
                );
            }
            ItemOutcome::Failed { filename, reason } => {
                summary.missing_or_failed += 1;
                warn!(file = %filename, reason = %reason, "could not materialize .torrent file");
                println!("{completed}/{selected}: {filename} [missing/failed: {reason}]");
            }
        }
    }

    Ok(summary)
}

async fn materialize_one(
    client: &reqwest::Client,
    out_dir: &std::path::Path,
    mirror_dir: &std::path::Path,
    local_only: bool,
    filename: String,
    entry: GeneratedTorrentEntry,
) -> ItemOutcome {
    let Some(btih) = normalize_btih(&entry.btih) else {
        return ItemOutcome::Failed {
            filename,
            reason: "invalid BTIH".to_string(),
        };
    };

    let dest = out_dir.join(&filename);
    if dest.exists() {
        return ItemOutcome::SkippedExisting { filename };
    }

    // 1. Prefer verified locally mirrored .torrent file.
    let local_src = mirror_dir.join(format!("{btih}.torrent"));
    if local_src.exists() {
        match tokio::fs::read(&local_src).await {
            Ok(bytes) => match verify_torrent_bytes(&bytes, &btih) {
                Ok(()) => match atomic_write_file(&dest, &bytes).await {
                    Ok(()) => {
                        return ItemOutcome::CopiedLocal {
                            filename,
                            file_bytes: bytes.len(),
                        };
                    }
                    Err(e) => {
                        return ItemOutcome::Failed {
                            filename,
                            reason: format!("writing {}: {e}", dest.display()),
                        };
                    }
                },
                Err(e) => {
                    warn!(btih = %btih, error = %e, "local mirrored torrent failed BTIH verification");
                }
            },
            Err(e) => {
                warn!(path = %local_src.display(), error = %e, "failed reading local mirror file");
            }
        }
    }

    // 2. Optionally fetch from the catalog's configured HTTP(S) URL with SHA-1 BTIH verification.
    if local_only {
        return ItemOutcome::Failed {
            filename,
            reason: "not found in local mirror (--local-only)".to_string(),
        };
    }

    let Some(url) = entry.torrent_url.as_deref().filter(|u| is_safe_http_url(u)) else {
        return ItemOutcome::Failed {
            filename,
            reason: "no local mirror or HTTP(S) torrent URL available".to_string(),
        };
    };

    match download_verified_torrent(client, url, &btih, &dest).await {
        Ok(file_bytes) => ItemOutcome::Downloaded {
            filename,
            file_bytes,
        },
        Err(e) => ItemOutcome::Failed {
            filename,
            reason: format!("{e:#}"),
        },
    }
}
