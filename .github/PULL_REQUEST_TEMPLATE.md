## Summary

<!-- Briefly describe what changed and why. Link related issues (e.g. `Fixes #123`). -->

## Safety & Invariants Checklist

- [ ] Zero external CDNs and zero telemetry / unconfigured outbound requests were added.
- [ ] All BTIH infohashes and exported `.torrent` filenames remain validated/sanitized.
- [ ] Re-ingesting feeds continues to preserve locally scraped seeder/leecher stats.
- [ ] Existing HTTP endpoints and SQLite schema migrations remain backward compatible.
- [ ] New behavior is covered by unit or integration tests.

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `RUSTDOCFLAGS="-D warnings" cargo doc --lib --no-deps`
- [ ] `cargo test --all-targets --locked`
- [ ] `node --check assets/js/ui.js` (if UI JS changed)
- [ ] `README.md` / `AGENTS.md` updated (if CLI flags, endpoints, or layout changed)
