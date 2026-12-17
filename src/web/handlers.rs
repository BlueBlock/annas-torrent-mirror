use std::sync::Arc;

use askama::Template;
use axum::Json;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use tracing::error;

use crate::models::{
    CatalogSummary, GroupData, TorrentView, extract_trackers_from_magnet, format_data_size,
    normalize_btih,
};
use crate::web::export::{safe_json_for_script, to_txt, to_xml};
use crate::web::{AppState, EmbeddedAssets};

const PREVIEW_LIMIT: usize = 20;

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate {
    summary: CatalogSummary,
    total_size_formatted: String,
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
    #[serde(rename = "maxTB")]
    pub max_tb: f64,
    #[serde(rename = "listType", default = "default_list_type")]
    pub list_type: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default)]
    pub group: String,
    #[serde(rename = "includeZeroSeeders", default)]
    pub include_zero_seeders: Option<String>,
}

fn default_list_type() -> String {
    "magnet".to_string()
}

fn default_format() -> String {
    "json".to_string()
}

pub async fn handle_index(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> Response {
    let store = state.store.clone();
    let search = params.q.clone();

    let loaded = tokio::task::spawn_blocking(move || {
        let summary = store.fetch_catalog_summary()?;
        let groups = store.fetch_grouped_torrents(PREVIEW_LIMIT, Some(&search))?;
        Ok::<_, anyhow::Error>((summary, groups))
    })
    .await;

    match loaded {
        Ok(Ok((summary, groups))) => {
            let total_size_formatted = format_data_size(summary.total_data_bytes);
            let tmpl = IndexTemplate {
                summary,
                total_size_formatted,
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
    match tokio::task::spawn_blocking(move || store.fetch_catalog_summary()).await {
        Ok(Ok(summary)) => Json(summary).into_response(),
        Ok(Err(e)) => internal_error("fetching catalog summary", e),
        Err(e) => internal_error("joining summary task", e.into()),
    }
}

pub async fn handle_generate_list(
    State(state): State<Arc<AppState>>,
    Form(form): Form<GenerateListForm>,
) -> Response {
    if !form.max_tb.is_finite() || form.max_tb <= 0.0 || form.max_tb > 10_000.0 {
        return (StatusCode::BAD_REQUEST, "maxTB must be a positive number").into_response();
    }

    let store = state.store.clone();
    let list_type = form.list_type.clone();
    let format = form.format.clone();
    let group_filter = if form.group.trim().is_empty() {
        None
    } else {
        Some(form.group.clone())
    };
    let include_zero = form
        .include_zero_seeders
        .as_deref()
        .is_some_and(|v| v == "true" || v == "1" || v == "on");
    let mirror_torrents = state.mirror_torrents;

    let generated = tokio::task::spawn_blocking(move || {
        store.generate_torrent_list(
            form.max_tb,
            &list_type,
            group_filter.as_deref(),
            include_zero,
            mirror_torrents,
        )
    })
    .await;

    let entries = match generated {
        Ok(Ok(entries)) => entries,
        Ok(Err(e)) => return internal_error("generating torrent list", e),
        Err(e) => return internal_error("joining generator task", e.into()),
    };

    match format.to_ascii_lowercase().as_str() {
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
        _ => Json(entries).into_response(),
    }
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
