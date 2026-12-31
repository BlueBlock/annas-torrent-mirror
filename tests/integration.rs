use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use rusqlite::Connection;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use annas_torrent_mirror::db::SqliteStore;
use annas_torrent_mirror::ingest::bencode::parse_torrent_file;
use annas_torrent_mirror::ingest::{build_http_client, ingest_json_feed, ingest_torrent_directory};
use annas_torrent_mirror::pack::{PackOptions, pack_seeding_torrents};
use annas_torrent_mirror::web::{AppState, build_router};

#[tokio::test]
async fn in_place_legacy_db_migration_and_http_routes() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("torrents.db");

    // Create a genuine legacy v0 Go-era database with exact legacy schema & Go timestamp format.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE torrents (
                btih TEXT PRIMARY KEY,
                url TEXT,
                top_level_group_name TEXT,
                group_name TEXT,
                display_name TEXT,
                added_to_torrents_list DATETIME,
                is_metadata INTEGER,
                magnet_link TEXT,
                torrent_size INTEGER,
                num_files INTEGER,
                data_size INTEGER,
                aa_currently_seeding INTEGER,
                obsolete INTEGER,
                embargo INTEGER,
                seeders INTEGER,
                leechers INTEGER,
                completed INTEGER,
                stats_scraped_at DATETIME,
                partially_broken INTEGER
            );
            CREATE TABLE torrent_updates (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                btih TEXT,
                seeders INTEGER,
                leechers INTEGER,
                completed INTEGER,
                stats_scraped_at DATETIME,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE daily_seeder_stats (
                date DATE PRIMARY KEY,
                low_seeders_tb FLOAT,
                medium_seeders_tb FLOAT,
                high_seeders_tb FLOAT
            );
            INSERT INTO torrents VALUES (
                '12c4dac26e6642fabb9b06a38a404ce302b60e5d',
                'https://example.org/f_1582000.torrent',
                'external',
                'libgen_rs_fic',
                'f_1582000.torrent',
                '2023-12-21',
                0,
                'magnet:?xt=urn:btih:12c4dac26e6642fabb9b06a38a404ce302b60e5d&dn=f_1582000.torrent&tr=udp://tracker.opentrackr.org:1337/announce',
                71592,
                1000,
                671937021,
                1,
                0,
                0,
                7,
                2,
                36,
                '2024-08-20 18:23:21.9950108+07:00',
                0
            );
            INSERT INTO torrent_updates (btih, seeders, leechers, completed, stats_scraped_at)
            VALUES ('12c4dac26e6642fabb9b06a38a404ce302b60e5d', 7, 2, 36, '2024-08-20 18:23:21.9950108+07:00');
            INSERT INTO daily_seeder_stats VALUES ('2024-08-20', 508.1, 281.0, 12.3);
            "#,
        )
        .unwrap();
    }

    // Opening with SqliteStore migrates in-place automatically.
    let store = SqliteStore::open(&db_path).unwrap();
    let state = Arc::new(AppState {
        store: store.clone(),
        mirror_torrents: false,
        torrents_dir: tmp.path().join("assets").join("torrents"),
    });
    let app = build_router(state);

    // 1. Index renders HTML with zero external CDN links.
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("SAMEORIGIN")
    );
    assert_eq!(
        resp.headers()
            .get("referrer-policy")
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert!(
        resp.headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("default-src 'self'"))
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("f_1582000.torrent"));
    assert!(html.contains("/assets/js/chart.umd.js"));
    assert!(html.contains("/assets/js/ui.js"));
    assert!(html.contains(r#"data-set-theme="console""#));
    assert!(html.contains(r#"data-set-theme="archive""#));
    assert!(!html.contains("jsdelivr.net"));

    // 2. Unknown routes return 404 (not catch-all root).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/robots.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // 3. Stats detail page & history.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/stats/12c4dac26e6642fabb9b06a38a404ce302b60e5d")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("SAMEORIGIN")
    );
    assert_eq!(
        resp.headers()
            .get("referrer-policy")
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert!(
        resp.headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("default-src 'self'"))
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let stats_html = String::from_utf8(body.to_vec()).unwrap();
    assert!(stats_html.contains("2024-08-20"));

    // 4. Both /seeder-stats and /seeder-stats/ return JSON array.
    for uri in ["/seeder-stats", "/seeder-stats/"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(val.is_array());
        assert_eq!(val.as_array().unwrap().len(), 1);
    }

    // 5. /json returns migrated torrent list.
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("SAMEORIGIN")
    );
    assert_eq!(
        resp.headers()
            .get("referrer-policy")
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert!(
        resp.headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("default-src 'self'"))
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 1);

    // 6. POST /generate-torrent-list works for json, xml, and txt.
    for (fmt, expected_ct) in [
        ("json", "application/json"),
        ("xml", "application/xml"),
        ("txt", "text/plain"),
    ] {
        let form = format!("maxTB=1.0&listType=both&format={fmt}");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/generate-torrent-list")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            ct.starts_with(expected_ct),
            "expected {expected_ct}, got {ct}"
        );
    }

    // 7. Embedded Chart.js and UI switcher assets are served cleanly offline.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/js/chart.umd.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let js_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(js_bytes.len() > 100_000);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/js/ui.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ui_js = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&ui_js).contains("atm:themechange"));

    // 8. Healthz returns ok.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn ingests_local_json_feed_and_torrent_directory() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("torrents.db");
    let store = SqliteStore::open(&db_path).unwrap();
    let client = build_http_client().unwrap();

    // Write a local JSON feed.
    let json_path = tmp.path().join("snapshot.json");
    std::fs::write(
        &json_path,
        br#"[{"btih":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","display_name":"from_json.torrent","group_name":"aa_derived","top_level_group_name":"managed_by_aa","data_size":2048,"seeders":3}]"#,
    )
    .unwrap();

    let s1 = ingest_json_feed(
        &client,
        &store,
        json_path.to_str().unwrap(),
        Some("snapshot-2026"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(s1.torrents_upserted, 1);

    // Write a local .torrent file into a drop-in directory.
    let drop_dir = tmp.path().join("new_torrents");
    std::fs::create_dir_all(&drop_dir).unwrap();
    std::fs::write(
        drop_dir.join("brand_new.torrent"),
        b"d8:announce42:udp://tracker.opentrackr.org:1337/announce4:infod6:lengthi4096e4:name13:brand_new.bin12:piece lengthi16384e6:pieces20:01234567890123456789ee",
    )
    .unwrap();

    let mirror_dir = tmp.path().join("assets").join("torrents");
    let s2 = ingest_torrent_directory(
        &store,
        &drop_dir,
        "community",
        "new_releases",
        Some("drop-in"),
        Some(&mirror_dir),
    )
    .await
    .unwrap();
    assert_eq!(s2.torrents_upserted, 1);
    assert_eq!(s2.files_mirrored, 1);

    let summary = store.fetch_catalog_summary().unwrap();
    assert_eq!(summary.total_torrents, 2);
    assert_eq!(summary.group_count, 2);
}

#[tokio::test]
async fn dyn_generate_torrents_and_zip_bundle_export() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("torrents.db");
    let mirror_dir = tmp.path().join("assets").join("torrents");
    std::fs::create_dir_all(&mirror_dir).unwrap();
    let store = SqliteStore::open(&db_path).unwrap();

    let raw_torrent = b"d8:announce42:udp://tracker.opentrackr.org:1337/announce4:infod6:lengthi1048576e4:name16:../../evil:name!12:piece lengthi16384e6:pieces20:01234567890123456789ee";
    let mut torrent =
        parse_torrent_file(raw_torrent, "fallback.torrent", "top", "grp", "test").unwrap();
    torrent.seeders = 2;
    let btih = torrent.btih.clone();
    std::fs::write(mirror_dir.join(format!("{btih}.torrent")), raw_torrent).unwrap();
    store.upsert_torrents(&[torrent]).unwrap();

    // 1. With mirror_torrents=true, /dyn/generate_torrents returns absolute URL + sanitized display_name + torrent_size.
    let app = build_router(Arc::new(AppState {
        store: store.clone(),
        mirror_torrents: true,
        torrents_dir: mirror_dir.clone(),
    }));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dyn/generate_torrents?max_tb=&format=json")
                .header("host", "mirror.local:8080")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("SAMEORIGIN")
    );
    assert_eq!(
        resp.headers()
            .get("referrer-policy")
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert!(
        resp.headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("default-src 'self'"))
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let arr: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(
        arr[0]["url"].as_str().unwrap(),
        format!("https://mirror.local:8080/assets/torrents/{btih}.torrent")
    );
    assert_eq!(
        arr[0]["display_name"].as_str().unwrap(),
        "evil_name!.torrent"
    );
    assert_eq!(
        arr[0]["torrent_size"].as_i64().unwrap(),
        raw_torrent.len() as i64
    );

    // 2. POST /generate-torrent-list with blank maxTB and format=zip returns a valid ZIP bundle.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/generate-torrent-list")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("maxTB=&listType=torrent&format=zip"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "application/zip"
    );
    assert!(
        resp.headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .contains(".zip")
    );
    let zip_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&zip_bytes[0..4], b"PK\x03\x04");
    assert!(
        zip_bytes
            .windows(raw_torrent.len())
            .any(|w| w == raw_torrent)
    );

    // 3. Invalid max_tb returns 400.
    let bad = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dyn/generate_torrents?max_tb=-5&format=json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // 4. format=zip when mirror_torrents=false returns 400.
    let no_mirror_app = build_router(Arc::new(AppState {
        store,
        mirror_torrents: false,
        torrents_dir: mirror_dir,
    }));
    let resp = no_mirror_app
        .oneshot(
            Request::builder()
                .uri("/dyn/generate_torrents?format=zip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn feed_failover_selects_first_operational_mirror() {
    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(&tmp.path().join("torrents.db")).unwrap();
    let client = build_http_client().unwrap();

    // Start a mock HTTP server simulating a dead mirror (503) and a mirror that rejects HEAD (405)
    // but serves valid JSON on GET.
    let mock_router = Router::new()
        .route(
            "/dead.json",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .route(
            "/no-head.json",
            axum::routing::on(axum::routing::MethodFilter::GET, || async {
                r#"[{"btih":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","display_name":"mirror_ok.torrent","group_name":"aa","top_level_group_name":"managed","data_size":4096,"seeders":2}]"#
            })
            .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let failover_spec = format!("http://{addr}/dead.json|http://{addr}/no-head.json");
    let summary = ingest_json_feed(&client, &store, &failover_spec, None, None)
        .await
        .unwrap();
    assert_eq!(summary.torrents_upserted, 1);

    // Also test failover from a dead HTTP mirror to a local JSON backup file.
    let local_backup = tmp.path().join("backup.json");
    std::fs::write(
        &local_backup,
        br#"[{"btih":"cccccccccccccccccccccccccccccccccccccccc","display_name":"local_backup.torrent","group_name":"aa","top_level_group_name":"managed","data_size":8192,"seeders":1}]"#,
    )
    .unwrap();
    let hybrid_spec = format!("http://{addr}/dead.json|{}", local_backup.display());
    let summary2 = ingest_json_feed(&client, &store, &hybrid_spec, None, None)
        .await
        .unwrap();
    assert_eq!(summary2.torrents_upserted, 1);
    assert_eq!(store.fetch_catalog_summary().unwrap().total_torrents, 2);
}

#[tokio::test]
async fn pack_cli_exports_verified_local_and_remote_torrents_and_magnets() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("torrents.db");
    let mirror_dir = tmp.path().join("assets").join("torrents");
    let out_dir = tmp.path().join("watch_folder");
    let magnets_file = tmp.path().join("magnets.txt");
    std::fs::create_dir_all(&mirror_dir).unwrap();

    let store = SqliteStore::open(&db_path).unwrap();
    let client = build_http_client().unwrap();

    let local_bytes: &'static [u8] = b"d4:infod6:lengthi1024e4:name13:local_one.bin12:piece lengthi16384e6:pieces20:11111111111111111111ee";
    let remote_bytes: &'static [u8] = b"d4:infod6:lengthi2048e4:name14:remote_two.bin12:piece lengthi16384e6:pieces20:22222222222222222222ee";
    let wrong_bytes: &'static [u8] = b"d4:infod6:lengthi4096e4:name12:tampered.bin12:piece lengthi16384e6:pieces20:33333333333333333333ee";

    let mut t_local =
        parse_torrent_file(local_bytes, "local_one.torrent", "top", "g", "src").unwrap();
    t_local.seeders = 1;
    std::fs::write(
        mirror_dir.join(format!("{}.torrent", t_local.btih)),
        local_bytes,
    )
    .unwrap();

    let mock_router = Router::new()
        .route("/valid.torrent", get(move || async move { remote_bytes }))
        .route("/tampered.torrent", get(move || async move { wrong_bytes }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let mut t_remote =
        parse_torrent_file(remote_bytes, "remote_two.torrent", "top", "g", "src").unwrap();
    t_remote.seeders = 2;
    t_remote.url = format!("http://{addr}/valid.torrent");

    let mut t_tampered =
        parse_torrent_file(remote_bytes, "bad_hash.torrent", "top", "g", "src").unwrap();
    // Claim a different infohash than what /tampered.torrent actually hashes to.
    t_tampered.btih = "dddddddddddddddddddddddddddddddddddddddd".to_string();
    t_tampered.display_name = "tampered_claim.torrent".to_string();
    t_tampered.seeders = 3;
    t_tampered.url = format!("http://{addr}/tampered.torrent");

    store
        .upsert_torrents(&[t_local, t_remote, t_tampered])
        .unwrap();

    let opts = PackOptions {
        out_dir: out_dir.clone(),
        mirror_dir: mirror_dir.clone(),
        max_tb: None,
        group: None,
        include_zero_seeders: false,
        priority: annas_torrent_mirror::models::PriorityMode::Seeders,
        local_only: false,
        write_magnets: Some(magnets_file.clone()),
        concurrency: 2,
        dry_run: false,
    };

    let s1 = pack_seeding_torrents(&client, &store, &opts).await.unwrap();
    assert_eq!(s1.selected, 3);
    assert_eq!(s1.copied_local, 1);
    assert_eq!(s1.downloaded, 1);
    assert_eq!(s1.missing_or_failed, 1);
    assert_eq!(s1.magnets_written, 3);
    assert!(out_dir.join("local_one.bin.torrent").exists());
    assert!(out_dir.join("remote_two.bin.torrent").exists());
    assert!(!out_dir.join("tampered_claim.torrent").exists());

    let magnets_txt = std::fs::read_to_string(&magnets_file).unwrap();
    assert_eq!(magnets_txt.lines().count(), 3);

    // Re-running is idempotent and skips already-materialized files.
    let s2 = pack_seeding_torrents(&client, &store, &opts).await.unwrap();
    assert_eq!(s2.skipped_existing, 2);
    assert_eq!(s2.copied_local, 0);
    assert_eq!(s2.downloaded, 0);
    assert_eq!(s2.missing_or_failed, 1);
}

#[tokio::test]
async fn structured_discovery_deduplicates_wayback_github_ia_and_peer() {
    use annas_torrent_mirror::discover::{DiscoverOptions, DiscoveryEndpoints, run_discovery_pass};
    use axum::http::{HeaderMap, HeaderValue, header};

    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(&tmp.path().join("torrents.db")).unwrap();
    let mirror_dir = tmp.path().join("assets").join("torrents");
    let client = build_http_client().unwrap();

    let ia_torrent: &'static [u8] = b"d8:announce42:udp://tracker.opentrackr.org:1337/announce4:infod6:lengthi8192e4:name11:ia_book.pdf12:piece lengthi16384e6:pieces20:01234567890123456789ee";

    // Bind first so handlers know the mock server's own address.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let base_gh = base.clone();

    let mock_router = Router::new()
        // Wayback CDX: newest timestamp redirects (302), older timestamp is direct 200.
        .route(
            "/cdx/search/cdx",
            get(|| async {
                r#"[
                    ["urlkey","timestamp","original","mimetype","statuscode","digest","length"],
                    ["gl,aa)/dyn/torrents.json","20261017010206","https://annas-archive.gl/dyn/torrents.json","text/json","200","DIGEST_OCT","100"],
                    ["gl,aa)/dyn/torrents.json","20261210013814","https://annas-archive.gl/dyn/torrents.json","text/json","200","DIGEST_DEC","100"]
                ]"#
            }),
        )
        .route(
            "/web/20261210013814id_/https://annas-archive.gl/dyn/torrents.json",
            axum::routing::head(|| async { StatusCode::FOUND }),
        )
        .route(
            "/web/20261017010206id_/https://annas-archive.gl/dyn/torrents.json",
            axum::routing::get(|| async {
                r#"[{"btih":"1111111111111111111111111111111111111111","display_name":"from_wayback.torrent","group_name":"aa_wb","top_level_group_name":"managed","data_size":1024,"seeders":5}]"#
            })
            .head(|| async { StatusCode::OK }),
        )
        // GitHub Release latest API + asset download
        .route(
            "/repos/community/catalog/releases/latest",
            get(move |headers: HeaderMap| {
                let b = base_gh.clone();
                async move {
                    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some("\"gh-v1\"") {
                        return (StatusCode::NOT_MODIFIED, HeaderMap::new(), String::new());
                    }
                    let mut h = HeaderMap::new();
                    h.insert(header::ETAG, HeaderValue::from_static("\"gh-v1\""));
                    let body = format!(
                        r#"{{"tag_name":"v1.0","assets":[{{"name":"torrents.json","browser_download_url":"{b}/gh-asset/torrents.json","size":200}}]}}"#
                    );
                    (StatusCode::OK, h, body)
                }
            }),
        )
        .route(
            "/gh-asset/torrents.json",
            get(|| async {
                r#"[{"btih":"2222222222222222222222222222222222222222","display_name":"from_github.torrent","group_name":"aa_gh","top_level_group_name":"community","data_size":2048,"seeders":3}]"#
            }),
        )
        // Internet Archive item metadata + .torrent download
        .route(
            "/metadata/aa-item-2026",
            get(|| async {
                r#"{"item_last_updated":1766000000,"files":[{"name":"ia_book.torrent","size":"200"}]}"#
            }),
        )
        .route(
            "/download/aa-item-2026/ia_book.torrent",
            get(move || async move { ia_torrent }),
        )
        // Federated peer /json with ETag
        .route(
            "/peer/json",
            get(|headers: HeaderMap| async move {
                if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some("\"peer-v1\"") {
                    return (StatusCode::NOT_MODIFIED, HeaderMap::new(), String::new());
                }
                let mut h = HeaderMap::new();
                h.insert(header::ETAG, HeaderValue::from_static("\"peer-v1\""));
                let body = r#"[{"btih":"3333333333333333333333333333333333333333","display_name":"from_peer.torrent","group_name":"aa_peer","top_level_group_name":"federated","data_size":4096,"seeders":9}]"#.to_string();
                (StatusCode::OK, h, body)
            }),
        );

    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let sources = vec![
        "wayback:annas-archive.gl/dyn/torrents.json".to_string(),
        "github:community/catalog".to_string(),
        "ia:aa-item-2026".to_string(),
        format!("peer:{base}/peer/json"),
    ];
    let opts = DiscoverOptions {
        default_top_group: "community_discovered".into(),
        default_group: "discovered".into(),
        dry_run: false,
        mirror_torrents_dir: Some(mirror_dir.clone()),
        endpoints: DiscoveryEndpoints {
            wayback_base: base.clone(),
            github_api_base: base.clone(),
            github_raw_base: base.clone(),
            ia_base: base.clone(),
        },
    };

    // Pass 1: all 4 sources ingest cleanly.
    let s1 = run_discovery_pass(&client, &store, &sources, &opts)
        .await
        .unwrap();
    assert_eq!(s1.sources_checked, 4);
    assert_eq!(s1.sources_updated, 4);
    assert_eq!(s1.sources_failed, 0);
    assert_eq!(s1.torrents_upserted, 4);
    assert_eq!(s1.torrent_files_mirrored, 1);

    let summary = store.fetch_catalog_summary().unwrap();
    assert_eq!(summary.total_torrents, 4);

    // Pass 2: all 4 sources short-circuit via persisted digests/ETags.
    let s2 = run_discovery_pass(&client, &store, &sources, &opts)
        .await
        .unwrap();
    assert_eq!(s2.sources_checked, 4);
    assert_eq!(s2.sources_unchanged, 4);
    assert_eq!(s2.sources_updated, 0);
    assert_eq!(s2.torrents_upserted, 0);
}

#[tokio::test]
async fn bep9_metadata_materializer_fetches_verifies_and_caches_torrent() {
    use annas_torrent_mirror::ingest::bencode::{compute_infohash, decode};
    use annas_torrent_mirror::metadata::{MetadataFetchOptions, fetch_missing_metadata};
    use annas_torrent_mirror::models::Torrent;
    use sha1::{Digest, Sha1};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UdpSocket;

    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(&tmp.path().join("torrents.db")).unwrap();
    let mirror_dir = tmp.path().join("assets").join("torrents");
    let client = build_http_client().unwrap();

    let info_bytes = b"d6:lengthi65536e4:name13:bep9_book.pdf12:piece lengthi16384e6:pieces20:01234567890123456789e".to_vec();
    let mut hasher = Sha1::new();
    hasher.update(&info_bytes);
    let btih = hex::encode(hasher.finalize());

    // 1. Spawn mock BEP 9 TCP peer serving `info_bytes`.
    let peer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer_listener.local_addr().unwrap();
    let peer_info = info_bytes.clone();
    tokio::spawn(async move {
        let (mut sock, _) = peer_listener.accept().await.unwrap();
        let mut hs = [0u8; 68];
        sock.read_exact(&mut hs).await.unwrap();
        let mut reply_hs = [0u8; 68];
        reply_hs[0] = 19;
        reply_hs[1..20].copy_from_slice(b"BitTorrent protocol");
        reply_hs[25] = 0x10;
        reply_hs[28..48].copy_from_slice(&hs[28..48]);
        reply_hs[48..68].copy_from_slice(b"-MK0001-999999999999");
        sock.write_all(&reply_hs).await.unwrap();

        // Read client BEP 10 handshake
        let mut lbuf = [0u8; 4];
        sock.read_exact(&mut lbuf).await.unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(lbuf) as usize];
        sock.read_exact(&mut body).await.unwrap();

        // Send peer BEP 10 handshake
        let ext_hs = format!(
            "d1:md11:ut_metadatai5ee13:metadata_sizei{}ee",
            peer_info.len()
        );
        let mut frame = Vec::new();
        frame.extend_from_slice(&((2 + ext_hs.len()) as u32).to_be_bytes());
        frame.push(20);
        frame.push(0);
        frame.extend_from_slice(ext_hs.as_bytes());
        sock.write_all(&frame).await.unwrap();

        // Read metadata piece 0 request & reply with data
        sock.read_exact(&mut lbuf).await.unwrap();
        let mut req_body = vec![0u8; u32::from_be_bytes(lbuf) as usize];
        sock.read_exact(&mut req_body).await.unwrap();
        let req_val = decode(&req_body[2..]).unwrap();
        assert_eq!(
            req_val
                .as_dict()
                .unwrap()
                .get(b"piece".as_slice())
                .unwrap()
                .as_int(),
            Some(0)
        );

        let mut payload = format!(
            "d8:msg_typei1e5:piecei0e10:total_sizei{}ee",
            peer_info.len()
        )
        .into_bytes();
        payload.extend_from_slice(&peer_info);
        let mut resp = Vec::new();
        resp.extend_from_slice(&((2 + payload.len()) as u32).to_be_bytes());
        resp.push(20);
        resp.push(1);
        resp.extend_from_slice(&payload);
        sock.write_all(&resp).await.unwrap();
    });

    // 2. Spawn mock BEP 15 UDP tracker pointing to our mock TCP peer.
    let udp_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let tracker_addr = udp_server.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 256];
        let (_, from) = udp_server.recv_from(&mut buf).await.unwrap();
        let mut c_resp = [0u8; 16];
        c_resp[0..4].copy_from_slice(&0u32.to_be_bytes());
        c_resp[4..8].copy_from_slice(&buf[12..16]);
        c_resp[8..16].copy_from_slice(&0x5566_7788_1122_3344u64.to_be_bytes());
        udp_server.send_to(&c_resp, from).await.unwrap();

        let (_, from) = udp_server.recv_from(&mut buf).await.unwrap();
        let mut a_resp = Vec::new();
        a_resp.extend_from_slice(&1u32.to_be_bytes());
        a_resp.extend_from_slice(&buf[12..16]);
        a_resp.extend_from_slice(&1800u32.to_be_bytes());
        a_resp.extend_from_slice(&0u32.to_be_bytes());
        a_resp.extend_from_slice(&3u32.to_be_bytes());
        a_resp.extend_from_slice(&[127, 0, 0, 1]);
        a_resp.extend_from_slice(&peer_addr.port().to_be_bytes());
        udp_server.send_to(&a_resp, from).await.unwrap();
    });

    let tracker_url = format!("udp://{tracker_addr}/announce");
    store
        .upsert_torrents(&[Torrent {
            url: String::new(),
            top_level_group_name: "managed".into(),
            group_name: "aa_books".into(),
            display_name: "bep9_book.pdf.torrent".into(),
            added_to_torrents_list_at: "2026-12-17".into(),
            is_metadata: false,
            btih: btih.clone(),
            magnet_link: format!("magnet:?xt=urn:btih:{btih}&tr={tracker_url}"),
            torrent_size: 0,
            num_files: 1,
            data_size: 65536,
            aa_currently_seeding: false,
            obsolete: false,
            embargo: false,
            seeders: 3,
            prev_seeders: None,
            leechers: 0,
            completed: 10,
            stats_scraped_at: String::new(),
            partially_broken: false,
            source: "test".into(),
            trackers: vec![tracker_url],
        }])
        .unwrap();

    let opts = MetadataFetchOptions {
        limit: 10,
        concurrency: 2,
        group: None,
        fallback_trackers: vec![],
        dht_enabled: false,
        dht_bootstrap: vec![],
    };

    // Pass 1 materializes and verifies the .torrent file.
    let s1 = fetch_missing_metadata(&store, &client, &mirror_dir, &opts)
        .await
        .unwrap();
    assert_eq!(s1.candidates, 1);
    assert_eq!(s1.fetched, 1);
    assert_eq!(s1.failed, 0);

    let saved = std::fs::read(mirror_dir.join(format!("{btih}.torrent"))).unwrap();
    assert_eq!(compute_infohash(&saved).unwrap(), btih);

    // Pass 2 skips the already-materialized file.
    let s2 = fetch_missing_metadata(&store, &client, &mirror_dir, &opts)
        .await
        .unwrap();
    assert_eq!(s2.candidates, 0);
    assert_eq!(s2.skipped_existing, 1);
}

