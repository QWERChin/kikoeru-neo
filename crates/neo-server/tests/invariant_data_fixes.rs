//! Regression tests for Domain B (Data & Dual-DB Integrity) fixes:
//! - INV-B1-CE: PostgreSQL advisory-locked root mutations use READ COMMITTED
//!   so waiters observe the prior lock holder's committed root state.
//! - INV-B2-CE: Deleting and recreating a stored root with the same ID advances
//!   `source_version` and invalidates stale probe, duration, analysis & listing.
//! - INV-B3-CE: Relocating a stored root clears `listed_at` alongside
//!   `listing_hash` so other roots' scans defer `import_pending` matching.
//! - INV-B4-CE: `U+0000` NUL bytes are rejected with `400 Bad Request`
//!   uniformly on SQLite and PostgreSQL across review, progress & search APIs.
//! - INV-B5-CE: Legacy import refuses out-of-range integers during planning and
//!   verifies DTO integer domains so imported rows never brick API reads (500).
//! - INV-B6-CE: Legacy `--dry-run` detects synthetic `circle_id` and normalized
//!   `t_review` `work_id` PK collisions identically to real import execution.
//! - INV-B7a-CE: `missing/cleanup` promotes `play_progress.track_id` to a
//!   surviving copy and maintains `duplicate_of` deduplication.
//! - INV-B8-CE: `works::page` runs `list` and `count` inside one read snapshot
//!   while preserving the partial-page-1 count-skip optimization.

mod common;

use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use axum::http::{StatusCode, header};
use common::{KEY, Req, app, assert_error};
use neo_db::{
    Db, Location,
    analysis::StoredLoudness,
    media,
    works::{self, Filter, ListQuery, Order, Scope, Sort},
};
use neo_scanner::{NoObserver, Root, scan_root};
use neo_server::{
    cli::ImportArgs,
    http::{AppState, router},
    import,
    token::{Audience, Tokens},
};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;

// ============================================================================
// INV-B1-CE: PostgreSQL READ COMMITTED + pg_advisory_xact_lock serialization
// ============================================================================

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server"]
async fn inv_b1_pg_advisory_lock_sees_prior_committed_root_mutations() {
    use neo_db::roots::{self, StoredRoot};
    use sqlx::{Connection, PgConnection};
    use tokio::time::timeout;

    assert!(neo_db::testing::on_postgres());

    let root = |id: &str, name: &str, path: &str| StoredRoot {
        id: id.to_owned(),
        display_name: name.to_owned(),
        kind: "local".to_owned(),
        settings: json!({ "path": path }).to_string(),
    };

    // Each subcase pauses Tx1 inside COMMIT via a DEFERRABLE INITIALLY DEFERRED
    // constraint trigger while Tx1 holds `pg_advisory_xact_lock(1802396973, 1)`,
    // launches Tx2 on a second `Db` connection so Tx2 blocks on the same lock,
    // then lets Tx1 commit and asserts Tx2 sees Tx1's freshly committed row.
    for case in [
        "insert_then_update",
        "update_then_update",
        "insert_then_insert_dup",
        "insert_then_remove",
    ] {
        let database = neo_db::testing::open().await;
        let Location::Postgres(url) = &database.location else {
            unreachable!()
        };
        let second = Db::open(&database.location).await.unwrap();
        let mut gate = PgConnection::connect(url).await.unwrap();

        if case == "update_then_update" {
            assert!(
                roots::insert_stored(&database.db, &root("r1", "v0", "/v0"), 0)
                    .await
                    .unwrap()
            );
        }

        // Gate ONLY Tx1 (distinguished via a custom session GUC or one-shot
        // trigger table) so Tx2 does not pause inside its own commit!
        neo_db::testing::exec(
            &database.db,
            "CREATE TABLE b1_gate (armed BOOLEAN NOT NULL);
             INSERT INTO b1_gate VALUES (TRUE);
             CREATE FUNCTION pause_first_root_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE
                 should_pause BOOLEAN;
             BEGIN
                 DELETE FROM b1_gate RETURNING armed INTO should_pause;
                 IF COALESCE(should_pause, FALSE) THEN
                     PERFORM pg_advisory_xact_lock(771122334);
                 END IF;
                 RETURN NULL;
             END $$;
             CREATE CONSTRAINT TRIGGER pause_first_root_commit
             AFTER INSERT OR UPDATE OR DELETE ON root_settings
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
             EXECUTE FUNCTION pause_first_root_commit();",
        )
        .await;

        sqlx::query("SELECT pg_advisory_lock(771122334)")
            .execute(&mut gate)
            .await
            .unwrap();

        let db1 = database.db.clone();
        let r_v1 = root("r1", "v1", "/v1");
        let tx1 = tokio::spawn(async move {
            match case {
                "update_then_update" => {
                    assert!(roots::update_stored(&db1, &r_v1, true, 1).await.unwrap());
                }
                _ => {
                    assert!(roots::insert_stored(&db1, &r_v1, 1).await.unwrap());
                }
            }
        });

        // Wait until Tx1 is paused inside COMMIT (holding stored-roots lock).
        timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                     AND classid = 0 AND objid = 771122334 AND NOT granted)",
                )
                .fetch_one(&mut gate)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Tx1 never reached commit gate");

        // Launch Tx2 on `second`; it must block on `pg_advisory_xact_lock(1802396973, 1)`.
        let db2 = second.clone();
        let r_v2 = root("r1", "v2", "/v2");
        let tx2 = tokio::spawn(async move {
            match case {
                "insert_then_update" | "update_then_update" => {
                    let ok = roots::update_stored(&db2, &r_v2, true, 2).await.unwrap();
                    assert!(ok, "{case}: waiter missed Tx1's committed root");
                }
                "insert_then_insert_dup" => {
                    let inserted = roots::insert_stored(&db2, &r_v2, 2).await.unwrap();
                    assert!(
                        !inserted,
                        "{case}: waiter should observe existing row and return Ok(false)"
                    );
                }
                "insert_then_remove" => {
                    let mut tx = db2.begin().await.unwrap();
                    let removed = roots::remove_stored(&mut tx, "r1", 2).await.unwrap();
                    assert!(
                        removed.is_some(),
                        "{case}: waiter missed Tx1's committed root on remove"
                    );
                    tx.commit().await.unwrap();
                }
                _ => unreachable!(),
            }
        });

        // Confirm Tx2 is actively blocked on the stored-roots advisory lock.
        timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                     AND classid = 1802396973 AND objid = 1 AND NOT granted)",
                )
                .fetch_one(&mut gate)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Tx2 never blocked on stored-roots advisory lock");

        // Release Tx1 so it finishes COMMIT, then verify Tx2 succeeds with fresh state.
        sqlx::query("SELECT pg_advisory_unlock(771122334)")
            .execute(&mut gate)
            .await
            .unwrap();
        timeout(Duration::from_secs(5), tx1).await.unwrap().unwrap();
        timeout(Duration::from_secs(5), tx2).await.unwrap().unwrap();

        let stored = roots::list_stored(&second).await.unwrap();
        match case {
            "insert_then_update" | "update_then_update" => {
                assert_eq!(stored.len(), 1, "{case}");
                assert_eq!(stored[0].display_name, "v2", "{case}");
                assert_eq!(stored[0].settings, json!({ "path": "/v2" }).to_string());
            }
            "insert_then_insert_dup" => {
                assert_eq!(stored.len(), 1, "{case}");
                assert_eq!(stored[0].display_name, "v1", "{case}");
            }
            "insert_then_remove" => {
                assert!(stored.is_empty(), "{case}");
            }
            _ => unreachable!(),
        }

        // Verify the write pool's session default isolation stayed SERIALIZABLE.
        let iso: String = sqlx::query_scalar("SHOW default_transaction_isolation")
            .fetch_one(&second.postgres().unwrap().write)
            .await
            .unwrap();
        assert_eq!(iso, "serializable");

        gate.close().await.unwrap();
        second.close().await;
        database.db.close().await;
    }
}

