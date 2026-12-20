use std::collections::HashSet;
use std::path::Path as FsPath;
use std::sync::Arc;

use askama::Template;
use axum::Json;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tracing::error;

use crate::db::queries::DiscoveryState;
use crate::models::{
    CatalogSummary, GeneratedTorrentEntry, GroupData, PriorityMode, TorrentView,
    extract_trackers_from_magnet, format_data_size, format_time_since, normalize_btih,
    sanitize_torrent_filename, unique_torrent_filename,
};
use crate::web::export::{build_stored_zip, safe_json_for_script, to_txt, to_xml};
use crate::web::{AppState, EmbeddedAssets};

const PREVIEW_LIMIT: usize = 20;

struct DiscoverySourceView {
    source_key: String,
    last_checked_ago: String,
    last_count: i64,
}

#[derive(Debug, Serialize)]
struct ApiStatsResponse {
    #[serde(flatten)]
    summary: CatalogSummary,
    mirrored_torrent_files: usize,
    metadata_coverage_pct: f64,
    mirror_torrents_enabled: bool,
    discovery_sources: Vec<DiscoveryState>,
}

fn count_mirrored_torrent_files(dir: &FsPath) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|s| s.strip_suffix(".torrent"))
                    .and_then(normalize_btih)
                    .is_some()
        })
        .count()
}

fn metadata_coverage_pct(mirrored: usize, active_torrents: i64) -> f64 {
    if active_torrents <= 0 {
        return 0.0;
    }
    ((mirrored as f64 / active_torrents as f64) * 100.0).clamp(0.0, 100.0)
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate {
    summary: CatalogSummary,
    total_size_formatted: String,
    healthy_torrents: i64,
    low_only_torrents: i64,
    healthy_pct: f64,
    low_only_pct: f64,
    zero_pct: f64,
    mirrored_torrent_files: usize,
    metadata_coverage_pct_label: String,
    discovery_sources: Vec<DiscoverySourceView>,
    last_scraped_label: String,
    groups: Vec<GroupData>,
    preview_limit: usize,
    mirror_torrents: bool,
    search_query: String,
}

#[derive(Template)]
#[template(path = "full_list.html")]
struct FullListTemplate {
    group_name: String,
    torrents: Vec<TorrentView>,
    mirror_torrents: bool,
}

#[derive(Template)]
#[template(path = "stats.html")]
struct StatsTemplate {
    torrent: TorrentView,
    trackers: Vec<String>,
    history_json: String,
    mirror_torrents: bool,
}

#[derive(Debug, Deserialize)]
pub struct SearchParams {
    #[serde(default)]
    pub q: String,
}

#[derive(Debug, Deserialize)]
pub struct GenerateListForm {
    #[serde(rename = "maxTB", default)]
    pub max_tb: String,
    #[serde(rename = "listType", default = "default_list_type")]
    pub list_type: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default)]
    pub group: String,
    #[serde(rename = "includeZeroSeeders", default)]
    pub include_zero_seeders: Option<String>,
    #[serde(default)]
    pub priority: String,
}

#[derive(Debug, Deserialize)]
pub struct DynGenerateQuery {
    #[serde(default, alias = "maxTB")]
    pub max_tb: Option<String>,
    #[serde(default = "default_dyn_list_type", alias = "listType")]
    pub list_type: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default)]
    pub group: String,
    #[serde(default, alias = "includeZeroSeeders")]
    pub include_zero_seeders: Option<String>,
    #[serde(default)]
    pub priority: String,
}

/// JSON payload compatible with Anna's Archive's `/dyn/generate_torrents` and companion CLI tools
/// such as `cparthiv/annas-torrents` (expects `url`, `display_name`, and `torrent_size`).
#[derive(Debug, Serialize)]
struct DynGeneratedTorrentEntry {
    btih: String,
    display_name: String,
    url: String,
    torrent_size: i64,
    data_size: i64,
    seeders: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    magnet_link: Option<String>,
}