#[tokio::test]
async fn api_stats_and_index_expose_mirror_coverage_and_discovery_state() {
    use annas_torrent_mirror::models::Torrent;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("torrents.db");
    let torrents_dir = tmp.path().join("assets").join("torrents");
    std::fs::create_dir_all(&torrents_dir).unwrap();

    let store = SqliteStore::open(&db_path).unwrap();
    let btih_a = "1111111111111111111111111111111111111111";
    let btih_b = "2222222222222222222222222222222222222222";
    for (btih, name) in [(btih_a, "a.torrent"), (btih_b, "b.torrent")] {
        store
            .upsert_torrents(&[Torrent {
                url: String::new(),
                top_level_group_name: "external".into(),
                group_name: "aa_books".into(),
                display_name: name.into(),
                added_to_torrents_list_at: "2026-12-18".into(),
                is_metadata: false,
                btih: btih.into(),
                magnet_link: format!("magnet:?xt=urn:btih:{btih}"),
                torrent_size: 256,
                num_files: 1,
                data_size: 1024,
                aa_currently_seeding: false,
                obsolete: false,
                embargo: false,
                seeders: 5,
                prev_seeders: None,
                leechers: 1,
                completed: 10,
                stats_scraped_at: String::new(),
                partially_broken: false,
                source: "test".into(),
                trackers: vec![],
            }])
            .unwrap();
    }
    // Materialize one valid BTIH .torrent file and one non-BTIH decoy file (should be ignored).
    std::fs::write(torrents_dir.join(format!("{btih_a}.torrent")), b"dummy").unwrap();
    std::fs::write(torrents_dir.join("not-a-btih.torrent"), b"ignored").unwrap();

    store
        .upsert_discovery_state("wayback:example.org/torrents.json", "", "abc", true, 2)
        .unwrap();

    let state = Arc::new(AppState {
        store,
        mirror_torrents: true,
        torrents_dir,
    });
    let app = build_router(state);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 64)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["active_torrents"], 2);
    assert_eq!(json["mirrored_torrent_files"], 1);
    assert_eq!(json["metadata_coverage_pct"], 50.0);
    assert_eq!(json["mirror_torrents_enabled"], true);
    assert_eq!(
        json["discovery_sources"][0]["source_key"],
        "wayback:example.org/torrents.json"
    );
    assert_eq!(json["discovery_sources"][0]["last_count"], 2);

    let index_resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(index_resp.into_body(), 1024 * 256)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("1 / 2 (50.0%)"));
    assert!(html.contains("wayback:example.org/torrents.json"));
}