// ============================================================================
// INV-B2-CE: Delete + recreate same root ID invalidates source_version & media
// ============================================================================

#[tokio::test]
async fn inv_b2_delete_and_recreate_stored_root_invalidates_source_version_and_probe() {
    let app = app().await;
    app.user("admin", true).await;
    let token = app.login("admin").await;

    let dir_a = app.data_dir().join("root_dir_a");
    let dir_b = app.data_dir().join("root_dir_b");
    fs::create_dir_all(dir_a.join("RJ01000001")).unwrap();
    fs::create_dir_all(dir_b.join("RJ01000001")).unwrap();
    let file_a = dir_a.join("RJ01000001/01.mp3");
    let file_b = dir_b.join("RJ01000001/01.mp3");
    fs::write(&file_a, b"AAAA-10-BY").unwrap();
    fs::write(&file_b, b"BBBB-10-BY").unwrap();
    // Same mtime and size across dir_a and dir_b.
    let same_time = fs::metadata(&file_a).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&file_b)
        .unwrap()
        .set_modified(same_time)
        .unwrap();

    // 1. Create stored root `r1` pointing at dir_a.
    let (st, body) = app
        .send(Req::post("/api/admin/roots").token(&token).json(json!({
            "id": "r1",
            "display_name": "R1",
            "settings": { "type": "local", "path": dir_a.to_str().unwrap() }
        })))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");

    // 2. Scan `r1` and save derived probe + loudness for dir_a's track.
    let storage_a = app.state.storage("r1").unwrap();
    scan_root(
        &app.db,
        &Root {
            id: "r1",
            storage: storage_a.as_ref(),
            probe_after_scan: true,
            skip_unchanged: false,
        },
        &["r1".into()],
        &NoObserver,
        1000,
    )
    .await
    .unwrap();
    let old_track = media::track_file(&app.db, 1).await.unwrap().unwrap();
    assert_eq!(old_track.source_version, 0);
    media::save_probe(
        &app.db,
        &old_track,
        r#"{"format":"mp3","from":"dir_a"}"#,
        Some(12345),
    )
    .await
    .unwrap();
    neo_db::analysis::save(
        &app.db,
        &old_track,
        old_track.size,
        old_track.mtime,
        StoredLoudness {
            integrated_lufs: Some(-14.0),
            true_peak_dbtp: Some(-1.5),
        },
        1000,
    )
    .await
    .unwrap();

    // 3. Delete `r1`, then recreate `r1` pointing at dir_b.
    let (st_del, _) = app
        .send(Req::delete("/api/admin/roots/r1").token(&token))
        .await;
    assert_eq!(st_del, StatusCode::NO_CONTENT);
    let (st_add, body_add) = app
        .send(Req::post("/api/admin/roots").token(&token).json(json!({
            "id": "r1",
            "display_name": "R1 relocated",
            "settings": { "type": "local", "path": dir_b.to_str().unwrap() }
        })))
        .await;
    assert_eq!(st_add, StatusCode::CREATED, "{body_add}");

    // Immediately after recreate: source_version incremented and derived state cleared.
    let recreated = media::track_file(&app.db, 1).await.unwrap().unwrap();
    assert_eq!(recreated.source_version, 1);
    assert_eq!(recreated.probe, None);
    assert_eq!(recreated.duration_ms, None);
    assert_eq!(
        neo_db::analysis::loudness(&app.db, 1, recreated.size, recreated.mtime, 2000)
            .await
            .unwrap(),
        None
    );
    let (hash, listed_at): (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT listing_hash, listed_at FROM work_locations WHERE root_id = 'r1'")
            .fetch_one(&app.db.sqlite().unwrap().read)
            .await
            .unwrap();
    assert_eq!(hash, None);
    assert_eq!(listed_at, None);

    // Late writebacks carrying the old source_version=0 snapshot are ignored.
    media::save_probe(&app.db, &old_track, r#"{"stale":true}"#, Some(9999))
        .await
        .unwrap();
    neo_db::analysis::save(
        &app.db,
        &old_track,
        old_track.size,
        old_track.mtime,
        StoredLoudness {
            integrated_lufs: Some(-14.0),
            true_peak_dbtp: Some(-1.5),
        },
        2000,
    )
    .await
    .unwrap();

    // 4. Scan `r1` at dir_b: track is restored, re-queued for probe, with no stale data.
    let storage_b = app.state.storage("r1").unwrap();
    let summary = scan_root(
        &app.db,
        &Root {
            id: "r1",
            storage: storage_b.as_ref(),
            probe_after_scan: true,
            skip_unchanged: false,
        },
        &["r1".into()],
        &NoObserver,
        2000,
    )
    .await
    .unwrap();
    assert_eq!(summary.probe, vec![1]);

    let after = media::track_file(&app.db, 1).await.unwrap().unwrap();
    assert_eq!(after.source_version, 1);
    assert_eq!(after.probe, None);
    assert_eq!(after.duration_ms, None);
    assert_eq!(
        neo_db::analysis::loudness(&app.db, 1, after.size, after.mtime, 2000)
            .await
            .unwrap(),
        None
    );
}

// ============================================================================
// INV-B3-CE: Root relocation clears listed_at and defers import_pending match
// ============================================================================

#[tokio::test]
async fn inv_b3_relocate_root_clears_listed_at_and_defers_import_matching() {
    let app = app().await;
    let uid = app.user("admin", true).await;
    let token = app.login("admin").await;

    let r1_old = app.data_dir().join("r1_old");
    let r1_new = app.data_dir().join("r1_new");
    let r2_dir = app.data_dir().join("r2_dir");
    fs::create_dir_all(r1_old.join("RJ01000001")).unwrap();
    fs::create_dir_all(&r1_new).unwrap();
    fs::create_dir_all(r2_dir.join("RJ01000001")).unwrap();
    fs::write(r1_old.join("RJ01000001/01.mp3"), b"old-bytes").unwrap();
    fs::write(r2_dir.join("RJ01000001/02.mp3"), b"r2-other").unwrap();

    for (id, path) in [("r1", &r1_old), ("r2", &r2_dir)] {
        let (st, b) = app
            .send(Req::post("/api/admin/roots").token(&token).json(json!({
                "id": id,
                "display_name": id,
                "settings": { "type": "local", "path": path.to_str().unwrap() }
            })))
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
    }

    let s1 = app.state.storage("r1").unwrap();
    scan_root(
        &app.db,
        &Root {
            id: "r1",
            storage: s1.as_ref(),
            probe_after_scan: false,
            skip_unchanged: false,
        },
        &["r1".into(), "r2".into()],
        &NoObserver,
        1000,
    )
    .await
    .unwrap();

    app.exec(&format!(
        "INSERT INTO work_locations (work_id, root_id, rel_path, display_path, listed_at)
         VALUES (1, 'r2', X'524a3031303030303031', 'RJ01000001', NULL);
         INSERT INTO play_progress (user_id, work_id, track_id, position_ms, updated_at)
         VALUES ({uid}, 1, NULL, 5000, 1000);
         INSERT INTO import_pending (user_id, work_id, source, state)
         VALUES ({uid}, 1, '{{\"item\":{{\"title\":\"01.mp3\",\"subtitle\":\"\"}}}}', 'pending');"
    ))
    .await;

    // Relocate r1 -> r1_new (location_changed = true).
    let (st_upd, b_upd) = app
        .send(Req::put("/api/admin/roots/r1").token(&token).json(json!({
            "display_name": "r1",
            "settings": { "type": "local", "path": r1_new.to_str().unwrap() }
        })))
        .await;
    assert_eq!(st_upd, StatusCode::OK, "{b_upd}");

    let (hash, listed_at): (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT listing_hash, listed_at FROM work_locations WHERE root_id = 'r1'")
            .fetch_one(&app.db.sqlite().unwrap().read)
            .await
            .unwrap();
    assert_eq!(hash, None);
    assert_eq!(listed_at, None);

    // Scanning r2 before r1 is rescanned MUST defer import_pending matching.
    let s2 = app.state.storage("r2").unwrap();
    let summary = scan_root(
        &app.db,
        &Root {
            id: "r2",
            storage: s2.as_ref(),
            probe_after_scan: false,
            skip_unchanged: false,
        },
        &["r1".into(), "r2".into()],
        &NoObserver,
        2000,
    )
    .await
    .unwrap();
    assert_eq!(summary.pending_deferred, 1);
    assert_eq!(summary.pending_matched, 0);

    let (pending_state, track_id): (String, Option<i64>) = sqlx::query_as(
        "SELECT p.state, g.track_id
         FROM import_pending p
         JOIN play_progress g USING (user_id, work_id)
         WHERE p.work_id = 1",
    )
    .fetch_one(&app.db.sqlite().unwrap().read)
    .await
    .unwrap();
    assert_eq!(pending_state, "pending");
    assert_eq!(track_id, None);
}

// ============================================================================
// INV-B4-CE: U+0000 NUL bytes rejected with 400 uniformly across SQLite & PG
// ============================================================================

#[tokio::test]
async fn inv_b4_nul_byte_rejected_in_review_progress_and_works_queries() {
    let app = app().await;
    app.user("admin", true).await;
    app.user("alice", false).await;
    let token = app.login("alice").await;
    app.exec(
        "INSERT INTO roots (id, display_name) VALUES ('lib', 'Lib');
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path)
         VALUES (1, 1, 'lib', X'77', 'w');
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind)
         VALUES (1, 1, 1, X'30312e6d7033', '01.mp3', '01.mp3', 'audio');",
    )
    .await;

    for body in [
        json!({ "rating": 5, "text": "hello\u{0000}world" }),
        json!({ "rating": null, "text": "\u{0000}" }),
        json!({ "rating": 3, "text": " \u{0000} " }),
    ] {
        let (st, err) = app
            .send(Req::put("/api/me/reviews/1").token(&token).json(body))
            .await;
        assert_error(st, &err, StatusCode::BAD_REQUEST, "invalid_request");
    }

    let (st_prog, err_prog) = app
        .send(Req::put("/api/me/progress/1").token(&token).json(json!({
            "track_id": 1,
            "position_ms": 1000,
            "group_path": "mp3\u{0000}dir"
        })))
        .await;
    assert_error(
        st_prog,
        &err_prog,
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );

    let (st_fin, err_fin) = app
        .send(
            Req::post("/api/me/progress/1/finish")
                .token(&token)
                .json(json!({
                    "track_id": 1,
                    "group_path": "mp3\u{0000}dir",
                    "manual": true
                })),
        )
        .await;
    assert_error(st_fin, &err_fin, StatusCode::BAD_REQUEST, "invalid_request");

    for uri in [
        "/api/works?q=hello%00world",
        "/api/works?va=va%001",
        "/api/works?root=lib%00",
    ] {
        let (st, err) = app.send(Req::get(uri).token(&token)).await;
        assert_error(st, &err, StatusCode::BAD_REQUEST, "invalid_request");
    }

    let rev_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reviews")
        .fetch_one(&app.db.sqlite().unwrap().read)
        .await
        .unwrap();
    let prog_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM play_progress")
        .fetch_one(&app.db.sqlite().unwrap().read)
        .await
        .unwrap();
    assert_eq!((rev_count, prog_count), (0, 0));
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server"]
async fn inv_b4_pg_nul_byte_rejected_with_400_matching_sqlite() {
    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use std::net::SocketAddr;
    use tower::ServiceExt;

    assert!(neo_db::testing::on_postgres());
    let database = neo_db::testing::open().await;
    neo_db::testing::exec(
        &database.db,
        "INSERT INTO users (id, name, is_admin, token_version, created_at)
         VALUES (1, 'alice', FALSE, 7, 0);
         INSERT INTO roots (id, display_name) VALUES ('lib', 'Lib');
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path)
         VALUES (1, 1, 'lib', CAST('w' AS BLOB), 'w');
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind)
         VALUES (1, 1, 1, CAST('01.mp3' AS BLOB), '01.mp3', '01.mp3', 'audio');",
    )
    .await;

    let tokens = Tokens::new(KEY);
    let jwt = tokens
        .issue(1, 7, Audience::Api, neo_server::token::now_secs())
        .unwrap()
        .token;
    let state = AppState::new(database.db.clone(), tokens, vec![]);
    state.set_ready();
    let app_router = router(state);

    let send = |method: &str, uri: &str, body: Option<serde_json::Value>| {
        let app_router = app_router.clone();
        let jwt = jwt.clone();
        let method = method.to_owned();
        let uri = uri.to_owned();
        async move {
            let mut b = Request::builder()
                .method(method.as_str())
                .uri(&uri)
                .header(header::AUTHORIZATION, format!("Bearer {jwt}"));
            let req_body = if let Some(json) = body {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            } else {
                Body::empty()
            };
            let mut req = b.body(req_body).unwrap();
            req.extensions_mut()
                .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
            let resp = app_router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            (status, val)
        }
    };

    let (st_rev, err_rev) = send(
        "PUT",
        "/api/me/reviews/1",
        Some(json!({ "rating": 5, "text": "hello\u{0000}world" })),
    )
    .await;
    assert_error(st_rev, &err_rev, StatusCode::BAD_REQUEST, "invalid_request");

    let (st_prog, err_prog) = send(
        "PUT",
        "/api/me/progress/1",
        Some(json!({ "track_id": 1, "position_ms": 1000, "group_path": "mp3\u{0000}dir" })),
    )
    .await;
    assert_error(
        st_prog,
        &err_prog,
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );

    let (st_q, err_q) = send("GET", "/api/works?q=hello%00world", None).await;
    assert_error(st_q, &err_q, StatusCode::BAD_REQUEST, "invalid_request");

    database.db.close().await;
}

