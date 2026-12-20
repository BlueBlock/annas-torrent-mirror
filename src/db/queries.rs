use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::db::SqliteStore;
use crate::models::{
    CatalogSummary, DailySeederStat, GeneratedTorrentEntry, GroupData, PriorityMode, ScrapeResult,
    SeederHistoryPoint, Torrent, TorrentView, aa_priority_score, extract_trackers_from_magnet,
    format_data_size, normalize_btih,
};

const TORRENT_SELECT_COLS: &str = r#"
    btih,
    COALESCE(url, ''),
    COALESCE(top_level_group_name, ''),
    COALESCE(group_name, ''),
    COALESCE(display_name, ''),
    COALESCE(added_to_torrents_list, ''),
    COALESCE(is_metadata, 0),
    COALESCE(magnet_link, ''),
    COALESCE(torrent_size, 0),
    COALESCE(num_files, 0),
    COALESCE(data_size, 0),
    COALESCE(aa_currently_seeding, 0),
    COALESCE(obsolete, 0),
    COALESCE(embargo, 0),
    COALESCE(seeders, 0),
    COALESCE(leechers, 0),
    COALESCE(completed, 0),
    COALESCE(stats_scraped_at, ''),
    COALESCE(partially_broken, 0),
    COALESCE(source, ''),
    COALESCE(trackers_json, '[]'),
    prev_seeders
"#;

fn row_to_torrent(row: &Row<'_>) -> rusqlite::Result<Torrent> {
    let trackers_json: String = row.get(20)?;
    let trackers: Vec<String> = serde_json::from_str(&trackers_json).unwrap_or_default();

    Ok(Torrent {
        btih: row.get(0)?,
        url: row.get(1)?,
        top_level_group_name: row.get(2)?,
        group_name: row.get(3)?,
        display_name: row.get(4)?,
        added_to_torrents_list_at: row.get(5)?,
        is_metadata: row.get::<_, i64>(6)? != 0,
        magnet_link: row.get(7)?,
        torrent_size: row.get(8)?,
        num_files: row.get(9)?,
        data_size: row.get(10)?,
        aa_currently_seeding: row.get::<_, i64>(11)? != 0,
        obsolete: row.get::<_, i64>(12)? != 0,
        embargo: row.get::<_, i64>(13)? != 0,
        seeders: row.get(14)?,
        prev_seeders: row.get(21)?,
        leechers: row.get(15)?,
        completed: row.get(16)?,
        stats_scraped_at: row.get(17)?,
        partially_broken: row.get::<_, i64>(18)? != 0,
        source: row.get(19)?,
        trackers,
    })
}

/// Summary of an upsert batch.
#[derive(Debug, Default, Clone, Copy)]
pub struct UpsertReport {
    pub processed: usize,
    pub skipped_invalid_btih: usize,
}

impl SqliteStore {
    /// Insert or update a batch of torrents inside a single transaction while
    /// preserving locally scraped seeder/leecher stats whenever already present.
    pub fn upsert_torrents(&self, torrents: &[Torrent]) -> Result<UpsertReport> {
        let now = Timestamp::now().to_string();
        self.with_write(|conn| {
            let tx = conn.transaction()?;
            let mut stmt = tx.prepare_cached(
                r#"
                INSERT INTO torrents (
                    btih, url, top_level_group_name, group_name, display_name,
                    added_to_torrents_list, is_metadata, magnet_link, torrent_size,
                    num_files, data_size, aa_currently_seeding, obsolete, embargo,
                    seeders, leechers, completed, stats_scraped_at, partially_broken,
                    source, trackers_json, updated_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9,
                    ?10, ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17, ?18, ?19,
                    ?20, ?21, ?22
                )
                ON CONFLICT(btih) DO UPDATE SET
                    url = CASE WHEN excluded.url != '' THEN excluded.url ELSE torrents.url END,
                    top_level_group_name = CASE WHEN excluded.top_level_group_name != '' THEN excluded.top_level_group_name ELSE torrents.top_level_group_name END,
                    group_name = CASE WHEN excluded.group_name != '' THEN excluded.group_name ELSE torrents.group_name END,
                    display_name = CASE WHEN excluded.display_name != '' THEN excluded.display_name ELSE torrents.display_name END,
                    added_to_torrents_list = CASE WHEN excluded.added_to_torrents_list != '' THEN excluded.added_to_torrents_list ELSE torrents.added_to_torrents_list END,
                    is_metadata = excluded.is_metadata,
                    magnet_link = CASE WHEN excluded.magnet_link != '' THEN excluded.magnet_link ELSE torrents.magnet_link END,
                    torrent_size = CASE WHEN excluded.torrent_size > 0 THEN excluded.torrent_size ELSE torrents.torrent_size END,
                    num_files = CASE WHEN excluded.num_files > 0 THEN excluded.num_files ELSE torrents.num_files END,
                    data_size = CASE WHEN excluded.data_size > 0 THEN excluded.data_size ELSE torrents.data_size END,
                    aa_currently_seeding = excluded.aa_currently_seeding,
                    obsolete = excluded.obsolete,
                    embargo = excluded.embargo,
                    partially_broken = excluded.partially_broken,
                    seeders = CASE WHEN torrents.stats_scraped_at IS NULL OR torrents.stats_scraped_at = '' THEN excluded.seeders ELSE torrents.seeders END,
                    leechers = CASE WHEN torrents.stats_scraped_at IS NULL OR torrents.stats_scraped_at = '' THEN excluded.leechers ELSE torrents.leechers END,
                    completed = CASE WHEN torrents.stats_scraped_at IS NULL OR torrents.stats_scraped_at = '' THEN excluded.completed ELSE torrents.completed END,
                    stats_scraped_at = CASE WHEN torrents.stats_scraped_at IS NULL OR torrents.stats_scraped_at = '' THEN excluded.stats_scraped_at ELSE torrents.stats_scraped_at END,
                    source = CASE WHEN excluded.source != '' THEN excluded.source ELSE torrents.source END,
                    trackers_json = CASE WHEN excluded.trackers_json != '[]' THEN excluded.trackers_json ELSE torrents.trackers_json END,
                    updated_at = excluded.updated_at
                "#,
            )?;

            let mut report = UpsertReport::default();
            for t in torrents {
                let Some(btih) = normalize_btih(&t.btih) else {
                    report.skipped_invalid_btih += 1;
                    continue;
                };

                let trackers = if t.trackers.is_empty() {
                    extract_trackers_from_magnet(&t.magnet_link)
                } else {
                    t.trackers.clone()
                };
                let trackers_json =
                    serde_json::to_string(&trackers).unwrap_or_else(|_| "[]".to_string());

                stmt.execute(params![
                    btih,
                    t.url,
                    t.top_level_group_name,
                    t.group_name,
                    t.display_name,
                    t.added_to_torrents_list_at,
                    i64::from(t.is_metadata),
                    t.magnet_link,
                    t.torrent_size,
                    t.num_files,
                    t.data_size,
                    i64::from(t.aa_currently_seeding),
                    i64::from(t.obsolete),
                    i64::from(t.embargo),
                    t.seeders,
                    t.leechers,
                    t.completed,
                    t.stats_scraped_at,
                    i64::from(t.partially_broken),
                    t.source,
                    trackers_json,
                    now,
                ])?;
                report.processed += 1;
            }
            drop(stmt);
            tx.commit()?;
            Ok(report)
        })
    }

