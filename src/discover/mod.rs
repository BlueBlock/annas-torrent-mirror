use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{ACCEPT, ETAG, IF_NONE_MATCH};
use reqwest::redirect::Policy;
use serde::Deserialize;
use tracing::{info, warn};
use url::form_urlencoded;

use crate::db::SqliteStore;
use crate::ingest::bencode::parse_torrent_file;
use crate::ingest::json_feed::parse_json_feed;

const MAX_JSON_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_TORRENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_IA_TORRENTS_PER_ITEM: usize = 200;

/// Explicit, user-configured structured discovery source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverySource {
    /// `wayback:<host/path>` — queries Wayback CDX for newer HTTP 200 `id_` captures.
    Wayback { target: String },
    /// `github:<owner>/<repo>` — checks latest GitHub Release assets for `.json`/`.torrent`.
    GitHubRelease { owner: String, repo: String },
    /// `github:<owner>/<repo>@<path>` — checks raw file on default branch with ETag.
    GitHubRaw {
        owner: String,
        repo: String,
        path: String,
    },
    /// `ia:<identifier>` — checks Internet Archive item metadata for torrent manifests & `.torrent` files.
    InternetArchive { identifier: String },
    /// `peer:<http(s)://...>` — polls a federated AnnasTorrentMirror `/json` or manifest URL with ETag.
    Peer { url: String },
}

impl DiscoverySource {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let Some((scheme, rest)) = trimmed.split_once(':') else {
            bail!(
                "invalid discovery source '{trimmed}': expected wayback:<url>, github:<owner>/<repo>[@path], ia:<id>, or peer:<url>"
            );
        };
        let rest = rest.trim();
        if rest.is_empty() {
            bail!("discovery source '{trimmed}' has empty target");
        }

        match scheme.to_ascii_lowercase().as_str() {
            "wayback" => Ok(Self::Wayback {
                target: rest.to_string(),
            }),
            "github" => {
                let (repo_part, file_part) = match rest.split_once('@') {
                    Some((r, p)) => (r.trim(), Some(p.trim().trim_start_matches('/'))),
                    None => (rest, None),
                };
                let Some((owner, repo)) = repo_part.split_once('/') else {
                    bail!("github discovery source must be github:<owner>/<repo>[@path]");
                };
                if !is_safe_slug(owner) || !is_safe_slug(repo) {
                    bail!("invalid GitHub owner/repo identifier: '{repo_part}'");
                }
                if let Some(path) = file_part {
                    if path.is_empty() || path.contains("..") {
                        bail!("invalid GitHub file path: '{path}'");
                    }
                    Ok(Self::GitHubRaw {
                        owner: owner.to_string(),
                        repo: repo.to_string(),
                        path: path.to_string(),
                    })
                } else {
                    Ok(Self::GitHubRelease {
                        owner: owner.to_string(),
                        repo: repo.to_string(),
                    })
                }
            }
            "ia" => {
                if !is_safe_slug(rest) {
                    bail!("invalid Internet Archive identifier: '{rest}'");
                }
                Ok(Self::InternetArchive {
                    identifier: rest.to_string(),
                })
            }
            "peer" => {
                if !rest.starts_with("http://") && !rest.starts_with("https://") {
                    bail!("peer discovery source must start with http:// or https://");
                }
                Ok(Self::Peer {
                    url: rest.to_string(),
                })
            }
            other => bail!("unsupported discovery source scheme '{other}'"),
        }
    }

    pub fn key(&self) -> String {
        match self {
            Self::Wayback { target } => format!("wayback:{target}"),
            Self::GitHubRelease { owner, repo } => format!("github:{owner}/{repo}"),
            Self::GitHubRaw { owner, repo, path } => format!("github:{owner}/{repo}@{path}"),
            Self::InternetArchive { identifier } => format!("ia:{identifier}"),
            Self::Peer { url } => format!("peer:{url}"),
        }
    }
}

fn is_safe_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Debug, Clone)]
pub struct DiscoveryEndpoints {
    pub wayback_base: String,
    pub github_api_base: String,
    pub github_raw_base: String,
    pub ia_base: String,
}