// ============================================================================
// INV-B5-CE & INV-B6-CE: Legacy import domain checks & dry-run collision parity
// ============================================================================

const LEGACY_SCHEMA: &str = r#"
CREATE TABLE `knex_migrations` (`id` integer not null primary key autoincrement, `name` varchar(255), `batch` integer, `migration_time` datetime);
CREATE TABLE `t_circle` (`id` integer not null primary key autoincrement, `name` varchar(255) not null);
CREATE TABLE `t_va` (`id` varchar(255), `name` varchar(255) not null, primary key (`id`));
CREATE TABLE `t_tag` (`id` integer not null primary key autoincrement, `name` varchar(255) not null);
CREATE TABLE `t_work` (`id` integer not null primary key autoincrement, `created_at` datetime not null default CURRENT_TIMESTAMP, `updated_at` datetime not null default CURRENT_TIMESTAMP, `root_folder` varchar(255) not null, `dir` varchar(255) not null, `title` varchar(255) not null, `circle_id` integer not null, `nsfw` boolean, `release` varchar(255), `dl_count` integer, `price` integer, `review_count` integer, `rate_count` integer, `rate_average_2dp` float, `rate_count_detail` text, `rank` text, `lyric_status` varchar(255) not null, `original_work_id` bigint not null default '0', `memo` json, `is_custom_meta` integer default '0', foreign key(`circle_id`) references `t_circle`(`id`));
CREATE TABLE `r_tag_work` (`tag_id` integer, `work_id` bigint, primary key (`tag_id`, `work_id`));
CREATE TABLE `r_va_work` (`va_id` varchar(255), `work_id` bigint, primary key (`va_id`, `work_id`));
CREATE TABLE `t_user` (`name` varchar(255) not null, `password` varchar(255) not null, `group` varchar(255) not null, primary key (`name`));
CREATE TABLE `t_review` (`user_name` varchar(255) not null, `work_id` varchar(255) not null, `rating` integer, `review_text` varchar(255), `created_at` datetime not null default CURRENT_TIMESTAMP, `updated_at` datetime not null default CURRENT_TIMESTAMP, `progress` varchar(255), primary key (`user_name`, `work_id`));
CREATE TABLE `t_play_histroy` (`user_name` varchar(255) not null, `work_id` bigint not null, `created_at` datetime not null default CURRENT_TIMESTAMP, `updated_at` datetime not null default CURRENT_TIMESTAMP, `state` json not null, primary key (`user_name`, `work_id`));
CREATE TABLE `t_translate_task` (`id` integer not null primary key autoincrement, `created_at` datetime not null default CURRENT_TIMESTAMP, `updated_at` datetime not null default CURRENT_TIMESTAMP, `work_id` bigint not null default '0', `audio_path` varchar(255) not null default '', `status` integer not null default '0', `worker_name` varchar(255) not null default '', `worker_status` varchar(255) not null default '', `secret` varchar(255) not null default '');
"#;

