use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rusqlite::Connection;
use tempfile::TempDir;
use tower::ServiceExt;

use annas_torrent_mirror::db::SqliteStore;
use annas_torrent_mirror::ingest::{build_http_client, ingest_json_feed, ingest_torrent_directory};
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
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("f_1582000.torrent"));
    assert!(html.contains("/assets/js/chart.umd.js"));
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

    // 7. Embedded Chart.js asset is served cleanly offline.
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
