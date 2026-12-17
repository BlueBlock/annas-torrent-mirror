pub mod export;
pub mod handlers;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};
use rust_embed::Embed;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use crate::db::SqliteStore;

#[derive(Embed)]
#[folder = "assets/"]
pub struct EmbeddedAssets;

pub struct AppState {
    pub store: SqliteStore,
    pub mirror_torrents: bool,
    pub torrents_dir: PathBuf,
}

/// Build the full Axum HTTP router (compatible with legacy routes plus modern API/health endpoints).
pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(handlers::handle_index))
        .route("/full/{group_name}", get(handlers::handle_full_list))
        .route("/stats/{btih}", get(handlers::handle_stats))
        .route("/seeder-stats", get(handlers::handle_seeder_stats))
        .route("/seeder-stats/", get(handlers::handle_seeder_stats))
        .route("/json", get(handlers::handle_json_catalog))
        .route("/api/stats", get(handlers::handle_api_summary))
        .route("/healthz", get(handlers::handle_healthz))
        .route(
            "/generate-torrent-list",
            post(handlers::handle_generate_list),
        )
        .route(
            "/dyn/generate_torrents",
            get(handlers::handle_dyn_generate_torrents),
        )
        .route(
            "/assets/torrents/{filename}",
            get(handlers::handle_mirrored_torrent),
        )
        .route("/assets/{*path}", get(handlers::handle_embedded_asset))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
