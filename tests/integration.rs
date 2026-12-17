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