fn default_list_type() -> String {
    "magnet".to_string()
}

fn default_dyn_list_type() -> String {
    "torrent".to_string()
}

fn default_format() -> String {
    "json".to_string()
}

fn parse_optional_max_tb(raw: Option<&str>) -> Result<Option<f64>, &'static str> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: f64 = trimmed
        .parse()
        .map_err(|_| "maxTB must be a positive number or blank for no limit")?;
    if !parsed.is_finite() || parsed <= 0.0 || parsed > 10_000.0 {
        return Err("maxTB must be a positive number up to 10000 (or blank for no limit)");
    }
    Ok(Some(parsed))
}

fn parse_bool_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "on" | "yes"
        )
    })
}

fn base_url_from_headers(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty() && !h.contains('/') && !h.contains('\\'))?;

    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|p| *p == "https" || *p == "http")
        .unwrap_or("http");

    Some(format!("{proto}://{host}"))
}

pub async fn handle_index(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> Response {
    let store = state.store.clone();
    let torrents_dir = state.torrents_dir.clone();
    let search = params.q.clone();

    let loaded = tokio::task::spawn_blocking(move || {
        let summary = store.fetch_catalog_summary()?;
        let groups = store.fetch_grouped_torrents(PREVIEW_LIMIT, Some(&search))?;
        let discovery_sources = store.fetch_discovery_states().unwrap_or_default();
        let mirrored_torrent_files = count_mirrored_torrent_files(&torrents_dir);
        Ok::<_, anyhow::Error>((summary, groups, discovery_sources, mirrored_torrent_files))
    })
    .await;

    match loaded {
        Ok(Ok((summary, groups, discovery_states, mirrored_torrent_files))) => {
            let total_size_formatted = format_data_size(summary.total_data_bytes);
            let active = summary.active_torrents.max(0);
            let zero = summary.zero_seeder_torrents.clamp(0, active);
            let low_total = summary.low_seeder_torrents.clamp(zero, active);
            let low_only_torrents = (low_total - zero).max(0);
            let healthy_torrents = (active - low_total).max(0);
            let (healthy_pct, low_only_pct, zero_pct) = if active > 0 {
                let denom = active as f64;
                (
                    (healthy_torrents as f64 / denom) * 100.0,
                    (low_only_torrents as f64 / denom) * 100.0,
                    (zero as f64 / denom) * 100.0,
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            let coverage_pct = metadata_coverage_pct(mirrored_torrent_files, active);
            let discovery_sources = discovery_states
                .into_iter()
                .map(|d| DiscoverySourceView {
                    source_key: d.source_key,
                    last_checked_ago: format_time_since(&d.last_checked_at),
                    last_count: d.last_count,
                })
                .collect();
            let last_scraped_label = summary
                .last_scraped_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(19).collect::<String>().replace('T', " "))
                .unwrap_or_else(|| "Not scraped yet".to_string());
            let tmpl = IndexTemplate {
                summary,
                total_size_formatted,
                healthy_torrents,
                low_only_torrents,
                healthy_pct,
                low_only_pct,
                zero_pct,
                mirrored_torrent_files,
                metadata_coverage_pct_label: format!("{coverage_pct:.1}"),
                discovery_sources,
                last_scraped_label,
                groups,
                preview_limit: PREVIEW_LIMIT,
                mirror_torrents: state.mirror_torrents,
                search_query: params.q,
            };
            render_template(tmpl)
        }
        Ok(Err(e)) => internal_error("loading index catalog", e),
        Err(e) => internal_error("joining index task", e.into()),
    }
}

pub async fn handle_full_list(
    State(state): State<Arc<AppState>>,
    Path(group_name): Path<String>,
) -> Response {
    let store = state.store.clone();
    let group_clone = group_name.clone();

    let loaded =
        tokio::task::spawn_blocking(move || store.fetch_group_torrents(&group_clone)).await;

    match loaded {
        Ok(Ok(torrents)) => {
            if torrents.is_empty() {
                return (StatusCode::NOT_FOUND, "Group not found").into_response();
            }
            let views = torrents.iter().map(TorrentView::from_torrent).collect();
            let tmpl = FullListTemplate {
                group_name,
                torrents: views,
                mirror_torrents: state.mirror_torrents,
            };
            render_template(tmpl)
        }
        Ok(Err(e)) => internal_error("loading group list", e),
        Err(e) => internal_error("joining group task", e.into()),
    }
}

pub async fn handle_stats(
    State(state): State<Arc<AppState>>,
    Path(btih): Path<String>,
) -> Response {
    let Some(normalized) = normalize_btih(&btih) else {
        return (StatusCode::NOT_FOUND, "Invalid torrent BTIH").into_response();
    };

    let store = state.store.clone();
    let loaded = tokio::task::spawn_blocking(move || {
        let Some(torrent) = store.fetch_torrent_by_btih(&normalized)? else {
            return Ok::<_, anyhow::Error>(None);
        };
        let history = store.fetch_torrent_seeder_history(&normalized)?;
        Ok(Some((torrent, history)))
    })
    .await;

    match loaded {
        Ok(Ok(Some((torrent, history)))) => {
            let trackers = if torrent.trackers.is_empty() {
                extract_trackers_from_magnet(&torrent.magnet_link)
            } else {
                torrent.trackers.clone()
            };
            let tmpl = StatsTemplate {
                torrent: TorrentView::from_torrent(&torrent),
                trackers,
                history_json: safe_json_for_script(&history),
                mirror_torrents: state.mirror_torrents,
            };
            render_template(tmpl)
        }
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, "Torrent not found").into_response(),
        Ok(Err(e)) => internal_error("loading torrent stats", e),
        Err(e) => internal_error("joining torrent stats task", e.into()),
    }
}

pub async fn handle_seeder_stats(State(state): State<Arc<AppState>>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || store.fetch_daily_seeder_stats()).await {
        Ok(Ok(stats)) => Json(stats).into_response(),
        Ok(Err(e)) => internal_error("fetching daily seeder stats", e),
        Err(e) => internal_error("joining seeder stats task", e.into()),
    }
}

