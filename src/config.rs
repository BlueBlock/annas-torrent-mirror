use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::models::PriorityMode;

/// Default public UDP fallback trackers used when a torrent carries no tracker URLs.
pub const DEFAULT_FALLBACK_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.tracker.cl:1337/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://open.stealth.si:80/announce",
    "udp://exodus.desync.com:6969/announce",
];

fn default_fallback_trackers() -> Vec<String> {
    DEFAULT_FALLBACK_TRACKERS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// CLI prioritization mode for `pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum PackPriority {
    /// Deterministic: lowest seeders first, breaking ties by largest payload.
    #[default]
    Seeders,
    /// Archived Anna's Archive formula with random jitter to spread volunteers across swarms.
    Aa,
}

impl From<PackPriority> for PriorityMode {
    fn from(value: PackPriority) -> Self {
        match value {
            PackPriority::Seeders => Self::Seeders,
            PackPriority::Aa => Self::Aa,
        }
    }
}

/// Self-hosted archival torrent catalog, multi-tracker health monitor, and seeding list generator.
#[derive(Debug, Parser)]
#[command(name = "annas-torrent-mirror", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub serve: ServeArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the web server and optional background feed/tracker workers (default if no subcommand is given)
    Serve(ServeArgs),
    /// Import torrents from local/remote JSON feeds, .torrent directories, or a legacy SQLite DB and exit
    Import(ImportArgs),
    /// Run a single multi-tracker scrape pass against the database and exit
    Scrape(ScrapeArgs),
    /// Export verified .torrent files for a seeding budget into a directory (e.g. BitTorrent watch folder)
    Pack(PackArgs),
    /// Materialize missing .torrent files directly from BitTorrent swarm peers via BEP 9 (metadata only)
    FetchMetadata(FetchMetadataArgs),
    /// Poll explicit structured discovery sources (Wayback CDX, GitHub, Internet Archive, federated peers)
    Discover(DiscoverArgs),
    /// Print summary statistics for the local SQLite database
    Status(StatusArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    /// Interface/IP to bind the HTTP server to
    #[arg(long, env = "ATM_HOST", default_value = "0.0.0.0")]
    pub host: String,

    /// Port to run the HTTP server on
    #[arg(short, long, env = "ATM_PORT", default_value_t = 8080)]
    pub port: u16,

    /// Directory to store torrents.db and mirrored torrent files
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,

    /// Download and locally host .torrent files from feed URLs
    #[arg(
        long = "torrents",
        env = "ATM_MIRROR_TORRENTS",
        default_value_t = false
    )]
    pub mirror_torrents: bool,

    /// JSON catalog feeds (local path, http/https URL, or `|`-separated failover mirrors). Repeatable or comma-separated.
    #[arg(long = "feed", env = "ATM_FEEDS", value_delimiter = ',')]
    pub feeds: Vec<String>,

    /// Local directories to scan for .torrent files (supports adding new torrents directly). Repeatable.
    #[arg(long = "torrent-dir", env = "ATM_TORRENT_DIRS", value_delimiter = ',')]
    pub torrent_dirs: Vec<PathBuf>,

    /// Default group name assigned to directly imported .torrent files
    #[arg(long, env = "ATM_DEFAULT_GROUP", default_value = "community")]
    pub default_group: String,

    /// Default top-level group name assigned to directly imported .torrent files
    #[arg(long, env = "ATM_DEFAULT_TOP_GROUP", default_value = "local_import")]
    pub default_top_group: String,

    /// Fallback tracker URLs used when a torrent has no trackers in its magnet link or metadata
    #[arg(
        long = "tracker",
        env = "ATM_TRACKERS",
        value_delimiter = ',',
        default_values_t = default_fallback_trackers()
    )]
    pub fallback_trackers: Vec<String>,

    /// Feed refresh interval in hours (0 disables periodic feed refresh)
    #[arg(long, env = "ATM_FEED_INTERVAL_HOURS", default_value_t = 24)]
    pub feed_interval_hours: u64,

    /// Tracker scrape interval in minutes (0 disables background scraping)
    #[arg(long, env = "ATM_SCRAPE_INTERVAL_MINS", default_value_t = 30)]
    pub scrape_interval_mins: u64,

    /// Maximum concurrent tracker scrape workers
    #[arg(long, env = "ATM_SCRAPE_CONCURRENCY", default_value_t = 8)]
    pub scrape_concurrency: usize,

    /// Raw per-scrape history retention in days before rolling up to daily averages
    #[arg(long, env = "ATM_HISTORY_RETENTION_DAYS", default_value_t = 30)]
    pub history_retention_days: i64,

    /// Opt-in: materialize missing .torrent files directly from swarm peers via BEP 9 (metadata only, zero payload)
    #[arg(
        long = "fetch-metadata",
        env = "ATM_FETCH_METADATA",
        default_value_t = false
    )]
    pub fetch_metadata: bool,

    /// Interval in minutes between background BEP 9 metadata materialization passes (0 = once on startup)
    #[arg(long, env = "ATM_METADATA_INTERVAL_MINS", default_value_t = 60)]
    pub metadata_interval_mins: u64,

    /// Maximum missing .torrent files attempted per BEP 9 metadata pass
    #[arg(long, env = "ATM_METADATA_BATCH", default_value_t = 50)]
    pub metadata_batch: usize,

    /// Maximum concurrent BEP 9 metadata workers
    #[arg(long, env = "ATM_METADATA_CONCURRENCY", default_value_t = 4)]
    pub metadata_concurrency: usize,

    /// Disable BEP 5 DHT peer discovery fallback during metadata fetching
    #[arg(long = "no-dht", env = "ATM_NO_DHT", default_value_t = false)]
    pub no_dht: bool,

    /// BEP 5 DHT bootstrap nodes (`host:port`) used when trackers return too few peers. Repeatable or comma-separated.
    #[arg(
        long = "dht-bootstrap",
        env = "ATM_DHT_BOOTSTRAP",
        value_delimiter = ',',
        default_values_t = vec![
            "router.bittorrent.com:6881".to_string(),
            "dht.transmissionbt.com:6881".to_string(),
            "router.utorrent.com:6881".to_string(),
        ]
    )]
    pub dht_bootstrap: Vec<String>,

    /// Explicit structured discovery sources (`wayback:<url>`, `github:<owner>/<repo>[@path]`, `ia:<id>`, `peer:<url>`). Repeatable or comma-separated.
    #[arg(
        long = "discover-source",
        env = "ATM_DISCOVER_SOURCES",
        value_delimiter = ','
    )]
    pub discover_sources: Vec<String>,

    /// Interval in hours between background structured discovery passes (0 = once on startup)
    #[arg(long, env = "ATM_DISCOVER_INTERVAL_HOURS", default_value_t = 12)]
    pub discover_interval_hours: u64,
}