#[test]
fn parsers_handle_malformed_corpus_without_panicking() {
    use annas_torrent_mirror::ingest::bencode::{compute_infohash, decode, decode_prefix};
    use annas_torrent_mirror::ingest::json_feed::parse_json_feed;
    use annas_torrent_mirror::metadata::dht::{decode_get_peers_response, parse_compact_nodes};
    use annas_torrent_mirror::metadata::peers::{
        parse_compact_ipv4_peers, parse_http_announce_peers,
    };

    let samples: &[&[u8]] = &[
        b"",
        b"i",
        b"i-e",
        b"i999999999999999999999999999999e",
        b"9999999999999999999999:abc",
        b"d1:a",
        b"d1:a1:be",
        b"l1:ai42e",
        b"d1:rd5:nodes10:shortbytes6:valuesl3:bad1:xee1:t2:ab1:y1:re",
        b"{invalid json",
        b"[{\"btih\": \"../../../etc/passwd\", \"data_size\": -1}]",
        b"\xff\xfe\xfd\x00\x01\x02\x03",
    ];

    for sample in samples {
        let _ = decode(sample);
        let _ = decode_prefix(sample);
        let _ = compute_infohash(sample);
        let _ = parse_torrent_file(sample, "fb", "top", "grp", "src");
        let _ = parse_json_feed(sample, "fuzz");
        let _ = parse_compact_ipv4_peers(sample);
        let _ = parse_http_announce_peers(sample);
        let _ = parse_compact_nodes(sample);
        let _ = decode_get_peers_response(sample, None);
    }
}

