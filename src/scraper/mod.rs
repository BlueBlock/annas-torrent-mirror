pub mod http;
pub mod udp;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::db::SqliteStore;
use crate::models::ScrapeResult;

#[derive(Debug, Default, Clone)]
pub struct ScrapeRunSummary {
    pub targets: usize,
    pub trackers_queried: usize,
    pub trackers_failed: usize,
    pub torrents_updated: usize,
}

/// Run one full multi-tracker scrape pass against active torrents in `store`.
pub async fn run_scrape_pass(
    client: &reqwest::Client,
    store: &SqliteStore,
    fallback_trackers: &[String],
    concurrency: usize,
    limit: usize,
) -> Result<ScrapeRunSummary> {
    let targets = {
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.fetch_scrape_targets(limit)).await??
    };

    if targets.is_empty() {
        info!("no active torrents in catalog; skipping tracker scrape pass");
        return Ok(ScrapeRunSummary::default());
    }

    // Group infohashes by tracker URL so each tracker is scraped in efficient batches.
    let mut by_tracker: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (btih, trackers) in &targets {
        let chosen: Vec<&String> = if trackers.is_empty() {
            fallback_trackers.iter().collect()
        } else {
            trackers.iter().collect()
        };
        for tr in chosen {
            by_tracker.entry(tr.clone()).or_default().push(btih.clone());
        }
    }

    let tracker_count = by_tracker.len();
    info!(
        torrents = targets.len(),
        trackers = tracker_count,
        "starting multi-tracker scrape pass"
    );

    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let mut handles = Vec::with_capacity(tracker_count);

    for (tracker_url, hashes) in by_tracker {
        let sem = Arc::clone(&sem);
        let client = client.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let res = if tracker_url.starts_with("udp://") {
                udp::scrape_udp_tracker(&tracker_url, &hashes).await
            } else if tracker_url.starts_with("http://") || tracker_url.starts_with("https://") {
                http::scrape_http_tracker(&client, &tracker_url, &hashes).await
            } else {
                return None;
            };
            Some((tracker_url, res))
        }));
    }

    let mut merged: HashMap<String, ScrapeResult> = HashMap::new();
    let mut trackers_failed = 0usize;

    for handle in handles {
        let Ok(Some((tracker_url, outcome))) = handle.await else {
            continue;
        };
        match outcome {
            Ok(map) => {
                debug!(tracker = %tracker_url, count = map.len(), "tracker scrape succeeded");
                for (btih, stat) in map {
                    merged
                        .entry(btih)
                        .and_modify(|existing| {
                            existing.seeders = existing.seeders.max(stat.seeders);
                            existing.leechers = existing.leechers.max(stat.leechers);
                            existing.completed = existing.completed.max(stat.completed);
                        })
                        .or_insert(stat);
                }
            }
            Err(e) => {
                warn!(tracker = %tracker_url, error = %e, "tracker scrape failed");
                trackers_failed += 1;
            }
        }
    }

    let batch: Vec<(String, ScrapeResult)> = merged.into_iter().collect();
    let updated = {
        let store = store.clone();
        tokio::task::spawn_blocking(move || -> Result<usize> {
            let count = store.record_scrape_results(&batch)?;
            store.refresh_daily_seeder_stats()?;
            Ok(count)
        })
        .await??
    };

    let summary = ScrapeRunSummary {
        targets: targets.len(),
        trackers_queried: tracker_count,
        trackers_failed,
        torrents_updated: updated,
    };
    info!(?summary, "completed multi-tracker scrape pass");
    Ok(summary)
}
