#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use annas_torrent_mirror::config::{
    Cli, Command, DiscoverArgs, FetchMetadataArgs, ImportArgs, PackArgs, ScrapeArgs, ServeArgs,
    StatusArgs,
};
use annas_torrent_mirror::db::SqliteStore;
use annas_torrent_mirror::discover::{DiscoverOptions, run_discovery_pass};
use annas_torrent_mirror::ingest::{build_http_client, ingest_json_feed, ingest_torrent_directory};
use annas_torrent_mirror::metadata::{MetadataFetchOptions, fetch_missing_metadata};
use annas_torrent_mirror::models::format_data_size;
use annas_torrent_mirror::pack::{PackOptions, pack_seeding_torrents};
use annas_torrent_mirror::scraper::run_scrape_pass;
use annas_torrent_mirror::web::{AppState, build_router};

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    let cli = Cli::parse();
    match cli.command {
        Some(Command::Serve(args)) => run_serve(args).await,
        None => run_serve(cli.serve).await,
        Some(Command::Import(args)) => run_import(args).await,
        Some(Command::Scrape(args)) => run_scrape_once(args).await,
        Some(Command::Pack(args)) => run_pack(args).await,
        Some(Command::FetchMetadata(args)) => run_fetch_metadata(args).await,
        Some(Command::Discover(args)) => run_discover(args).await,
        Some(Command::Status(args)) => run_status(args),
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("annas_torrent_mirror=info,tower_http=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

async fn run_serve(args: ServeArgs) -> Result<()> {
    let db_path = args.db_path();
    let torrents_dir = args.torrents_mirror_dir();
    let serve_local_torrents = args.mirror_torrents || args.fetch_metadata;
    if serve_local_torrents {
        tokio::fs::create_dir_all(&torrents_dir).await?;
    }

    let store = SqliteStore::open(&db_path)?;
    let client = build_http_client()?;

    // Ensure today's daily seeder snapshot exists if the catalog already has data.
    {
        let s = store.clone();
        let _ = tokio::task::spawn_blocking(move || s.refresh_daily_seeder_stats()).await;
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Background worker 1: Periodic JSON feed + local .torrent directory ingestion.
    if !args.feeds.is_empty() || !args.torrent_dirs.is_empty() {
        let worker_args = args.clone();
        let worker_store = store.clone();
        let worker_client = client.clone();
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                run_configured_ingest(&worker_client, &worker_store, &worker_args).await;
                if worker_args.feed_interval_hours == 0 {
                    break;
                }
                let sleep_dur = Duration::from_secs(worker_args.feed_interval_hours * 3600);
                tokio::select! {
                    _ = tokio::time::sleep(sleep_dur) => {}
                    _ = rx.changed() => break,
                }
            }
        });
    }

    // Background worker 2: Periodic multi-tracker scraping.
    if args.scrape_interval_mins > 0 {
        let worker_store = store.clone();
        let worker_client = client.clone();
        let trackers = args.fallback_trackers.clone();
        let concurrency = args.scrape_concurrency;
        let interval = Duration::from_secs(args.scrape_interval_mins * 60);
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = rx.changed() => break,
                }
                if let Err(e) =
                    run_scrape_pass(&worker_client, &worker_store, &trackers, concurrency, 0).await
                {
                    error!(error = %e, "background tracker scrape failed");
                }
            }
        });
    }

    // Background worker 3: Daily seeder stats + history rollup/pruning.
    {
        let worker_store = store.clone();
        let retention_days = args.history_retention_days;
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let interval = Duration::from_secs(24 * 3600);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = rx.changed() => break,
                }
                let s = worker_store.clone();
                match tokio::task::spawn_blocking(move || -> Result<usize> {
                    s.refresh_daily_seeder_stats()?;
                    s.rollup_and_prune_history(retention_days)
                })
                .await
                {
                    Ok(Ok(pruned)) => {
                        info!(
                            pruned_rows = pruned,
                            "daily stats refresh & history rollup complete"
                        );
                    }
                    Ok(Err(e)) => error!(error = %e, "daily stats/rollup failed"),
                    Err(e) => error!(error = %e, "daily stats task panicked"),
                }
            }
        });
    }

    // Background worker 4: Periodic structured feed discovery (strictly opt-in via ATM_DISCOVER_SOURCES).
    if !args.discover_sources.is_empty() {
        let worker_store = store.clone();
        let worker_client = client.clone();
        let sources = args.discover_sources.clone();
        let interval_hours = args.discover_interval_hours;
        let opts = DiscoverOptions {
            default_top_group: args.default_top_group.clone(),
            default_group: args.default_group.clone(),
            dry_run: false,
            mirror_torrents_dir: serve_local_torrents.then(|| torrents_dir.clone()),
            ..DiscoverOptions::default()
        };
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                match run_discovery_pass(&worker_client, &worker_store, &sources, &opts).await {
                    Ok(summary) => info!(?summary, "structured discovery pass complete"),
                    Err(e) => error!(error = %e, "structured discovery pass failed"),
                }
                if interval_hours == 0 {
                    break;
                }
                let sleep_dur = Duration::from_secs(interval_hours * 3600);
                tokio::select! {
                    _ = tokio::time::sleep(sleep_dur) => {}
                    _ = rx.changed() => break,
                }
            }
        });
    }

    // Background worker 5: Periodic BEP 9 metadata materializer (strictly opt-in via ATM_FETCH_METADATA).
    if args.fetch_metadata {
        let worker_store = store.clone();
        let worker_client = client.clone();
        let worker_dir = torrents_dir.clone();
        let interval_mins = args.metadata_interval_mins;
        let opts = MetadataFetchOptions {
            limit: args.metadata_batch,
            concurrency: args.metadata_concurrency,
            group: None,
            fallback_trackers: args.fallback_trackers.clone(),
            dht_enabled: !args.no_dht,
            dht_bootstrap: args.dht_bootstrap.clone(),
        };
        let mut rx = shutdown_rx.clone();
        tokio::spawn(async move {
            // Allow initial feed ingest a short head start before pulling missing metadata.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                _ = rx.changed() => return,
            }
            loop {
                match fetch_missing_metadata(&worker_store, &worker_client, &worker_dir, &opts)
                    .await
                {
                    Ok(summary) => info!(?summary, "BEP 9 metadata pass complete"),
                    Err(e) => error!(error = %e, "BEP 9 metadata pass failed"),
                }
                if interval_mins == 0 {
                    break;
                }
                let sleep_dur = Duration::from_secs(interval_mins * 60);
                tokio::select! {
                    _ = tokio::time::sleep(sleep_dur) => {}
                    _ = rx.changed() => break,
                }
            }
        });
    }

    let state = Arc::new(AppState {
        store,
        mirror_torrents: serve_local_torrents,
        torrents_dir,
    });

    let app = build_router(state);
    let addr: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .with_context(|| format!("invalid bind address {}:{}", args.host, args.port))?;

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding HTTP listener on {addr}"))?;

    info!(address = %addr, db = %db_path.display(), "AnnasTorrentMirror listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_tx))
        .await
        .context("HTTP server error")?;

    info!("shutdown complete");
    Ok(())
}