async fn build_legacy_dir(sql: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let sqlite_dir = dir.path().join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let db_path = sqlite_dir.join("db.sqlite3");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::raw_sql(LEGACY_SCHEMA).execute(&pool).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let src = dir.path().to_owned();
    (dir, src)
}

fn import_args(source: PathBuf, dry_run: bool) -> ImportArgs {
    ImportArgs {
        source,
        db: None,
        covers: None,
        config: None,
        map_paths: vec![],
        accept_guessed: false,
        recover_journal: false,
        dry_run,
        json: false,
        roots: vec!["OldA=olda".into()],
        write_config: None,
        merge: false,
        users: vec![],
    }
}

#[tokio::test]
async fn inv_b5_legacy_import_refuses_out_of_range_integers_and_valid_rows_serve_200() {
    // 1. Each out-of-range integer class is refused in both dry-run and real import.
    let cases = [
        (
            "zero tag id",
            r#"
            INSERT INTO t_circle VALUES (11, 'Circle');
            INSERT INTO t_tag VALUES (0, 'ZeroIdTag');
            INSERT INTO t_user VALUES ('admin', 'x', 'administrator');
            INSERT INTO t_work (id, root_folder, dir, title, circle_id, nsfw, release, rate_count, rate_average_2dp, lyric_status, memo, is_custom_meta)
            VALUES (123456, 'OldA', 'RJ123456', 'W', 11, 0, '2024-01-01', 5, 4.0, '', '{}', 0);
            INSERT INTO r_tag_work VALUES (0, 123456);
            "#,
            "t_tag id=0",
        ),
        (
            "negative rate_count",
            r#"
            INSERT INTO t_circle VALUES (11, 'Circle');
            INSERT INTO t_user VALUES ('admin', 'x', 'administrator');
            INSERT INTO t_work (id, root_folder, dir, title, circle_id, nsfw, release, rate_count, rate_average_2dp, lyric_status, memo, is_custom_meta)
            VALUES (123456, 'OldA', 'RJ123456', 'W', 11, 0, '2024-01-01', -1, 4.0, '', '{}', 0);
            "#,
            "rate_count -1",
        ),
        (
            "position_ms exceeding MAX_SAFE_INTEGER",
            r#"
            INSERT INTO t_circle VALUES (11, 'Circle');
            INSERT INTO t_user VALUES ('admin', 'x', 'administrator');
            INSERT INTO t_work (id, root_folder, dir, title, circle_id, nsfw, release, rate_count, rate_average_2dp, lyric_status, memo, is_custom_meta)
            VALUES (123456, 'OldA', 'RJ123456', 'W', 11, 0, '2024-01-01', 1, 4.0, '', '{}', 0);
            INSERT INTO t_play_histroy (user_name, work_id, state)
            VALUES ('admin', 123456, '{"queue":[{"title":"01.mp3","subtitle":""}],"index":0,"seconds":1000000000000000}');
            "#,
            "safe integer range",
        ),
        (
            "circle id exceeding MAX_SAFE_INTEGER",
            r#"
            INSERT INTO t_circle VALUES (9007199254740992, 'HugeCircle');
            INSERT INTO t_user VALUES ('admin', 'x', 'administrator');
            INSERT INTO t_work (id, root_folder, dir, title, circle_id, nsfw, release, rate_count, rate_average_2dp, lyric_status, memo, is_custom_meta)
            VALUES (123456, 'OldA', 'RJ123456', 'W', 9007199254740992, 0, '2024-01-01', 1, 4.0, '', '{}', 0);
            "#,
            "t_circle id=9007199254740992",
        ),
    ];

    for (label, sql, expected_reason) in cases {
        let (_src_dir, src) = build_legacy_dir(sql).await;
        let mut dry_out = Vec::new();
        let dry_err = import::run(
            &import_args(src.clone(), true),
            None,
            &CancellationToken::new(),
            &mut dry_out,
        )
        .await
        .expect_err(&format!("{label}: dry-run must refuse"));
        let dry_text = String::from_utf8(dry_out).unwrap();
        assert!(
            dry_text.contains(expected_reason),
            "{label}: expected {expected_reason:?} in dry-run output:\n{dry_text} (err: {dry_err:#})"
        );

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("imported");
        let loc = Location::Sqlite(target.join("neo.sqlite3"));
        let mut real_out = Vec::new();
        let real_err = import::run(
            &import_args(src, false),
            Some((&target, &loc)),
            &CancellationToken::new(),
            &mut real_out,
        )
        .await
        .expect_err(&format!("{label}: real import must refuse"));
        assert!(
            format!("{real_err:#}").contains(expected_reason),
            "{label}: expected {expected_reason:?}, got {real_err:#}"
        );
        assert!(!target.exists(), "{label}: refused import created target");
    }

    // 2. Valid integers import cleanly and every core API endpoint serves 200 OK.
    let (_src_dir, src) = build_legacy_dir(
        r#"
        INSERT INTO t_circle VALUES (11, 'Circle');
        INSERT INTO t_tag VALUES (1, 'ValidTag');
        INSERT INTO t_user VALUES ('admin', 'x', 'administrator');
        INSERT INTO t_work (id, root_folder, dir, title, circle_id, nsfw, release, rate_count, rate_average_2dp, lyric_status, memo, is_custom_meta)
        VALUES (123456, 'OldA', 'RJ123456', 'Healthy', 11, 0, '2024-01-01', 42, 4.5, '', '{}', 0);
        INSERT INTO r_tag_work VALUES (1, 123456);
        INSERT INTO t_play_histroy (user_name, work_id, state)
        VALUES ('admin', 123456, '{"queue":[{"title":"01.mp3","subtitle":""}],"index":0,"seconds":123.4}');
        "#,
    )
    .await;
    let target_dir = tempfile::tempdir().unwrap();
    let target = target_dir.path().join("imported");
    let loc = Location::Sqlite(target.join("neo.sqlite3"));
    import::run(
        &import_args(src, false),
        Some((&target, &loc)),
        &CancellationToken::new(),
        &mut Vec::new(),
    )
    .await
    .unwrap();

    let db = Db::open_sqlite(&target.join("neo.sqlite3")).await.unwrap();
    let (uid, ver): (i64, i64) =
        sqlx::query_as("SELECT id, token_version FROM users WHERE name = 'admin'")
            .fetch_one(&db.sqlite().unwrap().read)
            .await
            .unwrap();
    let tokens = Tokens::new(KEY);
    let jwt = tokens
        .issue(uid, ver, Audience::Api, neo_server::token::now_secs())
        .unwrap()
        .token;
    let state = AppState::new(db, tokens, vec![]);
    state.set_ready();
    let app_router = router(state);

    for uri in ["/api/tags", "/api/works", "/api/works/1"] {
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use std::net::SocketAddr;
        use tower::ServiceExt;
        let mut req = Request::builder()
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {jwt}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let status = app_router.clone().oneshot(req).await.unwrap().status();
        assert_eq!(status, StatusCode::OK, "{uri}");
    }
}