pub async fn handle_json_catalog(State(state): State<Arc<AppState>>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || store.fetch_all_torrents()).await {
        Ok(Ok(torrents)) => Json(torrents).into_response(),
        Ok(Err(e)) => internal_error("exporting JSON catalog", e),
        Err(e) => internal_error("joining JSON catalog task", e.into()),
    }
}

pub async fn handle_api_summary(State(state): State<Arc<AppState>>) -> Response {
    let store = state.store.clone();
    let torrents_dir = state.torrents_dir.clone();
    let mirror_torrents_enabled = state.mirror_torrents;
    match tokio::task::spawn_blocking(move || {
        let summary = store.fetch_catalog_summary()?;
        let discovery_sources = store.fetch_discovery_states().unwrap_or_default();
        let mirrored_torrent_files = count_mirrored_torrent_files(&torrents_dir);
        let coverage = metadata_coverage_pct(mirrored_torrent_files, summary.active_torrents);
        Ok::<_, anyhow::Error>(ApiStatsResponse {
            summary,
            mirrored_torrent_files,
            metadata_coverage_pct: coverage,
            mirror_torrents_enabled,
            discovery_sources,
        })
    })
    .await
    {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(e)) => internal_error("fetching catalog summary", e),
        Err(e) => internal_error("joining summary task", e.into()),
    }
}