    /// Record a batch of tracker scrape outcomes in one transaction.
    pub fn record_scrape_results(&self, results: &[(String, ScrapeResult)]) -> Result<usize> {
        if results.is_empty() {
            return Ok(0);
        }
        let scraped_at = Timestamp::now().to_string();
        self.with_write(|conn| {
            let tx = conn.transaction()?;
            let mut update_stmt = tx.prepare_cached(
                r#"
                UPDATE torrents
                SET prev_seeders = CASE
                        WHEN stats_scraped_at IS NOT NULL AND stats_scraped_at != '' THEN seeders
                        ELSE NULL
                    END,
                    seeders = ?1,
                    leechers = ?2,
                    completed = ?3,
                    stats_scraped_at = ?4,
                    updated_at = ?4
                WHERE btih = ?5
                "#,
            )?;
            let mut insert_hist = tx.prepare_cached(
                r#"
                INSERT INTO torrent_updates (btih, seeders, leechers, completed, stats_scraped_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
                "#,
            )?;

            let mut updated = 0usize;
            for (btih, res) in results {
                let changed = update_stmt.execute(params![
                    res.seeders,
                    res.leechers,
                    res.completed,
                    scraped_at,
                    btih
                ])?;
                if changed > 0 {
                    insert_hist.execute(params![
                        btih,
                        res.seeders,
                        res.leechers,
                        res.completed,
                        scraped_at
                    ])?;
                    updated += 1;
                }
            }
            drop(update_stmt);
            drop(insert_hist);
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Compute and upsert today's aggregate TB-by-seeder-bucket stats.
    pub fn refresh_daily_seeder_stats(&self) -> Result<DailySeederStat> {
        let (low_tb, med_tb, high_tb) = self.with_read(|conn| {
            conn.query_row(
                r#"
                SELECT
                    COALESCE(SUM(CASE WHEN seeders < 4 THEN data_size ELSE 0 END), 0) / 1099511627776.0,
                    COALESCE(SUM(CASE WHEN seeders BETWEEN 4 AND 10 THEN data_size ELSE 0 END), 0) / 1099511627776.0,
                    COALESCE(SUM(CASE WHEN seeders > 10 THEN data_size ELSE 0 END), 0) / 1099511627776.0
                FROM torrents
                WHERE embargo = 0 AND obsolete = 0
                "#,
                [],
                |row| Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?, row.get::<_, f64>(2)?)),
            )
            .map_err(Into::into)
        })?;

        let today = Timestamp::now().strftime("%Y-%m-%d").to_string();
        self.with_write(|conn| {
            conn.execute(
                r#"
                INSERT INTO daily_seeder_stats (date, low_seeders_tb, medium_seeders_tb, high_seeders_tb)
                VALUES (?1, ?2, ?3, ?4)
                ON CONFLICT(date) DO UPDATE SET
                    low_seeders_tb = excluded.low_seeders_tb,
                    medium_seeders_tb = excluded.medium_seeders_tb,
                    high_seeders_tb = excluded.high_seeders_tb
                "#,
                params![today, low_tb, med_tb, high_tb],
            )?;
            Ok(())
        })?;

        Ok(DailySeederStat {
            date: today,
            low_seeders_tb: low_tb,
            medium_seeders_tb: med_tb,
            high_seeders_tb: high_tb,
        })
    }

    /// Roll up raw `torrent_updates` rows older than `retention_days` into `daily_torrent_history`
    /// and prune the rolled-up raw rows so the DB stays compact over years of scraping.
    pub fn rollup_and_prune_history(&self, retention_days: i64) -> Result<usize> {
        if retention_days <= 0 {
            return Ok(0);
        }
        let cutoff = Timestamp::now()
            .checked_sub(SignedDuration::from_hours(
                retention_days.saturating_mul(24),
            ))
            .unwrap_or_else(|_| Timestamp::now())
            .strftime("%Y-%m-%d")
            .to_string();

        self.with_write(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                r#"
                INSERT INTO daily_torrent_history (btih, date, avg_seeders, sample_count)
                SELECT
                    btih,
                    SUBSTR(stats_scraped_at, 1, 10) AS d,
                    AVG(seeders),
                    COUNT(*)
                FROM torrent_updates
                WHERE SUBSTR(stats_scraped_at, 1, 10) < ?1
                  AND LENGTH(stats_scraped_at) >= 10
                GROUP BY btih, d
                ON CONFLICT(btih, date) DO UPDATE SET
                    avg_seeders = (
                        (daily_torrent_history.avg_seeders * daily_torrent_history.sample_count)
                        + (excluded.avg_seeders * excluded.sample_count)
                    ) / (daily_torrent_history.sample_count + excluded.sample_count),
                    sample_count = daily_torrent_history.sample_count + excluded.sample_count
                "#,
                params![cutoff],
            )?;
            let deleted = tx.execute(
                "DELETE FROM torrent_updates WHERE SUBSTR(stats_scraped_at, 1, 10) < ?1",
                params![cutoff],
            )?;
            tx.commit()?;
            Ok(deleted)
        })
    }