async fn run_configured_ingest(client: &reqwest::Client, store: &SqliteStore, args: &ServeArgs) {
    let upstream_mirror_dir = args.mirror_torrents.then(|| args.torrents_mirror_dir());
    let local_mirror_dir =
        (args.mirror_torrents || args.fetch_metadata).then(|| args.torrents_mirror_dir());
    for feed in &args.feeds {
        match ingest_json_feed(client, store, feed, None, upstream_mirror_dir.as_deref()).await {
            Ok(summary) => info!(feed = %feed, ?summary, "ingested JSON feed"),
            Err(e) => warn!(feed = %feed, error = %e, "failed ingesting JSON feed"),
        }
    }
    for dir in &args.torrent_dirs {
        match ingest_torrent_directory(
            store,
            dir,
            &args.default_top_group,
            &args.default_group,
            None,
            local_mirror_dir.as_deref(),
        )
        .await
        {
            Ok(summary) => {
                info!(dir = %dir.display(), ?summary, "ingested local .torrent directory")
            }
            Err(e) => {
                warn!(dir = %dir.display(), error = %e, "failed ingesting .torrent directory")
            }
        }
    }
    let s = store.clone();
    let _ = tokio::task::spawn_blocking(move || s.refresh_daily_seeder_stats()).await;
}