#[tokio::test]
async fn triage_badges_and_aa_priority_endpoint_work() {
    use annas_torrent_mirror::config::DEFAULT_FALLBACK_TRACKERS;
    use annas_torrent_mirror::models::{ScrapeResult, Torrent};

    assert_eq!(DEFAULT_FALLBACK_TRACKERS.len(), 5);

    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(&tmp.path().join("torrents.db")).unwrap();
    let btih = "abcdef0123456789abcdef0123456789abcdef01";
    store
        .upsert_torrents(&[Torrent {
            url: String::new(),
            top_level_group_name: "managed_by_aa".into(),
            group_name: "aa_magazines".into(),
            display_name: "bleeding_journal.torrent".into(),
            added_to_torrents_list_at: "2026-04-06".into(),
            is_metadata: false,
            btih: btih.into(),
            magnet_link: format!("magnet:?xt=urn:btih:{btih}"),
            torrent_size: 1024,
            num_files: 10,
            data_size: 1024 * 1024 * 1024,
            aa_currently_seeding: true,
            obsolete: false,
            embargo: false,
            seeders: 2,
            prev_seeders: None,
            leechers: 10,
            completed: 5,
            stats_scraped_at: "2026-12-15T00:00:00Z".into(),
            partially_broken: false,
            source: "ator".into(),
            trackers: vec![],
        }])
        .unwrap();
    store
        .record_scrape_results(&[(
            btih.to_string(),
            ScrapeResult {
                seeders: 0,
                leechers: 60,
                completed: 5,
            },
        )])
        .unwrap();

    let state = Arc::new(AppState {
        store,
        mirror_torrents: false,
        torrents_dir: tmp.path().join("assets").join("torrents"),
    });
    let app = build_router(state);

    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1024 * 256)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("stuck"));
    assert!(html.contains("↓2"));
    assert!(html.contains("1 dropping since last scrape"));
    assert!(html.contains("1 stuck with leechers"));
    assert!(html.contains(r#"value="aa""#));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/dyn/generate_torrents?max_tb=0.05&includeZeroSeeders=true&priority=aa")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["btih"], btih);
}

#[tokio::test]
async fn manycopies_gzip_feed_and_peer_discovery_work() {
    use std::io::Write;

    use axum::http::{HeaderMap, header};
    use flate2::Compression;
    use flate2::write::GzEncoder;

    use annas_torrent_mirror::discover::{DiscoverOptions, run_discovery_pass};

    let payload_json = br#"[
        {
            "hash": "3474b8f53a391ab6a5038201c7ce03504a6ff9c1",
            "name": "duxiu_books.torrent",
            "source": "duxiu",
            "category": "books",
            "listedBytes": 300041959507,
            "historical": false,
            "flagged": false,
            "size": 300041959507,
            "magnet": "magnet:?xt=urn:btih:3474b8f53a391ab6a5038201c7ce03504a6ff9c1",
            "torrent": "https://swarm.manycopies.org/release/torrents/3474b8f53a391ab6a5038201c7ce03504a6ff9c1.torrent"
        },
        {
            "hash": "91b283d7d5c301ddd27b0e7cf8755d264def6db0",
            "name": "manycopies-pmc-02ed59f3d73660892235.zip",
            "source": "pmc",
            "category": "papers",
            "listedBytes": 985078099,
            "historical": false,
            "flagged": false,
            "size": 985078099,
            "magnet": "magnet:?xt=urn:btih:91b283d7d5c301ddd27b0e7cf8755d264def6db0",
            "torrent": "https://swarm.manycopies.org/release/torrents/91b283d7d5c301ddd27b0e7cf8755d264def6db0.torrent",
            "url": "https://swarm.manycopies.org/volumes/manycopies-pmc-02ed59f3d73660892235.zip"
        },
        {
            "hash": "47ac1ce69f07fb667fe364abf2961ffc90d81a64",
            "name": "old_meta.torrent",
            "source": "duxiu",
            "category": "metadata",
            "listedBytes": 10015727486,
            "historical": true,
            "flagged": false,
            "size": null,
            "magnet": "magnet:?xt=urn:btih:47ac1ce69f07fb667fe364abf2961ffc90d81a64"
        },
        {
            "hash": "a26abb4fb5680ddf1a78d24d3ae68ddc271f44b3",
            "name": "Flagged Item",
            "source": "game_candidates",
            "category": "software",
            "listedBytes": 2029999999,
            "historical": false,
            "flagged": true,
            "size": null,
            "magnet": "magnet:?xt=urn:btih:a26abb4fb5680ddf1a78d24d3ae68ddc271f44b3"
        }
    ]"#;

    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(payload_json).unwrap();
    let gz_bytes = Arc::new(enc.finish().unwrap());

    // Serve as `Content-Type: application/gzip` (no Content-Encoding) with ETag support.
    let gz_for_route = gz_bytes.clone();
    let app = Router::new().route(
        "/release/archive-directory.json.gz",
        get(move |headers: HeaderMap| {
            let gz = gz_for_route.clone();
            async move {
                if headers
                    .get(header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    == Some("\"mc-v1\"")
                {
                    return (StatusCode::NOT_MODIFIED, HeaderMap::new(), Vec::new());
                }
                let mut out_headers = HeaderMap::new();
                out_headers.insert(header::CONTENT_TYPE, "application/gzip".parse().unwrap());
                out_headers.insert(header::ETAG, "\"mc-v1\"".parse().unwrap());
                (StatusCode::OK, out_headers, (*gz).clone())
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(&tmp.path().join("torrents.db")).unwrap();
    let client = build_http_client().unwrap();
    let peer_source = format!("peer:http://{addr}/release/archive-directory.json.gz");

    // Pass 1: discovers and ingests all 4 entries from gzipped Many Copies directory.
    let pass1 = run_discovery_pass(
        &client,
        &store,
        std::slice::from_ref(&peer_source),
        &DiscoverOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(pass1.sources_updated, 1);
    assert_eq!(pass1.torrents_upserted, 4);

    // Pass 2: ETag 304 skips re-ingestion cleanly.
    let pass2 = run_discovery_pass(
        &client,
        &store,
        std::slice::from_ref(&peer_source),
        &DiscoverOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(pass2.sources_unchanged, 1);
    assert_eq!(pass2.sources_updated, 0);

    // Summary counts only the 2 non-historical, non-flagged torrents as active.
    let summary = store.fetch_catalog_summary().unwrap();
    assert_eq!(summary.total_torrents, 4);
    assert_eq!(summary.active_torrents, 2);

    // Verify PMC entry keeps `.torrent` URL (not payload `.zip` URL) and metadata/flagged flags.
    let pmc = store
        .fetch_torrent_by_btih("91b283d7d5c301ddd27b0e7cf8755d264def6db0")
        .unwrap()
        .unwrap();
    assert_eq!(pmc.top_level_group_name, "papers");
    assert_eq!(pmc.group_name, "pmc");
    assert!(pmc.url.ends_with(".torrent"));
    assert!(!pmc.url.ends_with(".zip"));

    let meta = store
        .fetch_torrent_by_btih("47ac1ce69f07fb667fe364abf2961ffc90d81a64")
        .unwrap()
        .unwrap();
    assert!(meta.is_metadata);
    assert!(meta.obsolete);

    let flagged = store
        .fetch_torrent_by_btih("a26abb4fb5680ddf1a78d24d3ae68ddc271f44b3")
        .unwrap()
        .unwrap();
    assert!(flagged.embargo);

    // Local `.json.gz` file ingestion also works directly.
    let local_gz = tmp.path().join("archive-directory.json.gz");
    std::fs::write(&local_gz, gz_bytes.as_ref()).unwrap();
    let local_store = SqliteStore::open(&tmp.path().join("local.db")).unwrap();
    let local_summary = ingest_json_feed(
        &client,
        &local_store,
        local_gz.to_str().unwrap(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(local_summary.torrents_upserted, 4);

    server.abort();
}