#[tokio::test]
async fn inv_b6_legacy_dry_run_refuses_circle_and_review_pk_collisions_identically_to_write() {
    let (_src_dir, src) = build_legacy_dir(
        r#"
        INSERT INTO t_circle VALUES (-1, 'NegCircle'), (9000000001, 'PosCircle');
        INSERT INTO t_user VALUES ('admin', 'x', 'administrator');
        INSERT INTO t_work (id, root_folder, dir, title, circle_id, nsfw, lyric_status, memo, is_custom_meta)
        VALUES (123456, 'OldA', 'RJ123456', 'W', -1, 0, '', '{}', 0);
        INSERT INTO t_review (user_name, work_id, rating, review_text, progress)
        VALUES ('admin', '123456', 5, 'first', 'marked'),
               ('admin', '0123456', 4, 'second', 'listened');
        "#,
    )
    .await;

    // 1. Dry-run MUST refuse and report BOTH collisions.
    let mut dry_out = Vec::new();
    let dry_err = import::run(
        &import_args(src.clone(), true),
        None,
        &CancellationToken::new(),
        &mut dry_out,
    )
    .await
    .expect_err("dry-run must refuse synthetic circle_id and t_review collisions");
    let dry_text = String::from_utf8(dry_out).unwrap();
    assert!(
        dry_text.contains("both map to circle ID 9000000001"),
        "missing circle collision in dry-run:\n{dry_text} (err: {dry_err:#})"
    );
    assert!(
        dry_text.contains("t_review has multiple rows for user \"admin\" and work 123456"),
        "missing t_review collision in dry-run:\n{dry_text} (err: {dry_err:#})"
    );

    // 2. Real import refuses cleanly BEFORE writing (never aborting on SQLite UNIQUE).
    let target_dir = tempfile::tempdir().unwrap();
    let target = target_dir.path().join("imported");
    let loc = Location::Sqlite(target.join("neo.sqlite3"));
    let real_err = import::run(
        &import_args(src, false),
        Some((&target, &loc)),
        &CancellationToken::new(),
        &mut Vec::new(),
    )
    .await
    .expect_err("real import must refuse before writing");
    let msg = format!("{real_err:#}");
    assert!(msg.contains("both map to circle ID 9000000001"), "{msg}");
    assert!(
        msg.contains("t_review has multiple rows for user \"admin\" and work 123456"),
        "{msg}"
    );
    assert!(
        !msg.contains("UNIQUE constraint failed"),
        "must refuse during planning rather than aborting in write: {msg}"
    );
    assert!(!target.exists());
}