impl Default for DiscoveryEndpoints {
    fn default() -> Self {
        Self {
            wayback_base: "https://web.archive.org".to_string(),
            github_api_base: "https://api.github.com".to_string(),
            github_raw_base: "https://raw.githubusercontent.com".to_string(),
            ia_base: "https://archive.org".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiscoverOptions {
    pub default_top_group: String,
    pub default_group: String,
    pub dry_run: bool,
    pub mirror_torrents_dir: Option<std::path::PathBuf>,
    pub endpoints: DiscoveryEndpoints,
}

impl Default for DiscoverOptions {
    fn default() -> Self {
        Self {
            default_top_group: "community_discovered".to_string(),
            default_group: "discovered".to_string(),
            dry_run: false,
            mirror_torrents_dir: None,
            endpoints: DiscoveryEndpoints::default(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct DiscoverSummary {
    pub sources_checked: usize,
    pub sources_unchanged: usize,
    pub sources_updated: usize,
    pub sources_failed: usize,
    pub torrents_upserted: usize,
    pub torrent_files_mirrored: usize,
}

/// Run a structured discovery pass across all configured sources, deduplicating via persisted
/// ETags and Wayback CDX digests in SQLite `discovery_state`.
pub async fn run_discovery_pass(
    client: &reqwest::Client,
    store: &SqliteStore,
    raw_sources: &[String],
    opts: &DiscoverOptions,
) -> Result<DiscoverSummary> {
    let mut summary = DiscoverSummary::default();

    for raw in raw_sources {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let source = match DiscoverySource::parse(trimmed) {
            Ok(s) => s,
            Err(e) => {
                warn!(source = %trimmed, error = %e, "skipping invalid discovery source");
                summary.sources_failed += 1;
                continue;
            }
        };

        summary.sources_checked += 1;
        let outcome = match &source {
            DiscoverySource::Wayback { target } => {
                discover_wayback(client, store, &source.key(), target, opts).await
            }
            DiscoverySource::GitHubRelease { owner, repo } => {
                discover_github_release(client, store, &source.key(), owner, repo, opts).await
            }
            DiscoverySource::GitHubRaw { owner, repo, path } => {
                discover_github_raw(client, store, &source.key(), owner, repo, path, opts).await
            }
            DiscoverySource::InternetArchive { identifier } => {
                discover_ia_item(client, store, &source.key(), identifier, opts).await
            }
            DiscoverySource::Peer { url } => {
                discover_peer_feed(client, store, &source.key(), url, opts).await
            }
        };

        match outcome {
            Ok(SourceOutcome::Unchanged) => {
                summary.sources_unchanged += 1;
            }
            Ok(SourceOutcome::Updated {
                upserted,
                files_mirrored,
            }) => {
                summary.sources_updated += 1;
                summary.torrents_upserted += upserted;
                summary.torrent_files_mirrored += files_mirrored;
            }
            Err(e) => {
                summary.sources_failed += 1;
                warn!(source = %source.key(), error = %e, "discovery source failed");
            }
        }
    }

    if summary.torrents_upserted > 0 && !opts.dry_run {
        let s = store.clone();
        let _ = tokio::task::spawn_blocking(move || s.refresh_daily_seeder_stats()).await;
    }

    Ok(summary)
}

enum SourceOutcome {
    Unchanged,
    Updated {
        upserted: usize,
        files_mirrored: usize,
    },
}

fn no_redirect_probe_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!(
            "AnnasTorrentMirror/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/BlueBlock/annas-torrent-mirror)"
        ))
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .context("building no-redirect probe client")
}

async fn discover_wayback(
    client: &reqwest::Client,
    store: &SqliteStore,
    source_key: &str,
    target: &str,
    opts: &DiscoverOptions,
) -> Result<SourceOutcome> {
    let encoded: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("url", target)
        .append_pair("output", "json")
        .append_pair("filter", "statuscode:200")
        .append_pair("limit", "-8")
        .finish();
    let cdx_url = format!("{}/cdx/search/cdx?{encoded}", opts.endpoints.wayback_base);

    let resp = client
        .get(&cdx_url)
        .send()
        .await
        .with_context(|| format!("querying Wayback CDX {cdx_url}"))?;
    if !resp.status().is_success() {
        bail!("Wayback CDX returned HTTP {}", resp.status());
    }
    let rows: Vec<Vec<String>> = resp.json().await.context("parsing Wayback CDX JSON")?;
    if rows.len() <= 1 {
        return Ok(SourceOutcome::Unchanged);
    }

    let prev = {
        let s = store.clone();
        let k = source_key.to_string();
        tokio::task::spawn_blocking(move || s.get_discovery_state(&k)).await??
    };
    let prev_digest = prev.as_ref().map(|d| d.digest.as_str()).unwrap_or("");

    let probe = no_redirect_probe_client()?;

    // Walk newest-first and select the first snapshot whose raw `id_` URL returns a direct HTTP 200.
    for row in rows.iter().skip(1).rev() {
        if row.len() < 6 {
            continue;
        }
        let timestamp = &row[1];
        let original = &row[2];
        let digest = &row[5];
        let snap_url = format!(
            "{}/web/{timestamp}id_/{original}",
            opts.endpoints.wayback_base
        );

        let Ok(head) = probe.head(&snap_url).send().await else {
            continue;
        };
        if !head.status().is_success() {
            continue;
        }

        if !prev_digest.is_empty() && prev_digest == digest {
            if !opts.dry_run {
                let s = store.clone();
                let k = source_key.to_string();
                let d = digest.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    s.upsert_discovery_state(&k, "", &d, false, 0)
                })
                .await;
            }
            return Ok(SourceOutcome::Unchanged);
        }

        if opts.dry_run {
            info!(source = %source_key, snapshot = %snap_url, digest = %digest, "dry-run: newer Wayback snapshot available");
            return Ok(SourceOutcome::Updated {
                upserted: 0,
                files_mirrored: 0,
            });
        }

        let bytes = fetch_bounded(client, &snap_url, None, MAX_JSON_MANIFEST_BYTES)
            .await?
            .0
            .ok_or_else(|| anyhow::anyhow!("Wayback snapshot returned 304 unexpectedly"))?;
        let upserted = ingest_json_bytes(store, &bytes, &format!("wayback:{timestamp}")).await?;

        let s = store.clone();
        let k = source_key.to_string();
        let d = digest.clone();
        tokio::task::spawn_blocking(move || {
            s.upsert_discovery_state(&k, "", &d, true, upserted as i64)
        })
        .await??;

        info!(source = %source_key, timestamp = %timestamp, upserted, "ingested Wayback snapshot");
        return Ok(SourceOutcome::Updated {
            upserted,
            files_mirrored: 0,
        });
    }

    Ok(SourceOutcome::Unchanged)
}

#[derive(Deserialize)]
struct GitHubReleaseResp {
    tag_name: Option<String>,
    assets: Option<Vec<GitHubAsset>>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

async fn discover_github_release(
    client: &reqwest::Client,
    store: &SqliteStore,
    source_key: &str,
    owner: &str,
    repo: &str,
    opts: &DiscoverOptions,
) -> Result<SourceOutcome> {
    let api_url = format!(
        "{}/repos/{owner}/{repo}/releases/latest",
        opts.endpoints.github_api_base
    );
    let prev = {
        let s = store.clone();
        let k = source_key.to_string();
        tokio::task::spawn_blocking(move || s.get_discovery_state(&k)).await??
    };
    let prev_etag = prev
        .as_ref()
        .map(|d| d.etag.as_str())
        .filter(|e| !e.is_empty());

    let mut req = client
        .get(&api_url)
        .header(ACCEPT, "application/vnd.github+json");
    if let Some(etag) = prev_etag {
        req = req.header(IF_NONE_MATCH, etag);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("querying GitHub release {api_url}"))?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(SourceOutcome::Unchanged);
    }
    if !resp.status().is_success() {
        bail!("GitHub release API returned HTTP {}", resp.status());
    }

    let new_etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let release: GitHubReleaseResp = resp.json().await.context("parsing GitHub release JSON")?;
    let tag = release.tag_name.unwrap_or_else(|| "latest".to_string());
    let assets = release.assets.unwrap_or_default();

    let mut upserted = 0usize;
    let mut files_mirrored = 0usize;

    for asset in assets {
        let lower = asset.name.to_ascii_lowercase();
        let is_json = (lower.ends_with(".json") || lower.ends_with(".json.gz"))
            && (lower.contains("torrent") || lower.contains("directory"));
        let is_torrent = lower.ends_with(".torrent");
        if !is_json && !is_torrent {
            continue;
        }
        if opts.dry_run {
            info!(source = %source_key, tag = %tag, asset = %asset.name, "dry-run: discovered GitHub release asset");
            continue;
        }
        let max_bytes = if is_json {
            MAX_JSON_MANIFEST_BYTES
        } else {
            MAX_TORRENT_BYTES
        };
        if asset.size.is_some_and(|sz| sz as usize > max_bytes) {
            continue;
        }

        let Some(bytes) = fetch_bounded(client, &asset.browser_download_url, None, max_bytes)
            .await?
            .0
        else {
            continue;
        };

        if is_json {
            upserted +=
                ingest_json_bytes(store, &bytes, &format!("github:{owner}/{repo}@{tag}")).await?;
        } else if is_torrent {
            let mirrored = ingest_torrent_bytes(
                store,
                &bytes,
                &asset.name,
                &opts.default_top_group,
                &opts.default_group,
                &format!("github:{owner}/{repo}@{tag}"),
                opts.mirror_torrents_dir.as_deref(),
            )
            .await?;
            upserted += 1;
            if mirrored {
                files_mirrored += 1;
            }
        }
    }

    if !opts.dry_run {
        let s = store.clone();
        let k = source_key.to_string();
        let count = upserted as i64;
        tokio::task::spawn_blocking(move || {
            s.upsert_discovery_state(&k, &new_etag, &tag, upserted > 0, count)
        })
        .await??;
    }

    if upserted > 0 || opts.dry_run {
        Ok(SourceOutcome::Updated {
            upserted,
            files_mirrored,
        })
    } else {
        Ok(SourceOutcome::Unchanged)
    }
}

async fn discover_github_raw(
    client: &reqwest::Client,
    store: &SqliteStore,
    source_key: &str,
    owner: &str,
    repo: &str,
    path: &str,
    opts: &DiscoverOptions,
) -> Result<SourceOutcome> {
    let raw_url = format!(
        "{}/{owner}/{repo}/HEAD/{path}",
        opts.endpoints.github_raw_base
    );
    discover_etag_manifest(client, store, source_key, &raw_url, opts).await
}

async fn discover_peer_feed(
    client: &reqwest::Client,
    store: &SqliteStore,
    source_key: &str,
    url: &str,
    opts: &DiscoverOptions,
) -> Result<SourceOutcome> {
    discover_etag_manifest(client, store, source_key, url, opts).await
}

async fn discover_etag_manifest(
    client: &reqwest::Client,
    store: &SqliteStore,
    source_key: &str,
    url: &str,
    opts: &DiscoverOptions,
) -> Result<SourceOutcome> {
    let prev = {
        let s = store.clone();
        let k = source_key.to_string();
        tokio::task::spawn_blocking(move || s.get_discovery_state(&k)).await??
    };
    let prev_etag = prev
        .as_ref()
        .map(|d| d.etag.as_str())
        .filter(|e| !e.is_empty());

    let is_torrent = url.to_ascii_lowercase().ends_with(".torrent");
    let max_bytes = if is_torrent {
        MAX_TORRENT_BYTES
    } else {
        MAX_JSON_MANIFEST_BYTES
    };

    let (maybe_bytes, new_etag) = fetch_bounded(client, url, prev_etag, max_bytes).await?;
    let Some(bytes) = maybe_bytes else {
        return Ok(SourceOutcome::Unchanged);
    };

    if opts.dry_run {
        info!(source = %source_key, bytes = bytes.len(), "dry-run: fetched updated discovery payload");
        return Ok(SourceOutcome::Updated {
            upserted: 0,
            files_mirrored: 0,
        });
    }

    let (upserted, files_mirrored) = if is_torrent {
        let fallback_name = url.rsplit('/').next().unwrap_or("discovered.torrent");
        let mirrored = ingest_torrent_bytes(
            store,
            &bytes,
            fallback_name,
            &opts.default_top_group,
            &opts.default_group,
            source_key,
            opts.mirror_torrents_dir.as_deref(),
        )
        .await?;
        (1, usize::from(mirrored))
    } else {
        (ingest_json_bytes(store, &bytes, source_key).await?, 0)
    };

    let s = store.clone();
    let k = source_key.to_string();
    let count = upserted as i64;
    tokio::task::spawn_blocking(move || {
        s.upsert_discovery_state(&k, &new_etag, "", upserted > 0, count)
    })
    .await??;

    Ok(SourceOutcome::Updated {
        upserted,
        files_mirrored,
    })
}

#[derive(Deserialize)]
struct IaMetadataResp {
    item_last_updated: Option<i64>,
    files: Option<Vec<IaFileEntry>>,
}

#[derive(Deserialize)]
struct IaFileEntry {
    name: String,
    #[serde(default)]
    size: Option<String>,
}

async fn discover_ia_item(
    client: &reqwest::Client,
    store: &SqliteStore,
    source_key: &str,
    identifier: &str,
    opts: &DiscoverOptions,
) -> Result<SourceOutcome> {
    let meta_url = format!("{}/metadata/{identifier}", opts.endpoints.ia_base);
    let prev = {
        let s = store.clone();
        let k = source_key.to_string();
        tokio::task::spawn_blocking(move || s.get_discovery_state(&k)).await??
    };
    let prev_digest = prev.as_ref().map(|d| d.digest.as_str()).unwrap_or("");

    let resp = client
        .get(&meta_url)
        .send()
        .await
        .with_context(|| format!("fetching Internet Archive metadata {meta_url}"))?;
    if !resp.status().is_success() {
        bail!("Internet Archive metadata returned HTTP {}", resp.status());
    }
    let meta: IaMetadataResp = resp.json().await.context("parsing IA metadata JSON")?;
    let stamp = meta
        .item_last_updated
        .map(|v| v.to_string())
        .unwrap_or_default();
    if !stamp.is_empty() && stamp == prev_digest {
        return Ok(SourceOutcome::Unchanged);
    }

    let files = meta.files.unwrap_or_default();
    let mut upserted = 0usize;
    let mut files_mirrored = 0usize;
    let mut torrent_count = 0usize;

    for file in files {
        let lower = file.name.to_ascii_lowercase();
        let is_json = (lower.ends_with(".json") || lower.ends_with(".json.gz"))
            && (lower.contains("torrent") || lower.contains("directory"));
        let is_torrent = lower.ends_with(".torrent") && !lower.ends_with("_archive.torrent");
        if !is_json && !is_torrent {
            continue;
        }
        if is_torrent && torrent_count >= MAX_IA_TORRENTS_PER_ITEM {
            continue;
        }
        if file.name.contains("..") {
            continue;
        }
        let max_bytes = if is_json {
            MAX_JSON_MANIFEST_BYTES
        } else {
            MAX_TORRENT_BYTES
        };
        if file
            .size
            .as_deref()
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|sz| sz > max_bytes)
        {
            continue;
        }

        if opts.dry_run {
            info!(source = %source_key, file = %file.name, "dry-run: discovered Internet Archive file");
            continue;
        }

        let dl_url = format!(
            "{}/download/{identifier}/{}",
            opts.endpoints.ia_base, file.name
        );
        let Some(bytes) = fetch_bounded(client, &dl_url, None, max_bytes).await?.0 else {
            continue;
        };

        if is_json {
            upserted += ingest_json_bytes(store, &bytes, source_key).await?;
        } else if is_torrent {
            torrent_count += 1;
            let mirrored = ingest_torrent_bytes(
                store,
                &bytes,
                &file.name,
                &opts.default_top_group,
                &opts.default_group,
                source_key,
                opts.mirror_torrents_dir.as_deref(),
            )
            .await?;
            upserted += 1;
            if mirrored {
                files_mirrored += 1;
            }
        }
    }

    if !opts.dry_run {
        let s = store.clone();
        let k = source_key.to_string();
        let count = upserted as i64;
        tokio::task::spawn_blocking(move || {
            s.upsert_discovery_state(&k, "", &stamp, upserted > 0, count)
        })
        .await??;
    }

    if upserted > 0 || opts.dry_run {
        Ok(SourceOutcome::Updated {
            upserted,
            files_mirrored,
        })
    } else {
        Ok(SourceOutcome::Unchanged)
    }
}

async fn fetch_bounded(
    client: &reqwest::Client,
    url: &str,
    if_none_match: Option<&str>,
    max_bytes: usize,
) -> Result<(Option<Vec<u8>>, String)> {
    let mut req = client.get(url);
    if let Some(etag) = if_none_match {
        req = req.header(IF_NONE_MATCH, etag);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("fetching {url}"))?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok((None, if_none_match.unwrap_or("").to_string()));
    }
    if !resp.status().is_success() {
        bail!("HTTP {} from {url}", resp.status());
    }
    if resp
        .content_length()
        .is_some_and(|len| len as usize > max_bytes)
    {
        bail!("response from {url} exceeds {max_bytes} byte limit");
    }
    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp.bytes().await.context("reading response body")?;
    if bytes.len() > max_bytes {
        bail!("response body from {url} exceeds {max_bytes} byte limit");
    }
    Ok((Some(bytes.to_vec()), etag))
}

async fn ingest_json_bytes(store: &SqliteStore, bytes: &[u8], source: &str) -> Result<usize> {
    let torrents = parse_json_feed(bytes, source)?;
    if torrents.is_empty() {
        return Ok(0);
    }
    let s = store.clone();
    let report = tokio::task::spawn_blocking(move || s.upsert_torrents(&torrents)).await??;
    Ok(report.processed)
}

async fn ingest_torrent_bytes(
    store: &SqliteStore,
    bytes: &[u8],
    fallback_name: &str,
    top_group: &str,
    group: &str,
    source: &str,
    mirror_dir: Option<&Path>,
) -> Result<bool> {
    let torrent = parse_torrent_file(bytes, fallback_name, top_group, group, source)
        .with_context(|| format!("parsing discovered .torrent {fallback_name}"))?;
    let btih = torrent.btih.clone();

    let s = store.clone();
    tokio::task::spawn_blocking(move || s.upsert_torrents(&[torrent])).await??;

    if let Some(dir) = mirror_dir {
        tokio::fs::create_dir_all(dir).await?;
        let dest = dir.join(format!("{btih}.torrent"));
        let tmp = dir.join(format!("{btih}.torrent.tmp"));
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, &dest).await?;
        return Ok(true);
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_validates_discovery_sources() {
        assert_eq!(
            DiscoverySource::parse("wayback:annas-archive.gl/dyn/torrents.json").unwrap(),
            DiscoverySource::Wayback {
                target: "annas-archive.gl/dyn/torrents.json".into()
            }
        );
        assert_eq!(
            DiscoverySource::parse("github:BlueBlock/catalog").unwrap(),
            DiscoverySource::GitHubRelease {
                owner: "BlueBlock".into(),
                repo: "catalog".into()
            }
        );
        assert_eq!(
            DiscoverySource::parse("github:BlueBlock/catalog@data/torrents.json").unwrap(),
            DiscoverySource::GitHubRaw {
                owner: "BlueBlock".into(),
                repo: "catalog".into(),
                path: "data/torrents.json".into()
            }
        );
        assert_eq!(
            DiscoverySource::parse("ia:annas-archive-2026").unwrap(),
            DiscoverySource::InternetArchive {
                identifier: "annas-archive-2026".into()
            }
        );
        assert!(DiscoverySource::parse("github:../evil/repo").is_err());
        assert!(DiscoverySource::parse("peer:file:///etc/passwd").is_err());
        assert!(DiscoverySource::parse("ia:bad/id").is_err());
    }
}
