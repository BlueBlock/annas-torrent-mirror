# AnnasTorrentMirror — Architecture Map

Clean-room Rust rewrite of `AnnasTorrentMirror` (originally inspired by `teamcoltra/AnnasTorrentMirror`). Self-hosted archival torrent catalog, multi-tracker health monitor, and seeding list generator. Zero external CDNs, zero telemetry, single binary with embedded assets and bundled SQLite.

## Repository Layout

- `src/main.rs` — CLI entrypoint (`serve`, `import`, `scrape`, `pack`, `fetch-metadata`, `discover`, `status`), `tracing` setup, background workers, graceful shutdown.
- `src/config.rs` — `clap` CLI & `ATM_*` environment configuration structs.
- `src/models.rs` — Canonical domain models (`Torrent`, `TorrentView`, `GroupData`, `CatalogSummary`, `DailySeederStat`), BTIH validation (`normalize_btih`), safe `.torrent` filename sanitization (`sanitize_torrent_filename`), magnet tracker extraction, and legacy/RFC3339 timestamp parsing.
- `src/pack.rs` — `pack` CLI seeding-pack exporter that materializes SHA-1-verified `.torrent` files (and optional magnet lists) into a BitTorrent client watch folder.
- `src/db/mod.rs` — `SqliteStore` wrapping separated read/write `rusqlite` connections (WAL mode, 5s `busy_timeout`, automatic idempotent v1→v3 schema migrations including `discovery_state`).
- `src/db/queries.rs` — Batched stats-preserving upserts (`ON CONFLICT(btih) DO UPDATE`), scrape result recording, daily TB aggregation, history rollup/pruning (`daily_torrent_history`), discovery state checkpoints, metadata candidate queries, deterministic catalog queries, seeding list packing, and legacy SQLite DB import.
- `src/discover/mod.rs` — Opt-in structured feed discovery worker supporting Wayback Machine CDX snapshots, GitHub Releases / raw manifests, Internet Archive item metadata, and federated `/json` peers with ETag/digest deduplication.
- `src/metadata/` — Pure-Rust BEP 15/HTTP peer discovery (`peers.rs`), bounded iterative BEP 5 DHT `get_peers` fallback (`dht.rs`), BEP 10/BEP 9 `ut_metadata` metadata-only fetcher (`bep9.rs`), and SHA-1-verified atomic `.torrent` materializer (`mod.rs`).
- `src/ingest/bencode.rs` — Bounds-checked, stack-limited pure-Rust bencode parser & BEP 3 SHA-1 `btih` infohash calculator for `.torrent` files.
- `src/ingest/json_feed.rs` — Forgiving `torrents.json` & Many Copies `archive-directory.json.gz` parser (plain JSON or bounded gzip, raw array or `{ "torrents": [...] }`).
- `src/ingest/mod.rs` — Multi-source orchestrator for local/HTTP JSON feeds (including `|`-separated mirror failover), recursive `.torrent` directories, and SHA-1-verified atomic `.torrent` mirroring.
- `src/scraper/udp.rs` — Pure-Rust async BEP 15 UDP tracker connect + batched multi-infohash scrape.
- `src/scraper/http.rs` — Async BEP 48 HTTP/HTTPS tracker scrape (`/announce` → `/scrape`) + bencode response parser.
- `src/scraper/mod.rs` — Concurrent multi-tracker coordinator merging max swarm counts across responding trackers.
- `src/web/mod.rs` — Axum 0.8 router + `rust-embed` offline assets (`assets/`).
- `src/web/handlers.rs` — HTTP handlers for `/`, `/full/{group}`, `/stats/{btih}`, `/seeder-stats`, `/json`, `/api/stats`, `/healthz`, `/generate-torrent-list`, `/dyn/generate_torrents`, and validated `/assets/torrents/{btih}.torrent`.
- `src/web/export.rs` — Properly escaped XML, TXT, `<script>`-safe JSON serializers, and pure-Rust stored ZIP bundle builder.
- `templates/` — Compile-time checked Askama HTML templates (`base.html`, `index.html`, `full_list.html`, `stats.html`).
- `assets/` — Embedded offline assets (`favicon.ico`, `css/style.css`, `js/ui.js`, vendored `js/chart.umd.js`).
- `tests/` — End-to-end HTTP, ingestion, BEP 9/DHT, observability, and legacy DB migration integration tests.
- `fuzz/` — Standalone `cargo-fuzz` (`libfuzzer-sys`) targets for bencode, `torrents.json`, and tracker/DHT packet parsers.

## Engineering Invariants

- **Offline & Zero Telemetry:** Never add third-party CDN links (Chart.js and CSS are embedded via `rust-embed`) or unconfigured outbound phone-home requests.
- **Strict BTIH Hygiene:** Every infohash entering storage or mirrored `.torrent` paths must pass `normalize_btih` (40 lowercase hex chars) to prevent path traversal and malformed tracker requests.
- **Stats Preservation:** Re-ingesting a `torrents.json` feed must never overwrite locally scraped seeder/leecher/completed counts once `stats_scraped_at` is populated.
- **Verify Before Pushing:** Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --all-targets`.