// ============================================================================
// INV-B7a-CE: missing/cleanup promotes progress & preserves deduplication
// ============================================================================

#[tokio::test]
async fn inv_b7a_missing_location_cleanup_promotes_progress_and_preserves_dedup() {
    let app = app().await;
    let uid = app.user("admin", true).await;
    let token = app.login("admin").await;
    app.exec(&format!(
        "INSERT INTO roots (id, display_name) VALUES ('r1','R1'),('r2','R2'),('r3','R3');
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path, missing_at)
         VALUES (1,1,'r1',X'77','w',100),(2,1,'r2',X'77','w',NULL),(3,1,'r3',X'77','w',NULL);
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, duplicate_of, missing_at)
         VALUES (1,1,1,X'30312e6d7033','01.mp3','01.mp3','audio',1000,NULL,100),
                (2,1,2,X'30312e6d7033','01.mp3','01.mp3','audio',1000,1,NULL),
                (3,1,3,X'30312e6d7033','01.mp3','01.mp3','audio',1000,1,NULL);
         INSERT INTO play_progress (user_id, work_id, track_id, position_ms, updated_at)
         VALUES ({uid}, 1, 1, 42000, 100);"
    ))
    .await;

    let (st, body) = app
        .send(
            Req::post("/api/admin/missing/cleanup")
                .token(&token)
                .json(json!({ "work_ids": [], "location_ids": [1] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["locations_deleted"], 1);

    let (st_det, detail) = app.send(Req::get("/api/works/1").token(&token)).await;
    assert_eq!(st_det, StatusCode::OK, "{detail}");

    // Progress promoted to surviving copy t2 and remains resumable.
    assert_eq!(detail["progress"]["track_id"], 2);
    assert_eq!(detail["progress"]["resumable"], true);
    assert_eq!(detail["progress"]["position_ms"], 42000);
    // Surviving identical copies stay deduplicated: only 1 track shown.
    let tracks = detail["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 1, "{detail}");
    assert_eq!(tracks[0]["id"], 2);
    assert_eq!(tracks[0]["path"], "01.mp3");
    let dups: Vec<(i64, Option<i64>)> =
        sqlx::query_as("SELECT id, duplicate_of FROM tracks WHERE work_id = 1 ORDER BY id")
            .fetch_all(&app.db.sqlite().unwrap().read)
            .await
            .unwrap();
    assert_eq!(dups, vec![(2, None), (3, Some(2))]);
}

#[tokio::test]
async fn inv_b7a_missing_location_cleanup_prefers_present_copy_and_chains_multi_delete() {
    let app = app().await;
    let uid = app.user("admin", true).await;
    let token = app.login("admin").await;
    // L1 (missing, canonical), L2 (also missing, duplicate_of=1), L3 (present, duplicate_of=1).
    app.exec(&format!(
        "INSERT INTO roots (id, display_name) VALUES ('r1','R1'),('r2','R2'),('r3','R3');
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path, missing_at)
         VALUES (1,1,'r1',X'77','w',100),(2,1,'r2',X'77','w',200),(3,1,'r3',X'77','w',NULL);
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, duplicate_of, missing_at)
         VALUES (1,1,1,X'30312e6d7033','01.mp3','01.mp3','audio',1000,NULL,100),
                (2,1,2,X'30312e6d7033','01.mp3','01.mp3','audio',1000,1,200),
                (3,1,3,X'30312e6d7033','01.mp3','01.mp3','audio',1000,1,NULL);
         INSERT INTO play_progress (user_id, work_id, track_id, position_ms, updated_at)
         VALUES ({uid}, 1, 1, 99000, 100);"
    ))
    .await;

    // Delete only L1 first: present L3 must beat missing L2 as winner.
    let (st, body) = app
        .send(
            Req::post("/api/admin/missing/cleanup")
                .token(&token)
                .json(json!({ "work_ids": [], "location_ids": [1] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let (_, detail) = app.send(Req::get("/api/works/1").token(&token)).await;
    assert_eq!(detail["progress"]["track_id"], 3);
    assert_eq!(detail["progress"]["resumable"], true);
    assert_eq!(detail["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(detail["tracks"][0]["id"], 3);

    // Deleting missing L2 afterwards keeps L3 and progress intact.
    let (st2, body2) = app
        .send(
            Req::post("/api/admin/missing/cleanup")
                .token(&token)
                .json(json!({ "work_ids": [], "location_ids": [2] })),
        )
        .await;
    assert_eq!(st2, StatusCode::OK, "{body2}");
    let (_, detail2) = app.send(Req::get("/api/works/1").token(&token)).await;
    assert_eq!(detail2["progress"]["track_id"], 3);
    assert_eq!(detail2["progress"]["resumable"], true);
    assert_eq!(detail2["tracks"].as_array().unwrap().len(), 1);
}

// ============================================================================
// INV-B8-CE: Consistent snapshot for works::page under concurrent writes
// ============================================================================

#[tokio::test]
async fn inv_b8_works_page_shares_read_snapshot_under_concurrent_writes() {
    let app = app().await;
    let uid = app.user("alice", true).await;
    let token = app.login("alice").await;
    for i in 1..=5 {
        app.exec(&format!(
            "INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
             VALUES ({i}, 'RJ{i:08}', 'Work {i}', 'none', {i}, {i});"
        ))
        .await;
    }

    // Full page 1 (2 items of 5): pause between `list` and `count` while a
    // concurrent writer deletes 4 of the 5 works. Both `items` and `total`
    // MUST reflect the original 5-work snapshot (never total=1 < items.len()=2).
    let barrier = Arc::new(Barrier::new(2));
    let read = works::AFTER_LIST_SQLITE.scope(
        barrier.clone(),
        app.send(Req::get("/api/works?page=1&page_size=2").token(&token)),
    );
    let writer_db = app.db.clone();
    let mutate = async {
        barrier.wait().await;
        sqlx::query("DELETE FROM works WHERE id >= 2")
            .execute(&writer_db.sqlite().unwrap().write)
            .await
            .unwrap();
        barrier.wait().await;
    };
    let ((st, body), ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(read, mutate)
    })
    .await
    .expect("concurrent write must commit while page is paused");
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        body["total"], 5,
        "count must observe the same snapshot as list: {body}"
    );

    // Partial page 1 still skips count and reports the exact new count (1).
    let query = ListQuery {
        user_id: uid,
        scope: Scope::Library,
        sort: Sort::Added,
        order: Order::Desc,
        filter: Filter::default(),
        limit: 10,
        offset: 0,
    };
    let (items, total) = works::page(&app.db, &query).await.unwrap();
    assert_eq!((items.len(), total), (1, 1));
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server"]
async fn inv_b8_pg_works_page_consistent_snapshot_under_concurrent_writes() {
    assert!(neo_db::testing::on_postgres());
    let database = neo_db::testing::open().await;
    neo_db::testing::exec(
        &database.db,
        "INSERT INTO users (id, name, is_admin, created_at) VALUES (1, 'alice', TRUE, 0);
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at) VALUES
           (1, 'RJ00000001', 'W1', 'none', 1, 1),
           (2, 'RJ00000002', 'W2', 'none', 2, 2),
           (3, 'RJ00000003', 'W3', 'none', 3, 3),
           (4, 'RJ00000004', 'W4', 'none', 4, 4),
           (5, 'RJ00000005', 'W5', 'none', 5, 5);",
    )
    .await;

    let query = ListQuery {
        user_id: 1,
        scope: Scope::Library,
        sort: Sort::Added,
        order: Order::Desc,
        filter: Filter::default(),
        limit: 2,
        offset: 2,
    };
    let barrier = Arc::new(Barrier::new(2));
    let read = works::AFTER_LIST_POSTGRES.scope(barrier.clone(), works::page(&database.db, &query));
    let writer_db = database.db.clone();
    let mutate = async {
        barrier.wait().await;
        neo_db::testing::exec(&writer_db, "DELETE FROM works WHERE id >= 2").await;
        barrier.wait().await;
    };
    let (res, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(read, mutate)
    })
    .await
    .expect("concurrent PG write must commit while works::page is paused");
    let (items, total) = res.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(total, 5, "PG REPEATABLE READ snapshot must match list");

    database.db.close().await;
}
