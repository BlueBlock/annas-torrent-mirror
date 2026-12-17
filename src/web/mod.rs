pub mod export;
pub mod handlers;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::{self, HeaderName};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use rust_embed::Embed;
use tower_http::compression::CompressionLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::db::SqliteStore;

/// Maximum accepted HTTP request body size (64 KiB) to prevent memory exhaustion on POST forms.
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;

const CSP_HEADER: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'self'; form-action 'self'";
const PERMISSIONS_POLICY_HEADER: &str =
    "camera=(), microphone=(), geolocation=(), interest-cohort=()";

#[derive(Embed)]
#[folder = "assets/"]
pub struct EmbeddedAssets;

pub struct AppState {
    pub store: SqliteStore,
    pub mirror_torrents: bool,
    pub torrents_dir: PathBuf,
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(PERMISSIONS_POLICY_HEADER),
    );
    resp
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
        .layer(middleware::from_fn(security_headers))
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