pub async fn handle_generate_list(
    State(state): State<Arc<AppState>>,
    Form(form): Form<GenerateListForm>,
) -> Response {
    let max_tb = match parse_optional_max_tb(Some(&form.max_tb)) {
        Ok(v) => v,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };

    let format = form.format.to_ascii_lowercase();
    let list_type = form.list_type.clone();
    let group_filter = if form.group.trim().is_empty() {
        None
    } else {
        Some(form.group.clone())
    };
    let include_zero = parse_bool_flag(form.include_zero_seeders.as_deref());
    let priority = PriorityMode::parse_opt(Some(&form.priority));

    let entries = match load_generated_entries(
        &state,
        max_tb,
        &list_type,
        group_filter,
        include_zero,
        priority,
    )
    .await
    {
        Ok(entries) => entries,
        Err(resp) => return resp,
    };

    render_generated_response(&state, &format, entries, None).await
}

/// Drop-in GET endpoint compatible with Anna's Archive's `/dyn/generate_torrents`
/// (e.g. `GET /dyn/generate_torrents?max_tb=0.05&format=json`, or blank `max_tb` for no limit).
pub async fn handle_dyn_generate_torrents(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<DynGenerateQuery>,
) -> Response {
    let max_tb = match parse_optional_max_tb(query.max_tb.as_deref()) {
        Ok(v) => v,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };

    let format = query.format.to_ascii_lowercase();
    let list_type = if query.list_type.trim().is_empty() {
        default_dyn_list_type()
    } else {
        query.list_type.clone()
    };
    let group_filter = if query.group.trim().is_empty() {
        None
    } else {
        Some(query.group.clone())
    };
    let include_zero = parse_bool_flag(query.include_zero_seeders.as_deref());
    let priority = PriorityMode::parse_opt(Some(&query.priority));

    let entries = match load_generated_entries(
        &state,
        max_tb,
        &list_type,
        group_filter,
        include_zero,
        priority,
    )
    .await
    {
        Ok(entries) => entries,
        Err(resp) => return resp,
    };

    let base_url = base_url_from_headers(&headers);
    if format == "json" {
        let dyn_entries: Vec<DynGeneratedTorrentEntry> = entries
            .into_iter()
            .map(|e| {
                let raw_url = e.torrent_url.unwrap_or_default();
                let resolved_url = if raw_url.starts_with('/') {
                    match &base_url {
                        Some(base) => format!("{base}{raw_url}"),
                        None => raw_url,
                    }
                } else {
                    raw_url
                };
                let safe_name = sanitize_torrent_filename(&e.display_name, &e.btih);
                DynGeneratedTorrentEntry {
                    btih: e.btih,
                    display_name: safe_name,
                    url: resolved_url,
                    torrent_size: e.torrent_size,
                    data_size: e.data_size,
                    seeders: e.seeders,
                    magnet_link: e.magnet_link,
                }
            })
            .collect();
        return Json(dyn_entries).into_response();
    }

    render_generated_response(&state, &format, entries, base_url.as_deref()).await
}

async fn load_generated_entries(
    state: &Arc<AppState>,
    max_tb: Option<f64>,
    list_type: &str,
    group_filter: Option<String>,
    include_zero: bool,
    priority: PriorityMode,
) -> Result<Vec<GeneratedTorrentEntry>, Response> {
    let store = state.store.clone();
    let list_type = list_type.to_string();
    let mirror_torrents = state.mirror_torrents;

    let generated = tokio::task::spawn_blocking(move || {
        store.generate_torrent_list_with_priority(
            max_tb,
            &list_type,
            group_filter.as_deref(),
            include_zero,
            mirror_torrents,
            priority,
        )
    })
    .await;

    match generated {
        Ok(Ok(entries)) => Ok(entries),
        Ok(Err(e)) => Err(internal_error("generating torrent list", e)),
        Err(e) => Err(internal_error("joining generator task", e.into())),
    }
}

