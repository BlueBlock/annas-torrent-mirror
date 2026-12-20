pub mod queries;

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use tracing::info;

const CURRENT_SCHEMA_VERSION: i32 = 4;

/// Thread-safe SQLite store with separated read/write connections, WAL mode,
/// automatic legacy v1->v2 schema migrations, and busy_timeout protection.
#[derive(Clone)]
pub struct SqliteStore {
    read_conn: Arc<Mutex<Connection>>,
    write_conn: Arc<Mutex<Connection>>,
}

impl SqliteStore {
    /// Open or create a SQLite database at `path` and run idempotent migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("creating parent directory for DB {}", parent.display())
            })?;
        }

        let write_conn = Connection::open(path)
            .with_context(|| format!("opening SQLite write connection at {}", path.display()))?;
        configure_connection(&write_conn, false)?;
        migrate(&write_conn)?;

        let read_flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let read_conn = Connection::open_with_flags(path, read_flags)
            .with_context(|| format!("opening SQLite read connection at {}", path.display()))?;
        configure_connection(&read_conn, true)?;

        Ok(Self {
            read_conn: Arc::new(Mutex::new(read_conn)),
            write_conn: Arc::new(Mutex::new(write_conn)),
        })
    }

    /// Create an isolated in-memory database (single shared connection) for fast unit tests.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("opening in-memory SQLite DB")?;
        configure_connection(&conn, false)?;
        migrate(&conn)?;
        let shared = Arc::new(Mutex::new(conn));
        Ok(Self {
            read_conn: Arc::clone(&shared),
            write_conn: shared,
        })
    }

    pub(crate) fn with_read<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let guard = self
            .read_conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite read mutex poisoned"))?;
        f(&guard)
    }

    pub(crate) fn with_write<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self
            .write_conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite write mutex poisoned"))?;
        f(&mut guard)
    }
}

fn configure_connection(conn: &Connection, read_only: bool) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    if !read_only {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
    } else {
        conn.pragma_update(None, "query_only", "ON")?;
    }
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version >= CURRENT_SCHEMA_VERSION {
        return Ok(());
    }

    info!(
        from_version = version,
        to_version = CURRENT_SCHEMA_VERSION,
        "running SQLite schema migration"
    );

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS torrents (
            btih TEXT PRIMARY KEY,
            url TEXT NOT NULL DEFAULT '',
            top_level_group_name TEXT NOT NULL DEFAULT '',
            group_name TEXT NOT NULL DEFAULT '',
            display_name TEXT NOT NULL DEFAULT '',
            added_to_torrents_list DATETIME,
            is_metadata INTEGER NOT NULL DEFAULT 0,
            magnet_link TEXT NOT NULL DEFAULT '',
            torrent_size INTEGER NOT NULL DEFAULT 0,
            num_files INTEGER NOT NULL DEFAULT 0,
            data_size INTEGER NOT NULL DEFAULT 0,
            aa_currently_seeding INTEGER NOT NULL DEFAULT 0,
            obsolete INTEGER NOT NULL DEFAULT 0,
            embargo INTEGER NOT NULL DEFAULT 0,
            seeders INTEGER NOT NULL DEFAULT 0,
            prev_seeders INTEGER,
            leechers INTEGER NOT NULL DEFAULT 0,
            completed INTEGER NOT NULL DEFAULT 0,
            stats_scraped_at DATETIME,
            partially_broken INTEGER NOT NULL DEFAULT 0,
            source TEXT NOT NULL DEFAULT '',
            trackers_json TEXT NOT NULL DEFAULT '[]',
            updated_at TEXT NOT NULL DEFAULT ''
        );

        CREATE TABLE IF NOT EXISTS torrent_updates (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            btih TEXT NOT NULL,
            seeders INTEGER NOT NULL,
            leechers INTEGER NOT NULL,
            completed INTEGER NOT NULL,
            stats_scraped_at DATETIME NOT NULL,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS daily_seeder_stats (
            date DATE PRIMARY KEY,
            low_seeders_tb FLOAT NOT NULL DEFAULT 0,
            medium_seeders_tb FLOAT NOT NULL DEFAULT 0,
            high_seeders_tb FLOAT NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS daily_torrent_history (
            btih TEXT NOT NULL,
            date DATE NOT NULL,
            avg_seeders FLOAT NOT NULL,
            sample_count INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (btih, date)
        );

        CREATE TABLE IF NOT EXISTS discovery_state (
            source_key TEXT PRIMARY KEY,
            etag TEXT NOT NULL DEFAULT '',
            digest TEXT NOT NULL DEFAULT '',
            last_checked_at TEXT NOT NULL DEFAULT '',
            last_ingested_at TEXT NOT NULL DEFAULT '',
            last_count INTEGER NOT NULL DEFAULT 0
        );
        "#,
    )?;

    // Idempotently add v2 columns when upgrading a legacy Go torrents.db in-place.
    let existing_cols = table_columns(conn, "torrents")?;
    for (col_name, col_def) in [
        ("source", "TEXT NOT NULL DEFAULT 'legacy'"),
        ("trackers_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("updated_at", "TEXT NOT NULL DEFAULT ''"),
        ("prev_seeders", "INTEGER"),
    ] {
        if !existing_cols.contains(col_name) {
            conn.execute(
                &format!("ALTER TABLE torrents ADD COLUMN {col_name} {col_def}"),
                [],
            )
            .with_context(|| format!("adding column {col_name} to torrents"))?;
        }
    }

    // Performance indexes for catalog browsing, list generation, and history queries.
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_torrents_group_seeders
            ON torrents (top_level_group_name, group_name, seeders ASC);
        CREATE INDEX IF NOT EXISTS idx_torrents_group_only
            ON torrents (group_name, seeders ASC);
        CREATE INDEX IF NOT EXISTS idx_torrents_generator
            ON torrents (obsolete, embargo, seeders ASC, data_size DESC);
        CREATE INDEX IF NOT EXISTS idx_updates_btih_scraped
            ON torrent_updates (btih, stats_scraped_at);
        CREATE INDEX IF NOT EXISTS idx_updates_scraped
            ON torrent_updates (stats_scraped_at);
        "#,
    )?;

    conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    Ok(())
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(cols)
}
