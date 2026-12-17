# Security Policy

## Supported Versions

Security fixes are applied to the `main` branch and published in the latest release tag.

| Version | Supported |
| --- | --- |
| Latest release / `main` | Yes |
| Older tags | No |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

Report vulnerabilities privately via GitHub Security Advisories:

- [Report a vulnerability](https://github.com/BlueBlock/annas-torrent-mirror/security/advisories/new)

Please include as much of the following as you can:

- The affected version or commit (`annas-torrent-mirror --version`).
- A clear description of the vulnerability and its potential impact.
- Minimal reproduction steps (sanitized feeds, `.torrent` inputs, or HTTP requests).

You can expect an initial acknowledgement within 5 business days and updates as the issue is investigated and resolved.

## Scope

Security reports are especially welcome for:

- **Path traversal & filename safety:** Untrusted BTIH infohashes, `display_name` values, ZIP export filenames, or `/assets/torrents/{filename}` resolution escaping the configured data directory.
- **Untrusted input parsing:** Denial-of-service, stack exhaustion, or memory exhaustion in the pure-Rust bencode parser, `torrents.json` ingester, or BEP 15 / BEP 48 tracker response parsers.
- **Web UI injection:** XSS, unsafe `magnet:` / URL scheme handling, or `<script>` breakout in rendered Askama templates and JSON embeds.
- **Container & supply-chain security:** Privilege escalation, non-root runtime issues, or vulnerable base image / Cargo dependencies.

## Security Architecture Highlights

- **Strict BTIH & path hygiene:** Every infohash entering storage or mirrored `.torrent` paths is validated as 40 lowercase hex characters (`normalize_btih`); exported `.torrent` filenames are sanitized against traversal and reserved platform names; mirrored `.torrent` files are SHA-1 verified against their BEP 3 `info` dictionary before atomic write.
- **Bounded parsing:** Pure-Rust bencode parser enforces explicit nesting-depth and size bounds; Askama templates auto-escape HTML and filter unsafe URL schemes.
- **100% offline & zero telemetry:** All CSS, JavaScript, and Chart.js assets are embedded at compile time via `rust-embed` with zero third-party CDNs and no unconfigured phone-home requests.
- **Least-privilege container:** Runs on `debian:bookworm-slim` as non-root UID `10001`, built reproducibly with `cargo build --release --locked`.
- **Supply-chain hardening:**
  - Dependencies are locked in `Cargo.lock` and audited by `cargo-deny` (advisories, yanked crates, wildcards, licenses, and registry sources).
  - All GitHub Actions are commit-SHA pinned and audited by `zizmor`, CodeQL, and OpenSSF Scorecard; Dependabot enforces a 7-day cooldown on routine updates.
  - Container images are scanned with Trivy (`HIGH`/`CRITICAL` vulnerabilities and secrets) in CI, and releases publish SLSA build provenance attestations.
