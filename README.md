# AnnasTorrentMirror (Rust Edition)

A self-hosted, single-binary archival torrent catalog, multi-tracker health monitor, and seeding-list generator written in Rust.

Originally inspired by [teamcoltra/AnnasTorrentMirror](https://github.com/teamcoltra/AnnasTorrentMirror), this maintained fork is a clean-room Rust rewrite designed to keep working cleanly without relying on a single central upstream website:

> **Maintenance Mode & Looking to Donate Spare Disk Space?**
> This project is in **low-effort maintenance mode** (dependency/security updates and critical fixes) while focusing on what it does best: live multi-tracker swarm health monitoring, pure-Rust `.torrent` metadata archival (BEP 9 / DHT), and whole-torrent watch-folder seeding for NAS/seedbox operators.
>
> If you simply want to donate spare disk space to help preserve the archive — especially if you have 25–250 GB free and want coordinated coverage across large 100–300+ GB torrents via partial piece-ranges — check out **[Many Copies Swarm](https://swarm.manycopies.org/)** (MIT-licensed, independently runnable). `AnnasTorrentMirror` natively ingests Many Copies' daily `archive-directory.json.gz` so you can also monitor live tracker health across that catalog.
>
> **BitTorrent Privacy Note:** Joining BitTorrent swarms exposes your IP address to other peers (and Tor Browser does not route external BitTorrent clients). Route torrent traffic through a VPN or seedbox if you need IP privacy.

- **Multi-source ingestion with mirror failover:** Import archived `torrents.json` snapshots or Many Copies `archive-directory.json.gz` directories (plain JSON or `.json.gz`, local files, community mirror URLs, or `|`-separated failover mirror lists), drop in new `.torrent` files directly (parsed with pure-Rust bencode + SHA-1 `btih` hashing), or migrate/import legacy `torrents.db` SQLite databases automatically on startup.
- **Concurrent multi-tracker scraping:** Pure-Rust async BEP 15 UDP and BEP 48 HTTP/HTTPS tracker scraping using each torrent's magnet/embedded trackers plus configurable fallbacks.
- **Stats-preserving catalog updates:** Re-importing feeds never wipes out your locally scraped seeder/leecher counts.
- **Compact SQLite storage:** Bundled SQLite (no external C/GCC toolchain required), WAL mode, indexed queries, and automatic daily history rollups so long-running instances stay fast.
- **100% offline web UI:** Embedded CSS and vendored Chart.js (`rust-embed`) — zero third-party CDNs, zero telemetry.
- **Backward-compatible HTTP API & seeding packs:** Preserves `/`, `/full/{group}`, `/stats/{btih}`, `/seeder-stats`, `/json`, and `/generate-torrent-list` (JSON, XML, TXT, and one-click `.zip` bundles when `--torrents` mirroring is enabled), plus adds `GET /dyn/generate_torrents` (drop-in compatible with companion downloaders such as `cparthiv/annas-torrents`), `/api/stats`, `/healthz`, catalog search (`/?q=...`), and a `pack` CLI subcommand for BitTorrent watch folders.

## Quick Start

### Build from Source

Requires Rust 1.89+ (`cargo`):

```bash
cargo build --release
```

The resulting binary is at `target/release/annas-torrent-mirror` (`.exe` on Windows) with SQLite and all web assets embedded.

### Import Catalog Data

Import from an archived `torrents.json` file, a remote community mirror URL, a directory of new `.torrent` files, or a legacy Go `torrents.db`:

```bash
# Import a local torrents.json or gzipped Many Copies archive-directory.json.gz snapshot
./annas-torrent-mirror import --directory ./data --json ./torrents.json
./annas-torrent-mirror import --directory ./data --json https://swarm.manycopies.org/release/archive-directory.json.gz

# Import new .torrent files directly from a folder
./annas-torrent-mirror import --directory ./data --torrent-dir ./new-torrents --group community

# Merge a legacy torrents.db snapshot
./annas-torrent-mirror import --directory ./data --sqlite ./legacy-torrents.db
```

> **Automatic migration:** Pointing `serve` directly at a directory containing an existing legacy `torrents.db` automatically upgrades the schema in place (preserving all existing torrents, scrape history, and daily stats).

### Run the Web Server

```bash
./annas-torrent-mirror serve \
  --directory ./data \
  --port 8080 \
  --feed ./torrents.json \
  --torrent-dir ./new-torrents \
  --scrape-interval-mins 30
```

Open `http://localhost:8080`.

### One-Off Commands

```bash
# Run a single multi-tracker scrape pass and exit
./annas-torrent-mirror scrape --directory ./data --limit 200

# Materialize missing .torrent files directly from BitTorrent swarm peers via BEP 9 (metadata only, zero payload)
./annas-torrent-mirror fetch-metadata --directory ./data --limit 50 --concurrency 4

# Poll explicit structured discovery sources (Wayback CDX, GitHub Releases/raw, Internet Archive, federated peers / Many Copies)
./annas-torrent-mirror discover --directory ./data \
  --source "github:Project-ELYX/ATor@torrentlist_combined.json" \
  --source "peer:https://swarm.manycopies.org/release/archive-directory.json.gz"

# Export verified .torrent files up to a TiB budget (e.g. 0.05 = ~50 GB; omit --max-tb for no limit)
# directly into a BitTorrent client watch folder (e.g. qBittorrent)
./annas-torrent-mirror pack --directory ./data --max-tb 0.05 --out ./torrents --write-magnets ./magnets.txt

# Use the archived Anna's Archive weighted+jittered priority formula to spread volunteers across endangered swarms
./annas-torrent-mirror pack --directory ./data --max-tb 0.05 --priority aa --out ./torrents

# Preview a seeding pack without writing files
./annas-torrent-mirror pack --directory ./data --max-tb 0.5 --dry-run

# Inspect database summary
./annas-torrent-mirror status --directory ./data
```

> **Mirror failover for feeds:** Separate alternative mirror URLs or local fallback paths with `|` inside a `--feed` / `ATM_FEEDS` / `--json` entry (e.g. `--feed "https://mirror1.example/torrents.json|https://mirror2.example/torrents.json|./backup.json"`). Each remote mirror is probed with a short `HEAD` check (falling back to `GET` on HTTP 405/501) and the first operational mirror is ingested.

### Run with Docker

```bash
docker compose up --build -d
```

Mount your data directory to `/data` and configure feeds, trackers, and intervals via `ATM_*` environment variables (see [compose.yaml](compose.yaml)).

## Configuration (CLI Flags & Environment Variables)

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--host` | `ATM_HOST` | `0.0.0.0` | HTTP bind address |
| `--port` / `-p` | `ATM_PORT` | `8080` | HTTP bind port |
| `--directory` / `-d` | `ATM_DIRECTORY` | `.` | Data directory for `torrents.db` and mirrored `.torrent` files |
| `--torrents` | `ATM_MIRROR_TORRENTS` | `false` | Download and serve `.torrent` files from `/assets/torrents/{btih}.torrent` |
| `--feed` | `ATM_FEEDS` | *(empty)* | Repeatable / comma-separated `torrents.json` paths, URLs, or `\|`-separated failover mirror lists |
| `--torrent-dir` | `ATM_TORRENT_DIRS` | *(empty)* | Repeatable / comma-separated local directories of `.torrent` files |
| `--tracker` | `ATM_TRACKERS` | 5 public UDP trackers (`opentrackr`, `open.tracker.cl`, `tracker.torrent.eu.org`, `open.stealth.si`, `exodus.desync.com`) | Fallback tracker URLs when a torrent has no trackers |
| `--feed-interval-hours` | `ATM_FEED_INTERVAL_HOURS` | `24` | Periodic feed refresh interval (`0` = once on startup) |
| `--scrape-interval-mins` | `ATM_SCRAPE_INTERVAL_MINS` | `30` | Background tracker scrape interval (`0` = disabled) |
| `--scrape-concurrency` | `ATM_SCRAPE_CONCURRENCY` | `8` | Max concurrent tracker scrape workers |
| `--history-retention-days` | `ATM_HISTORY_RETENTION_DAYS` | `30` | Days of raw per-scrape rows kept before daily rollup |
| `--fetch-metadata` | `ATM_FETCH_METADATA` | `false` | Opt-in: materialize missing `.torrent` files via BEP 9 (`ut_metadata`, zero payload) and enable local `.torrent`/`.zip` hosting |
| `--metadata-interval-mins` | `ATM_METADATA_INTERVAL_MINS` | `60` | Interval between background BEP 9 metadata passes (`0` = once on startup) |
| `--metadata-batch` | `ATM_METADATA_BATCH` | `50` | Max missing `.torrent` files attempted per BEP 9 pass |
| `--metadata-concurrency` | `ATM_METADATA_CONCURRENCY` | `4` | Max concurrent BEP 9 metadata workers |
| `--no-dht` | `ATM_NO_DHT` | `false` | Disable BEP 5 DHT peer discovery fallback during metadata fetching |
| `--dht-bootstrap` | `ATM_DHT_BOOTSTRAP` | `router.bittorrent.com:6881,...` | Repeatable / comma-separated BEP 5 DHT bootstrap nodes (`host:port`) |
| `--discover-source` | `ATM_DISCOVER_SOURCES` | *(empty)* | Opt-in structured discovery sources (`wayback:...`, `github:owner/repo[@path]`, `ia:id`, `peer:https://...`) |
| `--discover-interval-hours` | `ATM_DISCOVER_INTERVAL_HOURS` | `12` | Interval between background discovery passes (`0` = once on startup) |

## HTTP Endpoints

- `GET /` — Catalog dashboard, daily seeder chart, seeding list generator, and search (`?q=...`)
- `GET /full/{group}` — Full list of torrents in a group
- `GET /stats/{btih}` — Detailed torrent metadata, tracker list, and daily seeder history chart
- `GET /seeder-stats` — Daily TB totals by seeder health bucket (JSON)
- `GET /json` — Full catalog export in `torrents.json` schema (enables mirror-to-mirror federation)
- `GET /api/stats` — Summary catalog statistics, local `.torrent` mirror coverage, and discovery checkpoints (JSON)
- `GET /healthz` — Service & database health check
- `POST /generate-torrent-list` — Prioritized seeding list (`maxTB` optional/blank for no limit, `listType=magnet|torrent|both`, `format=json|xml|txt|zip`, optional `group`, `includeZeroSeeders`, `priority=seeders|aa`)
- `GET /dyn/generate_torrents` — Drop-in GET seeding list (`?max_tb=0.05&format=json|xml|txt|zip&priority=seeders|aa`, blank `max_tb` for no limit) returning `url`, sanitized `display_name`, and `torrent_size` for companion downloaders and `curl`
- `GET /assets/*` — Embedded offline assets & validated mirrored `.torrent` files

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Security & Stewardship

- See [SECURITY.md](SECURITY.md) for vulnerability reporting and security architecture highlights.
- **Ownership & Supply-Chain Stewardship:** This repository is not for sale and will never undergo a silent handover — see [SECURITY.md#ownership--supply-chain-stewardship](SECURITY.md#ownership--supply-chain-stewardship) for my public-notice, archival, and signed-release commitments.

## License

MIT License — see [LICENSE](LICENSE). Vendored Chart.js license is preserved in [assets/js/CHARTJS_LICENSE.md](assets/js/CHARTJS_LICENSE.md).