async fn run_import(args: ImportArgs) -> Result<()> {
    let db_path = args.directory.join("torrents.db");
    let store = SqliteStore::open(&db_path)?;
    let client = build_http_client()?;
    let mirror_dir = args
        .mirror_torrents
        .then(|| args.directory.join("assets").join("torrents"));

    if let Some(legacy_path) = &args.legacy_sqlite {
        let source = args
            .source
            .clone()
            .unwrap_or_else(|| format!("sqlite:{}", legacy_path.display()));
        let s = store.clone();
        let p = legacy_path.clone();
        let report =
            tokio::task::spawn_blocking(move || s.import_from_legacy_sqlite(&p, &source)).await??;
        info!(
            path = %legacy_path.display(),
            processed = report.processed,
            skipped_invalid = report.skipped_invalid_btih,
            "imported legacy SQLite DB"
        );
    }

    for feed in &args.json_feeds {
        let summary = ingest_json_feed(
            &client,
            &store,
            feed,
            args.source.as_deref(),
            mirror_dir.as_deref(),
        )
        .await?;
        info!(feed = %feed, ?summary, "imported JSON feed");
    }

    for dir in &args.torrent_dirs {
        let summary = ingest_torrent_directory(
            &store,
            dir,
            &args.top_group,
            &args.group,
            args.source.as_deref(),
            mirror_dir.as_deref(),
        )
        .await?;
        info!(dir = %dir.display(), ?summary, "imported .torrent directory");
    }

    let daily = {
        let s = store.clone();
        tokio::task::spawn_blocking(move || s.refresh_daily_seeder_stats()).await??
    };
    info!(?daily, "refreshed daily seeder statistics");
    Ok(())
}

async fn run_scrape_once(args: ScrapeArgs) -> Result<()> {
    let db_path = args.directory.join("torrents.db");
    let store = SqliteStore::open(&db_path)?;
    let client = build_http_client()?;
    let summary = run_scrape_pass(
        &client,
        &store,
        &args.fallback_trackers,
        args.concurrency,
        args.limit,
    )
    .await?;
    println!(
        "Scrape complete: targets={}, trackers_queried={}, trackers_failed={}, torrents_updated={}",
        summary.targets,
        summary.trackers_queried,
        summary.trackers_failed,
        summary.torrents_updated
    );
    Ok(())
}

async fn run_pack(args: PackArgs) -> Result<()> {
    let db_path = args.directory.join("torrents.db");
    let mirror_dir = args.directory.join("assets").join("torrents");
    let store = SqliteStore::open(&db_path)?;
    let client = build_http_client()?;

    let opts = PackOptions {
        out_dir: args.out.clone(),
        mirror_dir,
        max_tb: args.max_tb,
        group: args.group,
        include_zero_seeders: args.include_zero_seeders,
        priority: args.priority.into(),
        local_only: args.local_only,
        write_magnets: args.write_magnets.clone(),
        concurrency: args.concurrency,
        dry_run: args.dry_run,
    };

    let summary = pack_seeding_torrents(&client, &store, &opts).await?;
    if args.dry_run {
        println!(
            "Dry run complete: {} torrents selected ({} total data).",
            summary.selected,
            format_data_size(summary.total_data_bytes)
        );
    } else {
        println!(
            "Pack complete -> {}: selected={}, total_data={}, local={}, downloaded={}, skipped={}, missing_or_failed={}",
            args.out.display(),
            summary.selected,
            format_data_size(summary.total_data_bytes),
            summary.copied_local,
            summary.downloaded,
            summary.skipped_existing,
            summary.missing_or_failed
        );
        if summary.magnets_written > 0
            && let Some(p) = &args.write_magnets
        {
            println!(
                "Wrote {} magnet links to {}",
                summary.magnets_written,
                p.display()
            );
        }
        if summary.copied_local + summary.downloaded > 0 {
            println!(
                "Import the .torrent files in {} into your BitTorrent client (e.g. qBittorrent watch folder) to start seeding.",
                args.out.display()
            );
        }
    }
    Ok(())
}