    /// Fetch deterministic, sorted group previews (at most `preview_limit` torrents per group).
    /// Supports optional case-insensitive substring search across display_name, group_name, and btih.
    pub fn fetch_grouped_torrents(
        &self,
        preview_limit: usize,
        search: Option<&str>,
    ) -> Result<Vec<GroupData>> {
        let search_filter = search
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_ascii_lowercase()));

        let torrents = self.with_read(|conn| {
            let mut results = Vec::new();
            if let Some(pattern) = &search_filter {
                let sql = format!(
                    r#"
                    SELECT {TORRENT_SELECT_COLS}
                    FROM torrents
                    WHERE LOWER(display_name) LIKE ?1
                       OR LOWER(group_name) LIKE ?1
                       OR LOWER(top_level_group_name) LIKE ?1
                       OR btih LIKE ?1
                    ORDER BY top_level_group_name ASC, group_name ASC, seeders ASC, display_name ASC
                    "#
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![pattern], row_to_torrent)?;
                for row in rows {
                    results.push(row?);
                }
            } else {
                let sql = format!(
                    r#"
                    SELECT {TORRENT_SELECT_COLS}
                    FROM torrents
                    ORDER BY top_level_group_name ASC, group_name ASC, seeders ASC, display_name ASC
                    "#
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map([], row_to_torrent)?;
                for row in rows {
                    results.push(row?);
                }
            }
            Ok(results)
        })?;

        // BTreeMap ensures deterministic alphabetical ordering on every page render.
        let mut grouped: BTreeMap<(String, String), Vec<Torrent>> = BTreeMap::new();
        for t in torrents {
            grouped
                .entry((t.top_level_group_name.clone(), t.group_name.clone()))
                .or_default()
                .push(t);
        }

        let mut groups = Vec::with_capacity(grouped.len());
        for ((top_level, group_name), items) in grouped {
            let total_count = items.len();
            let total_bytes: i64 = items.iter().map(|t| t.data_size.max(0)).sum();
            let low_seeder_count = items
                .iter()
                .filter(|t| !t.obsolete && !t.embargo && t.seeders < 4)
                .count();
            let preview: Vec<TorrentView> = items
                .iter()
                .take(preview_limit)
                .map(TorrentView::from_torrent)
                .collect();

            groups.push(GroupData {
                top_level_group_name: top_level,
                group_name,
                torrents: preview,
                total_count,
                total_size_formatted: format_data_size(total_bytes),
                low_seeder_count,
            });
        }
        Ok(groups)
    }

    pub fn fetch_group_torrents(&self, group_name: &str) -> Result<Vec<Torrent>> {
        self.with_read(|conn| {
            let sql = format!(
                r#"
                SELECT {TORRENT_SELECT_COLS}
                FROM torrents
                WHERE group_name = ?1
                ORDER BY seeders ASC, display_name ASC
                "#
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![group_name], row_to_torrent)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn fetch_all_torrents(&self) -> Result<Vec<Torrent>> {
        self.with_read(|conn| {
            let sql = format!(
                "SELECT {TORRENT_SELECT_COLS} FROM torrents ORDER BY top_level_group_name ASC, group_name ASC, display_name ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_torrent)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn fetch_torrent_by_btih(&self, btih: &str) -> Result<Option<Torrent>> {
        let Some(normalized) = normalize_btih(btih) else {
            return Ok(None);
        };
        self.with_read(|conn| {
            let sql = format!("SELECT {TORRENT_SELECT_COLS} FROM torrents WHERE btih = ?1");
            conn.query_row(&sql, params![normalized], row_to_torrent)
                .optional()
                .map_err(Into::into)
        })
    }

    /// Fetch `(btih, trackers)` pairs for scraping, prioritizing oldest-scraped torrents first.
    pub fn fetch_scrape_targets(&self, limit: usize) -> Result<Vec<(String, Vec<String>)>> {
        self.with_read(|conn| {
            let sql = if limit > 0 {
                r#"
                SELECT btih, COALESCE(magnet_link, ''), COALESCE(trackers_json, '[]')
                FROM torrents
                WHERE obsolete = 0
                ORDER BY COALESCE(stats_scraped_at, '') ASC
                LIMIT ?1
                "#
            } else {
                r#"
                SELECT btih, COALESCE(magnet_link, ''), COALESCE(trackers_json, '[]')
                FROM torrents
                WHERE obsolete = 0
                ORDER BY COALESCE(stats_scraped_at, '') ASC
                "#
            };

            let mut stmt = conn.prepare(sql)?;
            let mapper = |row: &Row<'_>| -> rusqlite::Result<(String, Vec<String>)> {
                let btih: String = row.get(0)?;
                let magnet: String = row.get(1)?;
                let trackers_json: String = row.get(2)?;
                let mut trackers: Vec<String> =
                    serde_json::from_str(&trackers_json).unwrap_or_default();
                if trackers.is_empty() {
                    trackers = extract_trackers_from_magnet(&magnet);
                }
                Ok((btih, trackers))
            };

            let mut out = Vec::new();
            if limit > 0 {
                for r in stmt.query_map(params![limit as i64], mapper)? {
                    out.push(r?);
                }
            } else {
                for r in stmt.query_map([], mapper)? {
                    out.push(r?);
                }
            }
            Ok(out)
        })
    }

    /// Combined daily seeder history for one torrent (merges rolled-up + recent raw updates).
    pub fn fetch_torrent_seeder_history(&self, btih: &str) -> Result<Vec<SeederHistoryPoint>> {
        let Some(normalized) = normalize_btih(btih) else {
            return Ok(Vec::new());
        };
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                r#"
                SELECT date, AVG(avg_seeders) AS seeders
                FROM (
                    SELECT date, avg_seeders
                    FROM daily_torrent_history
                    WHERE btih = ?1
                    UNION ALL
                    SELECT SUBSTR(stats_scraped_at, 1, 10) AS date, AVG(seeders) AS avg_seeders
                    FROM torrent_updates
                    WHERE btih = ?1 AND LENGTH(stats_scraped_at) >= 10
                    GROUP BY SUBSTR(stats_scraped_at, 1, 10)
                )
                GROUP BY date
                ORDER BY date ASC
                "#,
            )?;
            let rows = stmt.query_map(params![normalized], |row| {
                Ok(SeederHistoryPoint {
                    date: row.get(0)?,
                    seeders: row.get(1)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn fetch_daily_seeder_stats(&self) -> Result<Vec<DailySeederStat>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT SUBSTR(date, 1, 10), low_seeders_tb, medium_seeders_tb, high_seeders_tb FROM daily_seeder_stats ORDER BY date ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(DailySeederStat {
                    date: row.get(0)?,
                    low_seeders_tb: row.get(1)?,
                    medium_seeders_tb: row.get(2)?,
                    high_seeders_tb: row.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn fetch_catalog_summary(&self) -> Result<CatalogSummary> {
        self.with_read(|conn| {
            conn.query_row(
                r#"
                SELECT
                    COUNT(*) AS total_torrents,
                    COALESCE(SUM(CASE WHEN obsolete = 0 AND embargo = 0 THEN 1 ELSE 0 END), 0) AS active_torrents,
                    COALESCE(SUM(CASE WHEN obsolete = 0 AND embargo = 0 THEN data_size ELSE 0 END), 0) AS total_data_bytes,
                    COALESCE(SUM(CASE WHEN obsolete = 0 AND embargo = 0 AND seeders < 4 THEN 1 ELSE 0 END), 0) AS low_seeder_torrents,
                    COALESCE(SUM(CASE WHEN obsolete = 0 AND embargo = 0 AND seeders = 0 THEN 1 ELSE 0 END), 0) AS zero_seeder_torrents,
                    COALESCE(SUM(CASE WHEN obsolete = 0 AND embargo = 0 AND seeders = 0 AND leechers > 0 THEN 1 ELSE 0 END), 0) AS stuck_torrents,
                    COALESCE(SUM(CASE WHEN obsolete = 0 AND embargo = 0 AND prev_seeders IS NOT NULL AND seeders < prev_seeders THEN 1 ELSE 0 END), 0) AS dropping_torrents,
                    COUNT(DISTINCT group_name) AS group_count,
                    MAX(NULLIF(stats_scraped_at, '')) AS last_scraped_at
                FROM torrents
                "#,
                [],
                |row| {
                    Ok(CatalogSummary {
                        total_torrents: row.get(0)?,
                        active_torrents: row.get(1)?,
                        total_data_bytes: row.get(2)?,
                        low_seeder_torrents: row.get(3)?,
                        zero_seeder_torrents: row.get(4)?,
                        stuck_torrents: row.get(5)?,
                        dropping_torrents: row.get(6)?,
                        group_count: row.get(7)?,
                        last_scraped_at: row.get(8)?,
                    })
                },
            )
            .map_err(Into::into)
        })
    }

    /// Generate a prioritized seeding list up to `max_tb` (in TiB, matching legacy behavior),
    /// prioritizing the lowest-seeder active torrents first. Pass `None` for no size cap.
    pub fn generate_torrent_list(
        &self,
        max_tb: Option<f64>,
        list_type: &str,
        group_filter: Option<&str>,
        include_zero_seeders: bool,
        mirror_torrents: bool,
    ) -> Result<Vec<GeneratedTorrentEntry>> {
        self.generate_torrent_list_with_priority(
            max_tb,
            list_type,
            group_filter,
            include_zero_seeders,
            mirror_torrents,
            PriorityMode::Seeders,
        )
    }

    /// Generate a prioritized seeding list using the selected `PriorityMode`.
    pub fn generate_torrent_list_with_priority(
        &self,
        max_tb: Option<f64>,
        list_type: &str,
        group_filter: Option<&str>,
        include_zero_seeders: bool,
        mirror_torrents: bool,
        priority: PriorityMode,
    ) -> Result<Vec<GeneratedTorrentEntry>> {
        let max_bytes: Option<i64> = match max_tb {
            Some(tb) => {
                if !tb.is_finite() || tb <= 0.0 {
                    return Ok(Vec::new());
                }
                let scaled = tb * 1024.0 * 1024.0 * 1024.0 * 1024.0;
                if scaled >= i64::MAX as f64 {
                    Some(i64::MAX)
                } else {
                    Some(scaled as i64)
                }
            }
            None => None,
        };
        let min_seeders = if include_zero_seeders { 0 } else { 1 };
        let group = group_filter.map(str::trim).filter(|s| !s.is_empty());

        struct Candidate {
            btih: String,
            display_name: String,
            magnet_link: String,
            url: String,
            data_size: i64,
            torrent_size: i64,
            seeders: i64,
            leechers: i64,
        }

        let mut candidates = self.with_read(|conn| {
            let sql = if group.is_some() {
                r#"
                SELECT btih, COALESCE(display_name, ''), COALESCE(magnet_link, ''), COALESCE(url, ''), COALESCE(data_size, 0), COALESCE(torrent_size, 0), COALESCE(seeders, 0), COALESCE(leechers, 0)
                FROM torrents
                WHERE obsolete = 0 AND embargo = 0 AND seeders >= ?1 AND group_name = ?2 AND data_size > 0
                ORDER BY seeders ASC, data_size DESC
                "#
            } else {
                r#"
                SELECT btih, COALESCE(display_name, ''), COALESCE(magnet_link, ''), COALESCE(url, ''), COALESCE(data_size, 0), COALESCE(torrent_size, 0), COALESCE(seeders, 0), COALESCE(leechers, 0)
                FROM torrents
                WHERE obsolete = 0 AND embargo = 0 AND seeders >= ?1 AND data_size > 0
                ORDER BY seeders ASC, data_size DESC
                "#
            };

            let mut stmt = conn.prepare(sql)?;
            let mut rows = if let Some(g) = group {
                stmt.query(params![min_seeders, g])?
            } else {
                stmt.query(params![min_seeders])?
            };

            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(Candidate {
                    btih: row.get(0)?,
                    display_name: row.get(1)?,
                    magnet_link: row.get(2)?,
                    url: row.get(3)?,
                    data_size: row.get(4)?,
                    torrent_size: row.get(5)?,
                    seeders: row.get(6)?,
                    leechers: row.get(7)?,
                });
            }
            Ok(out)
        })?;

        if priority == PriorityMode::Aa && !candidates.is_empty() {
            let total_size: f64 = candidates.iter().map(|c| c.data_size.max(0) as f64).sum();
            let avg_size = total_size / (candidates.len() as f64);
            let mut rng = JitterRng::seeded();
            let mut scored: Vec<(f64, Candidate)> = candidates
                .into_iter()
                .map(|c| {
                    let score = aa_priority_score(
                        c.seeders,
                        c.leechers,
                        c.data_size,
                        avg_size,
                        rng.next_f64_0_2(),
                    );
                    (score, c)
                })
                .collect();
            scored.sort_by(|a, b| a.0.total_cmp(&b.0));
            candidates = scored.into_iter().map(|(_, c)| c).collect();
        }

        let mut result = Vec::new();
        let mut total_bytes: i64 = 0;

        for c in candidates {
            if let Some(limit) = max_bytes
                && total_bytes.saturating_add(c.data_size) > limit
            {
                // Unlike legacy `break`, continue scanning smaller torrents that still fit the remaining budget.
                continue;
            }

            let torrent_url = if mirror_torrents {
                format!("/assets/torrents/{}.torrent", c.btih)
            } else {
                c.url
            };

            let (magnet_opt, url_opt) = match list_type {
                "magnet" => (Some(c.magnet_link), None),
                "torrent" => (None, Some(torrent_url)),
                "both" => (Some(c.magnet_link), Some(torrent_url)),
                _ => (Some(c.magnet_link), None),
            };

            total_bytes = total_bytes.saturating_add(c.data_size);
            result.push(GeneratedTorrentEntry {
                btih: c.btih,
                display_name: c.display_name,
                data_size: c.data_size,
                torrent_size: c.torrent_size,
                seeders: c.seeders,
                magnet_link: magnet_opt,
                torrent_url: url_opt,
            });
        }
        Ok(result)
    }

    /// Import all torrents (and daily stats) from a legacy SQLite DB into this store.
    pub fn import_from_legacy_sqlite(
        &self,
        legacy_path: &Path,
        source_label: &str,
    ) -> Result<UpsertReport> {
        let src =
            Connection::open_with_flags(legacy_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("opening legacy SQLite DB {}", legacy_path.display()))?;

        let mut stmt = src.prepare(
            r#"
            SELECT
                btih,
                COALESCE(url, ''),
                COALESCE(top_level_group_name, ''),
                COALESCE(group_name, ''),
                COALESCE(display_name, ''),
                COALESCE(added_to_torrents_list, ''),
                COALESCE(is_metadata, 0),
                COALESCE(magnet_link, ''),
                COALESCE(torrent_size, 0),
                COALESCE(num_files, 0),
                COALESCE(data_size, 0),
                COALESCE(aa_currently_seeding, 0),
                COALESCE(obsolete, 0),
                COALESCE(embargo, 0),
                COALESCE(seeders, 0),
                COALESCE(leechers, 0),
                COALESCE(completed, 0),
                COALESCE(stats_scraped_at, ''),
                COALESCE(partially_broken, 0)
            FROM torrents
            "#,
        )?;

        let mut imported = Vec::new();
        let rows = stmt.query_map([], |row| {
            let magnet_link: String = row.get(7)?;
            let trackers = extract_trackers_from_magnet(&magnet_link);
            Ok(Torrent {
                btih: row.get(0)?,
                url: row.get(1)?,
                top_level_group_name: row.get(2)?,
                group_name: row.get(3)?,
                display_name: row.get(4)?,
                added_to_torrents_list_at: row.get(5)?,
                is_metadata: row.get::<_, i64>(6)? != 0,
                magnet_link,
                torrent_size: row.get(8)?,
                num_files: row.get(9)?,
                data_size: row.get(10)?,
                aa_currently_seeding: row.get::<_, i64>(11)? != 0,
                obsolete: row.get::<_, i64>(12)? != 0,
                embargo: row.get::<_, i64>(13)? != 0,
                seeders: row.get(14)?,
                prev_seeders: None,
                leechers: row.get(15)?,
                completed: row.get(16)?,
                stats_scraped_at: row.get(17)?,
                partially_broken: row.get::<_, i64>(18)? != 0,
                source: source_label.to_string(),
                trackers,
            })
        })?;

        for r in rows {
            imported.push(r?);
        }

        let report = self.upsert_torrents(&imported)?;

        // Also copy daily_seeder_stats if present in the legacy DB.
        if let Ok(mut dstmt) = src.prepare(
            "SELECT SUBSTR(date, 1, 10), low_seeders_tb, medium_seeders_tb, high_seeders_tb FROM daily_seeder_stats",
        ) {
            let daily_rows: Vec<(String, f64, f64, f64)> = dstmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .filter_map(Result::ok)
                .collect();
            if !daily_rows.is_empty() {
                self.with_write(|conn| {
                    let tx = conn.transaction()?;
                    for (d, l, m, h) in daily_rows {
                        tx.execute(
                            "INSERT OR IGNORE INTO daily_seeder_stats (date, low_seeders_tb, medium_seeders_tb, high_seeders_tb) VALUES (?1, ?2, ?3, ?4)",
                            params![d, l, m, h],
                        )?;
                    }
                    tx.commit()?;
                    Ok(())
                })?;
            }
        }

        Ok(report)
    }

    /// Fetch persisted ETag / digest checkpoint for a structured feed discovery source.
    pub fn get_discovery_state(&self, source_key: &str) -> Result<Option<DiscoveryState>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT source_key, etag, digest, last_checked_at, last_ingested_at, last_count FROM discovery_state WHERE source_key = ?1",
            )?;
            let row = stmt
                .query_row(params![source_key], |r| {
                    Ok(DiscoveryState {
                        source_key: r.get(0)?,
                        etag: r.get(1)?,
                        digest: r.get(2)?,
                        last_checked_at: r.get(3)?,
                        last_ingested_at: r.get(4)?,
                        last_count: r.get(5)?,
                    })
                })
                .optional()?;
            Ok(row)
        })
    }

    /// Persist ETag / digest state after checking or ingesting a discovery source.
    pub fn upsert_discovery_state(
        &self,
        source_key: &str,
        etag: &str,
        digest: &str,
        ingested: bool,
        count: i64,
    ) -> Result<()> {
        let now = Timestamp::now().to_string();
        let ingested_at = if ingested { now.as_str() } else { "" };
        self.with_write(|conn| {
            conn.execute(
                r#"
                INSERT INTO discovery_state (source_key, etag, digest, last_checked_at, last_ingested_at, last_count)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(source_key) DO UPDATE SET
                    etag = CASE WHEN excluded.etag != '' THEN excluded.etag ELSE discovery_state.etag END,
                    digest = CASE WHEN excluded.digest != '' THEN excluded.digest ELSE discovery_state.digest END,
                    last_checked_at = excluded.last_checked_at,
                    last_ingested_at = CASE WHEN excluded.last_ingested_at != '' THEN excluded.last_ingested_at ELSE discovery_state.last_ingested_at END,
                    last_count = CASE WHEN excluded.last_ingested_at != '' THEN excluded.last_count ELSE discovery_state.last_count END
                "#,
                params![source_key, etag, digest, now, ingested_at, count],
            )?;
            Ok(())
        })
    }

    /// Fetch all persisted discovery checkpoints ordered by most recently checked first.
    pub fn fetch_discovery_states(&self) -> Result<Vec<DiscoveryState>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT source_key, etag, digest, last_checked_at, last_ingested_at, last_count FROM discovery_state ORDER BY last_checked_at DESC, source_key ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(DiscoveryState {
                    source_key: r.get(0)?,
                    etag: r.get(1)?,
                    digest: r.get(2)?,
                    last_checked_at: r.get(3)?,
                    last_ingested_at: r.get(4)?,
                    last_count: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Fetch active torrents ordered by descending seeders (so BEP 9 metadata fetching hits
    /// live, responsive peers first), optionally filtered by group name.
    pub fn fetch_metadata_candidates(
        &self,
        group_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let group = group_filter.map(str::trim).filter(|g| !g.is_empty());
        self.with_read(|conn| {
            let mut out = Vec::new();
            let mapper = |row: &Row<'_>| -> rusqlite::Result<(String, Vec<String>)> {
                let btih: String = row.get(0)?;
                let magnet: String = row.get(1)?;
                let trackers_json: String = row.get(2)?;
                let mut trackers: Vec<String> =
                    serde_json::from_str(&trackers_json).unwrap_or_default();
                if trackers.is_empty() {
                    trackers = extract_trackers_from_magnet(&magnet);
                }
                Ok((btih, trackers))
            };

            match (group, limit > 0) {
                (Some(g), true) => {
                    let mut stmt = conn.prepare(
                        "SELECT btih, magnet_link, trackers_json FROM torrents WHERE obsolete = 0 AND embargo = 0 AND group_name = ?1 ORDER BY seeders DESC, leechers DESC, btih ASC LIMIT ?2",
                    )?;
                    for r in stmt.query_map(params![g, limit as i64], mapper)? {
                        out.push(r?);
                    }
                }
                (Some(g), false) => {
                    let mut stmt = conn.prepare(
                        "SELECT btih, magnet_link, trackers_json FROM torrents WHERE obsolete = 0 AND embargo = 0 AND group_name = ?1 ORDER BY seeders DESC, leechers DESC, btih ASC",
                    )?;
                    for r in stmt.query_map(params![g], mapper)? {
                        out.push(r?);
                    }
                }
                (None, true) => {
                    let mut stmt = conn.prepare(
                        "SELECT btih, magnet_link, trackers_json FROM torrents WHERE obsolete = 0 AND embargo = 0 ORDER BY seeders DESC, leechers DESC, btih ASC LIMIT ?1",
                    )?;
                    for r in stmt.query_map(params![limit as i64], mapper)? {
                        out.push(r?);
                    }
                }
                (None, false) => {
                    let mut stmt = conn.prepare(
                        "SELECT btih, magnet_link, trackers_json FROM torrents WHERE obsolete = 0 AND embargo = 0 ORDER BY seeders DESC, leechers DESC, btih ASC",
                    )?;
                    for r in stmt.query_map([], mapper)? {
                        out.push(r?);
                    }
                }
            }
            Ok(out)
        })
    }
}

/// Persisted checkpoint for a structured feed discovery source (ETag / digest deduplication).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DiscoveryState {
    pub source_key: String,
    pub etag: String,
    pub digest: String,
    pub last_checked_at: String,
    pub last_ingested_at: String,
    pub last_count: i64,
}

/// Zero-dependency SplitMix64 PRNG seeded from `RandomState` for AA-weighted jitter.
struct JitterRng {
    state: u64,
}

impl JitterRng {
    fn seeded() -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};

        let mut h = RandomState::new().build_hasher();
        h.write_i128(Timestamp::now().as_nanosecond());
        Self { state: h.finish() }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Returns a uniform float in `[0.0, 2.0)`.
    fn next_f64_0_2(&mut self) -> f64 {
        let unit = (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
        unit * 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_torrent(btih: &str, name: &str, seeders: i64, size: i64) -> Torrent {
        Torrent {
            url: format!("https://example.org/{name}"),
            top_level_group_name: "external".into(),
            group_name: "libgen".into(),
            display_name: name.into(),
            added_to_torrents_list_at: "2024-08-01".into(),
            is_metadata: false,
            btih: btih.into(),
            magnet_link: format!(
                "magnet:?xt=urn:btih:{btih}&dn={name}&tr=udp://tracker.opentrackr.org:1337/announce"
            ),
            torrent_size: 4096,
            num_files: 10,
            data_size: size,
            aa_currently_seeding: true,
            obsolete: false,
            embargo: false,
            seeders,
            prev_seeders: None,
            leechers: 1,
            completed: 5,
            stats_scraped_at: String::new(),
            partially_broken: false,
            source: "test".into(),
            trackers: vec![],
        }
    }

    #[test]
    fn upsert_preserves_locally_scraped_stats() {
        let store = SqliteStore::open_in_memory().unwrap();
        let btih = "12c4dac26e6642fabb9b06a38a404ce302b60e5d";
        let initial = sample_torrent(btih, "a.torrent", 2, 1024);
        store.upsert_torrents(&[initial]).unwrap();

        // Simulate a local tracker scrape updating seeders to 19.
        store
            .record_scrape_results(&[(
                btih.to_string(),
                ScrapeResult {
                    seeders: 19,
                    leechers: 4,
                    completed: 99,
                },
            )])
            .unwrap();

        // Re-ingesting a stale JSON feed with seeders=1 must NOT overwrite our fresh scrape.
        let mut stale = sample_torrent(btih, "a_renamed.torrent", 1, 2048);
        stale.stats_scraped_at = "2023-01-01T00:00:00Z".into();
        store.upsert_torrents(&[stale]).unwrap();

        let loaded = store.fetch_torrent_by_btih(btih).unwrap().unwrap();
        assert_eq!(loaded.display_name, "a_renamed.torrent");
        assert_eq!(loaded.data_size, 2048);
        assert_eq!(loaded.seeders, 19);
        assert_eq!(loaded.leechers, 4);
        assert_eq!(loaded.completed, 99);
    }

    #[test]
    fn generator_packs_under_budget_prioritizing_low_seeders() {
        let store = SqliteStore::open_in_memory().unwrap();
        let tib = 1024_i64 * 1024 * 1024 * 1024;
        let t1 = sample_torrent(
            "1111111111111111111111111111111111111111",
            "huge.torrent",
            1,
            2 * tib,
        );
        let t2 = sample_torrent(
            "2222222222222222222222222222222222222222",
            "small_rare.torrent",
            1,
            tib / 2,
        );
        let t3 = sample_torrent(
            "3333333333333333333333333333333333333333",
            "small_med.torrent",
            5,
            tib / 4,
        );
        store.upsert_torrents(&[t1, t2, t3]).unwrap();

        // Budget of 1.0 TiB should skip the 2 TiB torrent and still pick both smaller ones (0.75 TiB total).
        let list = store
            .generate_torrent_list(Some(1.0), "magnet", None, false, false)
            .unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].display_name, "small_rare.torrent");
        assert_eq!(list[1].display_name, "small_med.torrent");
        assert_eq!(list[0].torrent_size, 4096);

        // Unlimited budget (`None`) includes all 3 active torrents ordered by seeders ASC, data_size DESC.
        let unlimited = store
            .generate_torrent_list(None, "both", None, false, false)
            .unwrap();
        assert_eq!(unlimited.len(), 3);
        assert_eq!(unlimited[0].display_name, "huge.torrent");
    }

    #[test]
    fn history_rollup_preserves_daily_averages() {
        let store = SqliteStore::open_in_memory().unwrap();
        let btih = "12c4dac26e6642fabb9b06a38a404ce302b60e5d";
        store
            .upsert_torrents(&[sample_torrent(btih, "a.torrent", 5, 1024)])
            .unwrap();

        store
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO torrent_updates (btih, seeders, leechers, completed, stats_scraped_at) VALUES (?1, 4, 1, 10, '2024-08-15T10:00:00Z')",
                    params![btih],
                )?;
                conn.execute(
                    "INSERT INTO torrent_updates (btih, seeders, leechers, completed, stats_scraped_at) VALUES (?1, 6, 1, 12, '2024-08-15T14:00:00Z')",
                    params![btih],
                )?;
                Ok(())
            })
            .unwrap();

        let deleted = store.rollup_and_prune_history(30).unwrap();
        assert_eq!(deleted, 2);

        let history = store.fetch_torrent_seeder_history(btih).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].date, "2024-08-15");
        assert!((history[0].seeders - 5.0).abs() < 1e-6);
    }

    #[test]
    fn scrape_tracks_prev_seeders_stuck_and_dropping_counts() {
        let store = SqliteStore::open_in_memory().unwrap();
        let btih_drop = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let btih_stuck = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let mut t_drop = sample_torrent(btih_drop, "drop.torrent", 2, 1024);
        t_drop.stats_scraped_at = "2026-12-15T00:00:00Z".into();
        let t_stuck = sample_torrent(btih_stuck, "stuck.torrent", 0, 1024);
        store.upsert_torrents(&[t_drop, t_stuck]).unwrap();

        // First live scrape on t_drop sees 0 seeders and 60 leechers; since stats_scraped_at was
        // already populated from the imported snapshot, prev_seeders becomes 2.
        // t_stuck had empty stats_scraped_at, so prev_seeders stays None.
        store
            .record_scrape_results(&[
                (
                    btih_drop.to_string(),
                    ScrapeResult {
                        seeders: 0,
                        leechers: 60,
                        completed: 12,
                    },
                ),
                (
                    btih_stuck.to_string(),
                    ScrapeResult {
                        seeders: 0,
                        leechers: 5,
                        completed: 1,
                    },
                ),
            ])
            .unwrap();

        let loaded_drop = store.fetch_torrent_by_btih(btih_drop).unwrap().unwrap();
        assert_eq!(loaded_drop.prev_seeders, Some(2));
        let view = TorrentView::from_torrent(&loaded_drop);
        assert_eq!(view.seeder_delta, Some(-2));
        assert_eq!(view.seeder_delta_label, "↓2");
        assert!(view.is_dropping);
        assert!(view.is_stuck);

        let loaded_stuck = store.fetch_torrent_by_btih(btih_stuck).unwrap().unwrap();
        assert_eq!(loaded_stuck.prev_seeders, None);

        let summary = store.fetch_catalog_summary().unwrap();
        assert_eq!(summary.zero_seeder_torrents, 2);
        assert_eq!(summary.stuck_torrents, 2);
        assert_eq!(summary.dropping_torrents, 1);

        // Next scrape holds at 0 -> delta returns to 0 and dropping_torrents clears.
        store
            .record_scrape_results(&[(
                btih_drop.to_string(),
                ScrapeResult {
                    seeders: 0,
                    leechers: 58,
                    completed: 12,
                },
            )])
            .unwrap();
        let summary2 = store.fetch_catalog_summary().unwrap();
        assert_eq!(summary2.dropping_torrents, 0);
        assert_eq!(summary2.stuck_torrents, 2);
    }

    #[test]
    fn aa_priority_mode_scores_and_packs_within_budget() {
        let low = aa_priority_score(1, 0, 100, 100.0, 0.0);
        let high = aa_priority_score(10, 5, 100, 100.0, 0.0);
        assert!(low < high);

        let store = SqliteStore::open_in_memory().unwrap();
        let tib = 1024_i64 * 1024 * 1024 * 1024;
        let t1 = sample_torrent(
            "1111111111111111111111111111111111111111",
            "rare.torrent",
            1,
            tib / 2,
        );
        let t2 = sample_torrent(
            "2222222222222222222222222222222222222222",
            "common.torrent",
            100,
            tib / 2,
        );
        store.upsert_torrents(&[t1, t2]).unwrap();

        let list = store
            .generate_torrent_list_with_priority(
                Some(0.6),
                "magnet",
                None,
                false,
                false,
                PriorityMode::Aa,
            )
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].display_name, "rare.torrent");
    }
}