#[derive(Debug, Clone, Args)]
pub struct ImportArgs {
    /// Directory containing torrents.db
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,

    /// JSON catalog feeds (local path, http/https URL, or `|`-separated failover mirrors)
    #[arg(long = "json", value_delimiter = ',')]
    pub json_feeds: Vec<String>,

    /// Directories containing .torrent files to ingest
    #[arg(long = "torrent-dir", value_delimiter = ',')]
    pub torrent_dirs: Vec<PathBuf>,

    /// Legacy SQLite torrents.db file to merge into this database
    #[arg(long = "sqlite")]
    pub legacy_sqlite: Option<PathBuf>,

    /// Download .torrent files referenced by imported JSON feeds
    #[arg(long = "mirror-torrents", default_value_t = false)]
    pub mirror_torrents: bool,

    /// Default group name for imported .torrent files
    #[arg(long, default_value = "community")]
    pub group: String,

    /// Default top-level group name for imported .torrent files
    #[arg(long, default_value = "local_import")]
    pub top_group: String,

    /// Source tag recorded on imported rows
    #[arg(long)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ScrapeArgs {
    /// Directory containing torrents.db
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,

    /// Fallback tracker URLs
    #[arg(
        long = "tracker",
        env = "ATM_TRACKERS",
        value_delimiter = ',',
        default_values_t = default_fallback_trackers()
    )]
    pub fallback_trackers: Vec<String>,

    /// Maximum concurrent tracker scrape workers
    #[arg(long, default_value_t = 8)]
    pub concurrency: usize,

    /// Limit number of torrents scraped in this run (0 = all)
    #[arg(long, default_value_t = 0)]
    pub limit: usize,
}