async fn render_generated_response(
    state: &Arc<AppState>,
    format: &str,
    mut entries: Vec<GeneratedTorrentEntry>,
    base_url: Option<&str>,
) -> Response {
    if let Some(base) = base_url {
        for e in &mut entries {
            if let Some(u) = &mut e.torrent_url
                && u.starts_with('/')
            {
                *u = format!("{base}{u}");
            }
        }
    }

    match format {
        "xml" => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/xml; charset=utf-8"),
            )],
            to_xml(&entries),
        )
            .into_response(),
        "txt" => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            to_txt(&entries),
        )
            .into_response(),
        "zip" => build_zip_bundle_response(state, &entries).await,
        _ => Json(entries).into_response(),
    }
}

async fn build_zip_bundle_response(
    state: &Arc<AppState>,
    entries: &[GeneratedTorrentEntry],
) -> Response {
    if !state.mirror_torrents {
        return (
            StatusCode::BAD_REQUEST,
            "ZIP bundle export requires local .torrent mirroring (--torrents / ATM_MIRROR_TORRENTS=true)",
        )
            .into_response();
    }

    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut used_names = HashSet::new();

    for entry in entries {
        let Some(btih) = normalize_btih(&entry.btih) else {
            continue;
        };
        let path = state.torrents_dir.join(format!("{btih}.torrent"));
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        let filename = unique_torrent_filename(&mut used_names, &entry.display_name, &btih);
        files.push((filename, bytes));
    }

    if files.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            "No locally mirrored .torrent files were found for the selected seeding list",
        )
            .into_response();
    }

    let zip_bytes = match build_stored_zip(
        files
            .iter()
            .map(|(name, data)| (name.as_str(), data.as_slice())),
    ) {
        Ok(b) => b,
        Err(e) => return internal_error("building torrent ZIP bundle", e),
    };

    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static(
                    "attachment; filename=\"annas-torrents-seeding-pack.zip\"",
                ),
            ),
        ],
        zip_bytes,
    )
        .into_response()
}

pub async fn handle_mirrored_torrent(
    State(state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Response {
    if !state.mirror_torrents {
        return (StatusCode::NOT_FOUND, "Torrent file mirroring is disabled").into_response();
    }

    // Strict BTIH filename validation prevents any path traversal.
    let Some(stem) = filename.strip_suffix(".torrent") else {
        return (StatusCode::BAD_REQUEST, "Invalid torrent filename").into_response();
    };
    let Some(btih) = normalize_btih(stem) else {
        return (StatusCode::BAD_REQUEST, "Invalid BTIH").into_response();
    };

    let path = state.torrents_dir.join(format!("{btih}.torrent"));
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-bittorrent"),
                ),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=86400"),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Mirrored torrent file not found").into_response(),
    }
}

pub async fn handle_embedded_asset(Path(path): Path<String>) -> Response {
    let trimmed = path.trim_start_matches('/');
    match EmbeddedAssets::get(trimmed) {
        Some(content) => {
            let mime = content_type_for(trimmed);
            (
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=86400"),
                    ),
                ],
                content.data.into_owned(),
            )
                .into_response()
        }
        None => (StatusCode::NOT_FOUND, "Asset not found").into_response(),
    }
}

pub async fn handle_healthz(State(state): State<Arc<AppState>>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || store.fetch_catalog_summary()).await {
        Ok(Ok(summary)) => Json(serde_json::json!({
            "status": "ok",
            "torrents": summary.total_torrents,
            "groups": summary.group_count,
        }))
        .into_response(),
        Ok(Err(e)) => {
            error!(error = %e, "healthz DB check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "status": "error" })),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "error" })),
        )
            .into_response(),
    }
}

fn content_type_for(path: &str) -> &'static str {
    if path.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".md") || path.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn render_template<T: Template>(tmpl: T) -> Response {
    match tmpl.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => internal_error("rendering HTML template", e.into()),
    }
}

fn internal_error(ctx: &str, err: anyhow::Error) -> Response {
    error!(context = ctx, error = %err, "internal server error");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
