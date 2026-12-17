# Contributing to AnnasTorrentMirror

Thank you for considering contributing to **AnnasTorrentMirror**!

## Development Setup

Requirements:
- Rust `1.89+` (`rustup` with `rustfmt` and `clippy`)
- No external C/SQLite system packages are required (`rusqlite` uses bundled SQLite).

```bash
# Run formatting, lints, docs, and all unit + integration tests
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --lib --no-deps
cargo test --all-targets --locked
```

If you edit `assets/js/ui.js`, verify JavaScript syntax as well:

```bash
node --check assets/js/ui.js
```

## Core Engineering Invariants

Please preserve these project invariants in all contributions:

1. **100% Offline & Zero Telemetry:** Never introduce external CDN links (scripts, fonts, CSS, or icons) or unconfigured outbound network requests. All frontend assets live under `assets/` and are embedded via `rust-embed`.
2. **Strict BTIH & Filename Hygiene:** Every infohash entering SQLite, tracker scrapers, or mirrored file paths must pass `normalize_btih`. Exported `.torrent` filenames must pass `sanitize_torrent_filename`.
3. **Stats Preservation:** Re-ingesting a `torrents.json` snapshot must never clobber locally scraped seeder/leecher/completed counts once `stats_scraped_at` is populated.
4. **Backward Compatibility:** Keep existing routes (`/`, `/full/{group}`, `/stats/{btih}`, `/seeder-stats`, `/json`, `/generate-torrent-list`, `/dyn/generate_torrents`, `/api/stats`, `/healthz`) and in-place SQLite schema migrations working cleanly.
5. **Minimal Dependencies:** Keep the Cargo dependency tree lean and compatible with `deny.toml` (`cargo deny check advisories bans licenses sources`).

## Pull Request Process

1. Fork the repository and create a focused branch off `main`.
2. Add or update unit/integration tests in `src/` or `tests/integration.rs` covering your change.
3. Run the verification commands above before opening a PR.
4. Fill out the pull request checklist clearly describing what changed and why.

## Reporting Security Issues

Please see [SECURITY.md](SECURITY.md) — never open public issues for security vulnerabilities.