#[derive(Debug, Clone, Args)]
pub struct PackArgs {
    /// Directory containing torrents.db and optional assets/torrents mirror
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,

    /// Destination directory for exported .torrent files (e.g. qBittorrent watch folder)
    #[arg(short, long = "out", default_value = "torrents")]
    pub out: PathBuf,

    /// Target content budget in TiB (fractional allowed, e.g. 0.05 for ~50 GB; omit for no limit)
    #[arg(long = "max-tb")]
    pub max_tb: Option<f64>,

    /// Optional torrent group filter (e.g. libgen_rs_fic)
    #[arg(long)]
    pub group: Option<String>,

    /// Include 0-seeder torrents in the seeding pack
    #[arg(long, default_value_t = false)]
    pub include_zero_seeders: bool,

    /// Seeding-list prioritization strategy (`seeders` or `aa` weighted with jitter)
    #[arg(long, value_enum, default_value_t = PackPriority::Seeders)]
    pub priority: PackPriority,

    /// Only copy locally mirrored .torrent files; never download from remote catalog URLs
    #[arg(long, default_value_t = false)]
    pub local_only: bool,

    /// Also write all selected magnet links (one per line) to this file
    #[arg(long)]
    pub write_magnets: Option<PathBuf>,

    /// Maximum concurrent downloads when fetching unmirrored .torrent files
    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,

    /// Print the selected torrents and total size without writing any files
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Args)]
pub struct FetchMetadataArgs {
    /// Directory containing torrents.db and assets/torrents
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,

    /// Fallback tracker URLs used when a torrent has no trackers
    #[arg(
        long = "tracker",
        env = "ATM_TRACKERS",
        value_delimiter = ',',
        default_values_t = default_fallback_trackers()
    )]
    pub fallback_trackers: Vec<String>,

    /// Optional torrent group filter (e.g. libgen_rs_fic)
    #[arg(long)]
    pub group: Option<String>,

    /// Maximum missing .torrent files to attempt in this run (0 = all)
    #[arg(long, default_value_t = 50)]
    pub limit: usize,

    /// Maximum concurrent BEP 9 metadata workers
    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,

    /// Disable BEP 5 DHT peer discovery fallback
    #[arg(long = "no-dht", env = "ATM_NO_DHT", default_value_t = false)]
    pub no_dht: bool,

    /// BEP 5 DHT bootstrap nodes (`host:port`). Repeatable or comma-separated.
    #[arg(
        long = "dht-bootstrap",
        env = "ATM_DHT_BOOTSTRAP",
        value_delimiter = ',',
        default_values_t = vec![
            "router.bittorrent.com:6881".to_string(),
            "dht.transmissionbt.com:6881".to_string(),
            "router.utorrent.com:6881".to_string(),
        ]
    )]
    pub dht_bootstrap: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct DiscoverArgs {
    /// Directory containing torrents.db
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,

    /// Explicit discovery sources (`wayback:<url>`, `github:<owner>/<repo>[@path]`, `ia:<id>`, `peer:<url>`). Repeatable or comma-separated.
    #[arg(long = "source", env = "ATM_DISCOVER_SOURCES", value_delimiter = ',')]
    pub sources: Vec<String>,

    /// Default group name assigned to discovered standalone .torrent files
    #[arg(long, default_value = "discovered")]
    pub group: String,

    /// Default top-level group name assigned to discovered standalone .torrent files
    #[arg(long, default_value = "community_discovered")]
    pub top_group: String,

    /// Save discovered standalone .torrent files into assets/torrents
    #[arg(long = "mirror-torrents", default_value_t = true)]
    pub mirror_torrents: bool,

    /// Check sources and report updates without modifying SQLite or disk
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Directory containing torrents.db
    #[arg(short, long = "directory", env = "ATM_DIRECTORY", default_value = ".")]
    pub directory: PathBuf,
}

impl ServeArgs {
    pub fn db_path(&self) -> PathBuf {
        self.directory.join("torrents.db")
    }

    pub fn torrents_mirror_dir(&self) -> PathBuf {
        self.directory.join("assets").join("torrents")
    }
}