async fn run_fetch_metadata(args: FetchMetadataArgs) -> Result<()> {
    let db_path = args.directory.join("torrents.db");
    let store = SqliteStore::open(&db_path)?;
    let client = build_http_client()?;
    let torrents_dir = args.directory.join("assets").join("torrents");
    let opts = MetadataFetchOptions {
        limit: args.limit,
        concurrency: args.concurrency,
        group: args.group,
        fallback_trackers: args.fallback_trackers,
        dht_enabled: !args.no_dht,
        dht_bootstrap: args.dht_bootstrap,
    };
    let summary = fetch_missing_metadata(&store, &client, &torrents_dir, &opts).await?;
    println!(
        "BEP 9 metadata pass complete -> {}: candidates={}, fetched={}, failed={}, skipped_existing={}",
        torrents_dir.display(),
        summary.candidates,
        summary.fetched,
        summary.failed,
        summary.skipped_existing
    );
    Ok(())
}

async fn run_discover(args: DiscoverArgs) -> Result<()> {
    if args.sources.is_empty() {
        anyhow::bail!(
            "no discovery sources provided; pass --source <spec> or set ATM_DISCOVER_SOURCES"
        );
    }
    let db_path = args.directory.join("torrents.db");
    let store = SqliteStore::open(&db_path)?;
    let client = build_http_client()?;
    let opts = DiscoverOptions {
        default_top_group: args.top_group,
        default_group: args.group,
        dry_run: args.dry_run,
        mirror_torrents_dir: args
            .mirror_torrents
            .then(|| args.directory.join("assets").join("torrents")),
        ..DiscoverOptions::default()
    };
    let summary = run_discovery_pass(&client, &store, &args.sources, &opts).await?;
    println!(
        "Discovery pass complete: checked={}, updated={}, unchanged={}, failed={}, torrents_upserted={}, torrent_files_mirrored={}",
        summary.sources_checked,
        summary.sources_updated,
        summary.sources_unchanged,
        summary.sources_failed,
        summary.torrents_upserted,
        summary.torrent_files_mirrored
    );
    Ok(())
}

fn run_status(args: StatusArgs) -> Result<()> {
    let db_path = args.directory.join("torrents.db");
    let store = SqliteStore::open(&db_path)?;
    let summary = store.fetch_catalog_summary()?;
    println!("Database:         {}", db_path.display());
    println!("Total torrents:   {}", summary.total_torrents);
    println!("Active torrents:  {}", summary.active_torrents);
    println!(
        "Active data size: {}",
        format_data_size(summary.total_data_bytes)
    );
    println!("Low seeders (<4): {}", summary.low_seeder_torrents);
    println!("Zero seeders:     {}", summary.zero_seeder_torrents);
    println!("Stuck (0s, >0l):  {}", summary.stuck_torrents);
    println!("Dropping seeders: {}", summary.dropping_torrents);
    println!("Groups:           {}", summary.group_count);
    println!(
        "Last scraped at:  {}",
        summary.last_scraped_at.as_deref().unwrap_or("never")
    );
    Ok(())
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutdown signal received");
    let _ = shutdown_tx.send(true);
}
