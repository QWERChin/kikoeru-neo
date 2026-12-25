//! Regression tests for Stage 2 Domain A (Backend Concurrency & Lifecycle) fixes:
//! - INV-A12: Graceful `serve::stop` / `CoverDirs` waits for in-flight store
//!   writers and `queue_quietly` background tasks before closing DB / releasing locks.
//! - INV-A13: Cancelled metadata refresh tasks never commit metadata or overwrite
//!   `covers/{id}.jpg` after cancellation.
//! - INV-A14: Queued scan snapshots never race DB state vs `ScanQueue` to emit
//!   `queue_position: null`.
//! - INV-A15: Directory watcher retries transient DB read errors with backoff
//!   instead of dropping changes, while honoring shutdown cancellation.
//! - INV-A16: Analysis task deduplication keys are scoped by `source_version`.
//! - A-S1: `tasks::unstart` retries transient DB errors during graceful shutdown
//!   instead of abandoning the row in `running`.
//! - A-S2: `stream`, `download`, `subtitle`, and work `archive` verify
//!   `source_version` under `lock_root_changes()` before opening storage.
//! - INV-C2-CE (`store.rs`): Downloaded and folder covers are validated for
//!   format, byte size, pixel dimensions, and decode bounds before writing.

mod common;

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::http::StatusCode;
use common::{Req, app, app_with, app_with_cloud_and};
use futures_util::FutureExt;
use neo_core::dto::{RootKind, RootSettings, RootSource};
use neo_db::{Db, media};
use neo_scanner::{
    NoObserver, Root,
    metadata::{
        CoverDirs, FetchOutcome, MetadataError, MetadataProvider, MetadataSource, WorkMetadata,
        fetch_and_store, store_folder_cover,
    },
    scan_root,
};
use neo_server::{
    datadir::DataDir,
    http::{AppState, Media, RootEntry},
    scan::MetadataEnv,
    tasks::{JobError, Lane, Scheduler, TaskSpec},
    token::Tokens,
    watch,
};
use neo_storage::{
    Entry, EntryKind, LocalStorage, RawPath, RemoteFile, RemoteOpen, Source, Storage, StorageError,
};
use serde_json::json;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

fn valid_jpeg(rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(4, 4, image::Rgb(rgb));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut out),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    out
}

fn valid_png(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([30, 140, 210]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A synthetic PNG whose IHDR claims `width`x`height` RGB with minimal payload,
/// testing header/allocation limit rejection before pixel buffers are allocated.
fn png_claiming(width: u32, height: u32) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], data: &[u8]| {
        png.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        let body = [kind, data].concat();
        png.extend_from_slice(&body);
        png.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let header = [
        &width.to_be_bytes()[..],
        &height.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    chunk(b"IEND", &[]);
    png
}

struct BlockingMetaProvider {
    cover_downloaded: Arc<Notify>,
    cover_bytes: Vec<u8>,
    fallback_bytes: Option<Vec<u8>>,
}

#[async_trait]
impl MetadataProvider for BlockingMetaProvider {
    async fn fetch(&self, code: &str) -> Result<WorkMetadata, MetadataError> {
        Ok(WorkMetadata {
            source: MetadataSource::Dlsite,
            title: format!("Fetched {code}"),
            circle: None,
            release_date: Some("2025-01-01".into()),
            nsfw: false,
            dl_count: Some(1),
            price: Some(100),
            rate_average: Some(4.5),
            rate_count: Some(10),
            rank: None,
            rate_count_detail: None,
            vas: vec![],
            tags: vec![],
            cover_url: Some("https://img.dlsite.jp/fake.jpg".parse().unwrap()),
        })
    }

    async fn cover(&self, _url: &url::Url) -> Result<Vec<u8>, MetadataError> {
        self.cover_downloaded.notify_one();
        Ok(self.cover_bytes.clone())
    }

    async fn fallback_cover(&self, _code: &str) -> Result<Option<Vec<u8>>, MetadataError> {
        Ok(self.fallback_bytes.clone())
    }
}

/// INV-A13 (REGRESSION):
/// Cancelling a metadata refresh while `store(...)` is paused on
/// `dirs.lock.write()` must leave the task `cancelled` AND never commit
/// fetched metadata or write/overwrite `covers/{id}.jpg`.
#[tokio::test]
async fn inv_a13_cancelled_metadata_refresh_never_commits_or_overwrites_cover() {
    let cover_downloaded = Arc::new(Notify::new());
    let cover_dirs_holder: Arc<std::sync::Mutex<Option<CoverDirs>>> = Default::default();
    let holder_clone = Arc::clone(&cover_dirs_holder);
    let provider = Arc::new(BlockingMetaProvider {
        cover_downloaded: Arc::clone(&cover_downloaded),
        cover_bytes: valid_jpeg([220, 30, 30]),
        fallback_bytes: None,
    });

    let app = app_with(move |state, root| {
        let dirs = CoverDirs::new(root.join("covers"), root.join("cache/tmp"));
        *holder_clone.lock().unwrap() = Some(dirs.clone());
        state.with_metadata(MetadataEnv { provider, dirs })
    })
    .await;

    app.user("admin", true).await;
    let token = app.login("admin").await;
    app.exec(
        "INSERT INTO roots (id, display_name) VALUES ('lib', 'Lib');
         INSERT INTO works (id, code, title, metadata_src, cover_src, cover_version, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'Original', 'none', 'none', 0, 0, 0),
                (2, 'RJ01000002', 'KeepMe', 'dlsite', 'dlsite', 3, 0, 0);",
    )
    .await;
    let existing_cover = valid_jpeg([20, 180, 40]);
    fs::write(app.data_dir().join("covers/2.jpg"), &existing_cover).unwrap();

    let dirs = cover_dirs_holder.lock().unwrap().clone().unwrap();

    // Case 1: Work without cover cancelled while waiting on dirs.lock.write().
    {
        let reader_guard = dirs.lock.read().await;
        let (status, body) = app
            .send(Req::post("/api/works/1/refresh").token(&token))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let task_id = body["task_id"].as_i64().unwrap();

        cover_downloaded.notified().await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (cancel_status, _) = app
            .send(Req::post(&format!("/api/tasks/{task_id}/cancel")).token(&token))
            .await;
        assert_eq!(cancel_status, StatusCode::NO_CONTENT);

        let snap = app.wait_task(&token, task_id).await;
        assert_eq!(snap["state"], "cancelled");
        drop(reader_guard);
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (title, meta_src, cover_src, cover_ver): (String, String, String, i64) =
            sqlx::query_as(
                "SELECT title, metadata_src, cover_src, cover_version FROM works WHERE id = 1",
            )
            .fetch_one(&app.db.sqlite().unwrap().read)
            .await
            .unwrap();
        assert_eq!(title, "Original");
        assert_eq!(meta_src, "none");
        assert_eq!(cover_src, "none");
        assert_eq!(cover_ver, 0);
        assert!(!app.data_dir().join("covers/1.jpg").exists());
        assert_eq!(fs::read_dir(&dirs.tmp).unwrap().count(), 0);
    }

    // Case 2: Work with existing cover cancelled during forced refresh must not overwrite it.
    {
        let reader_guard = dirs.lock.read().await;
        let (status, body) = app
            .send(Req::post("/api/works/2/refresh?force=true").token(&token))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let task_id = body["task_id"].as_i64().unwrap();

        cover_downloaded.notified().await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (cancel_status, _) = app
            .send(Req::post(&format!("/api/tasks/{task_id}/cancel")).token(&token))
            .await;
        assert_eq!(cancel_status, StatusCode::NO_CONTENT);

        let snap = app.wait_task(&token, task_id).await;
        assert_eq!(snap["state"], "cancelled");
        drop(reader_guard);
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (title, cover_ver): (String, i64) =
            sqlx::query_as("SELECT title, cover_version FROM works WHERE id = 2")
                .fetch_one(&app.db.sqlite().unwrap().read)
                .await
                .unwrap();
        assert_eq!(title, "KeepMe");
        assert_eq!(cover_ver, 3);
        assert_eq!(
            fs::read(app.data_dir().join("covers/2.jpg")).unwrap(),
            existing_cover
        );
        assert_eq!(fs::read_dir(&dirs.tmp).unwrap().count(), 0);
    }
}

/// INV-A12 (REGRESSION):
/// `CoverDirs::close_and_wait_writers` blocks until in-flight cover/metadata
/// store writers finish committing, and rejects subsequent writers once closed.
#[tokio::test]
async fn inv_a12_cover_dirs_shutdown_waits_for_in_flight_store_and_blocks_new_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_sqlite(&dir.path().join("neo.sqlite3"))
        .await
        .unwrap();
    let dirs = CoverDirs::new(dir.path().join("covers"), dir.path().join("tmp"));
    fs::create_dir_all(&dirs.covers).unwrap();
    fs::create_dir_all(&dirs.tmp).unwrap();
    sqlx::raw_sql(
        "INSERT INTO works (id, code, title, metadata_src, cover_src, cover_version, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'One', 'none', 'none', 0, 0, 0),
                (2, 'RJ01000002', 'Two', 'none', 'none', 0, 0, 0)",
    )
    .execute(&db.sqlite().unwrap().write)
    .await
    .unwrap();

    let downloaded = Arc::new(Notify::new());
    let provider = Arc::new(BlockingMetaProvider {
        cover_downloaded: Arc::clone(&downloaded),
        cover_bytes: valid_jpeg([100, 120, 140]),
        fallback_bytes: None,
    });

    // Hold `dirs.lock.read()` so the in-flight writer has already entered its
    // tracked write section and paused before acquiring `dirs.lock.write()`.
    let reader = dirs.lock.read().await;
    let writer_task = {
        let (db, provider, dirs) = (db.clone(), Arc::clone(&provider), dirs.clone());
        tokio::spawn(
            async move { fetch_and_store(&db, provider.as_ref(), &dirs, 1, false, 100).await },
        )
    };
    downloaded.notified().await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Begin waiting for all writers to drain, as `serve::stop` does.
    let mut drain = Box::pin(dirs.close_and_wait_writers());
    assert!(
        futures_util::poll!(drain.as_mut()).is_pending(),
        "close_and_wait_writers must wait for the in-flight store writer"
    );

    // A new writer arriving after close must not commit or create a cover file.
    let late = fetch_and_store(&db, provider.as_ref(), &dirs, 2, false, 200)
        .await
        .unwrap();
    assert!(matches!(late, FetchOutcome::Unavailable(_)), "{late:?}");
    assert!(!dirs.covers.join("2.jpg").exists());
    let late_folder = store_folder_cover(&db, &dirs, 2, &valid_jpeg([10, 20, 30]), 200)
        .await
        .unwrap();
    assert!(!late_folder);

    // Releasing the reader lets the in-flight writer finish, which unblocks drain.
    drop(reader);
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .expect("drain unblocks once the in-flight writer finishes");
    assert_eq!(writer_task.await.unwrap().unwrap(), FetchOutcome::Updated);
    assert!(dirs.covers.join("1.jpg").exists());
    db.close().await;
}

/// INV-C2-CE (`store.rs` REGRESSION):
/// Downloaded and folder covers must be validated for image format, byte-size
/// limit, pixel dimensions, and decode memory bounds before writing to disk.
#[tokio::test]
async fn inv_c2_store_validates_cover_format_size_and_dimensions() {
    // 1. Unit checks on `CoverDirs::validate_cover_bytes`.
    assert!(CoverDirs::validate_cover_bytes(Vec::new()).is_err());
    assert!(CoverDirs::validate_cover_bytes(b"FAKE-JPEG-BYTES".to_vec()).is_err());
    assert!(CoverDirs::validate_cover_bytes(b"<html><body>error</body></html>".to_vec()).is_err());
    assert!(
        CoverDirs::validate_cover_bytes(b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec())
            .is_err()
    );
    assert!(CoverDirs::validate_cover_bytes(vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]).is_err());
    assert!(CoverDirs::validate_cover_bytes(vec![0u8; CoverDirs::MAX_COVER_BYTES + 1]).is_err());
    // Pixel bombs exceeding MAX_COVER_SIDE (16384) or decode memory cap (256 MiB).
    assert!(CoverDirs::validate_cover_bytes(png_claiming(16_385, 1)).is_err());
    assert!(CoverDirs::validate_cover_bytes(png_claiming(10_000, 10_000)).is_err());
    // Valid JPEG is preserved verbatim.
    let jpeg = valid_jpeg([12, 34, 56]);
    assert_eq!(CoverDirs::validate_cover_bytes(jpeg.clone()).unwrap(), jpeg);
    // Valid PNG is normalized to JPEG.
    let normalized = CoverDirs::validate_cover_bytes(valid_png(16, 12)).unwrap();
    assert_eq!(
        image::guess_format(&normalized).unwrap(),
        image::ImageFormat::Jpeg
    );

    // 2. End-to-end `fetch_and_store` rejects invalid cover bytes without writing
    //    `covers/{id}.jpg`, and falls back when a valid fallback cover exists.
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_sqlite(&dir.path().join("neo.sqlite3"))
        .await
        .unwrap();
    let dirs = CoverDirs::new(dir.path().join("covers"), dir.path().join("tmp"));
    fs::create_dir_all(&dirs.covers).unwrap();
    fs::create_dir_all(&dirs.tmp).unwrap();
    sqlx::raw_sql(
        "INSERT INTO works (id, code, title, metadata_src, cover_src, cover_version, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'One', 'none', 'none', 0, 0, 0),
                (2, 'RJ01000002', 'Two', 'none', 'none', 0, 0, 0)",
    )
    .execute(&db.sqlite().unwrap().write)
    .await
    .unwrap();

    let bomb_provider = BlockingMetaProvider {
        cover_downloaded: Arc::new(Notify::new()),
        cover_bytes: png_claiming(10_000, 10_000),
        fallback_bytes: None,
    };
    let outcome = fetch_and_store(&db, &bomb_provider, &dirs, 1, false, 100)
        .await
        .unwrap();
    assert_eq!(outcome, FetchOutcome::Updated);
    let (cover_src, cover_ver): (String, i64) =
        sqlx::query_as("SELECT cover_src, cover_version FROM works WHERE id = 1")
            .fetch_one(&db.sqlite().unwrap().read)
            .await
            .unwrap();
    assert_eq!((cover_src.as_str(), cover_ver), ("none", 0));
    assert!(!dirs.covers.join("1.jpg").exists());

    // Invalid primary cover + valid fallback stores the fallback cover.
    let fallback_jpeg = valid_jpeg([70, 80, 90]);
    let fallback_provider = BlockingMetaProvider {
        cover_downloaded: Arc::new(Notify::new()),
        cover_bytes: b"<html>maintenance</html>".to_vec(),
        fallback_bytes: Some(fallback_jpeg.clone()),
    };
    let outcome = fetch_and_store(&db, &fallback_provider, &dirs, 2, false, 200)
        .await
        .unwrap();
    assert_eq!(outcome, FetchOutcome::Updated);
    assert_eq!(fs::read(dirs.covers.join("2.jpg")).unwrap(), fallback_jpeg);

    // `store_folder_cover` rejects invalid bytes before writing to disk.
    assert!(
        store_folder_cover(&db, &dirs, 1, b"not an image", 300)
            .await
            .is_err()
    );
    assert!(!dirs.covers.join("1.jpg").exists());
    db.close().await;
}

/// INV-A14 (REGRESSION):
/// Concurrent `GET /api/tasks/{id}`, `GET /api/tasks`, and
/// `GET /api/tasks?state=queued` must never return a `TaskSnapshot` with
/// `kind == "scan"`, `state == "queued"`, and `queue_position == null` while
/// scans are submitted, started, reordered, and cancelled.
#[tokio::test]
async fn inv_a14_queued_scan_snapshot_always_has_queue_position() {
    let app = Arc::new(app().await);
    app.user("admin", true).await;
    let token = app.login("admin").await;
    let scheduler = app.state.scheduler().clone();

    let scan_spec = |key: String| TaskSpec {
        kind: "scan",
        dedupe_key: Some(key),
        payload: json!({}),
        lane: Lane::Scan,
        timeout: None,
        queue_limit: None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let app = Arc::clone(&app);
        let token = token.clone();
        let stop = Arc::clone(&stop);
        readers.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                for uri in ["/api/tasks?page_size=50", "/api/tasks?state=queued"] {
                    let (st, body) = app.send(Req::get(uri).token(&token)).await;
                    assert_eq!(st, StatusCode::OK, "{body}");
                    for item in body["items"].as_array().unwrap() {
                        if item["kind"] == "scan" && item["state"] == "queued" {
                            assert!(
                                item["queue_position"].as_u64().is_some_and(|p| p >= 1),
                                "INV-A14 violated on {uri}: {item}"
                            );
                        }
                        if item["state"] != "queued" {
                            assert!(
                                item["queue_position"].is_null(),
                                "non-queued task reported position on {uri}: {item}"
                            );
                        }
                        let id = item["id"].as_i64().unwrap();
                        let (st_one, one) = app
                            .send(Req::get(&format!("/api/tasks/{id}")).token(&token))
                            .await;
                        assert_eq!(st_one, StatusCode::OK, "{one}");
                        if one["kind"] == "scan" && one["state"] == "queued" {
                            assert!(
                                one["queue_position"].as_u64().is_some_and(|p| p >= 1),
                                "INV-A14 violated on /api/tasks/{id}: {one}"
                            );
                        }
                    }
                }
            }
        }));
    }

    for round in 0..12 {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let running = scheduler
            .submit(
                scan_spec(format!("scan:r{round}:a")),
                Box::new(move |ctx| {
                    async move {
                        let _ = started_tx.send(());
                        tokio::select! {
                            _ = release_rx => Ok(None),
                            () = ctx.cancel.cancelled() => Err(JobError("stopped".into())),
                        }
                    }
                    .boxed()
                }),
            )
            .await
            .unwrap()
            .id;
        started_rx.await.unwrap();

        let q1 = scheduler
            .submit(
                scan_spec(format!("scan:r{round}:b")),
                Box::new(|_| async { Ok(None) }.boxed()),
            )
            .await
            .unwrap()
            .id;
        let q2 = scheduler
            .submit(
                scan_spec(format!("scan:r{round}:c")),
                Box::new(|_| async { Ok(None) }.boxed()),
            )
            .await
            .unwrap()
            .id;
        let _ = scheduler.move_to_front(q2).await;
        if round % 2 == 0 {
            let _ = scheduler.cancel(q1).await;
        }
        let _ = release_tx.send(());
        app.wait_task(&token, running).await;
        app.wait_task(&token, q1).await;
        app.wait_task(&token, q2).await;
    }

    stop.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.await.unwrap();
    }
    scheduler.shutdown(Duration::from_secs(5)).await;
}

/// INV-A15 (REGRESSION):
/// A transient DB read error in `watch.rs`'s running-scan wait loop must retry
/// with backoff instead of breaking out and dropping the change against the
/// still-running scan, and must still exit promptly on shutdown cancellation.
#[tokio::test]
async fn inv_a15_watcher_db_error_retries_and_honors_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = DataDir::prepare(&dir.path().join("data")).unwrap();
    let db = Db::open_sqlite(&data_dir.database()).await.unwrap();
    neo_db::roots::sync(&db, &[("lib", "Lib")]).await.unwrap();
    let library = dir.path().join("library");
    fs::create_dir_all(library.join("RJ000001")).unwrap();
    let state = AppState::new(db.clone(), Tokens::new(common::KEY), vec![])
        .with_data_dir(data_dir)
        .with_roots(vec![RootEntry {
            id: "lib".into(),
            kind: RootKind::Local,
            source: RootSource::Config,
            settings: RootSettings::Local {
                path: library.display().to_string(),
                watch: true,
                auto_scan_interval: None,
            },
        }])
        .with_storages(vec![(
            "lib".into(),
            Arc::new(LocalStorage::new(library.clone())) as _,
        )]);

    let stop = CancellationToken::new();
    let watcher_task = tokio::spawn(watch::run_with_intervals(
        state.clone(),
        stop.clone(),
        Duration::from_millis(60),
        Duration::from_millis(40),
        Duration::from_millis(30),
    ));
    // Give the watcher a brief moment to register its inotify/FSEvents watch.
    tokio::time::sleep(Duration::from_millis(120)).await;

    // 1. Start a running scan on `lib` that holds `scan:lib` in state `running`.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let first_scan = state
        .scheduler()
        .submit(
            neo_server::scan::spec("lib", false),
            Box::new(move |ctx| {
                async move {
                    let _ = started_tx.send(());
                    tokio::select! {
                        _ = release_rx => Ok(None),
                        () = ctx.cancel.cancelled() => Err(JobError("stopped".into())),
                    }
                }
                .boxed()
            }),
        )
        .await
        .unwrap()
        .id;
    started_rx.await.unwrap();
    // Wait until the row in SQLite is actually marked `running`.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while neo_db::tasks::active_state(&db, "scan:lib")
        .await
        .unwrap()
        .as_deref()
        != Some("running")
    {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 2. Simulate a transient DB read error (`active_state` returns `Err`) right
    //    as a filesystem change settles.
    sqlx::raw_sql("ALTER TABLE tasks RENAME TO tasks_hidden")
        .execute(&db.sqlite().unwrap().write)
        .await
        .unwrap();
    fs::write(library.join("RJ000001/01.mp3"), b"audio").unwrap();

    // Longer than quiet (60ms) + multiple DB error retry intervals (30ms, 60ms, 120ms).
    tokio::time::sleep(Duration::from_millis(260)).await;

    // 3. Restore `tasks` while the first scan is STILL running.
    sqlx::raw_sql("ALTER TABLE tasks_hidden RENAME TO tasks")
        .execute(&db.sqlite().unwrap().write)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let count_while_running: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE dedupe_key = 'scan:lib'")
            .fetch_one(&db.sqlite().unwrap().read)
            .await
            .unwrap();
    assert_eq!(
        count_while_running, 1,
        "watcher must still wait while the first scan is running"
    );

    // 4. Finish the first scan -> watcher must now queue a follow-up scan!
    let _ = release_tx.send(());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE dedupe_key = 'scan:lib'")
                .fetch_one(&db.sqlite().unwrap().read)
                .await
                .unwrap();
        if count >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "watcher dropped the filesystem change after transient DB read error (first_scan={first_scan})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Wait for follow-up scan to finish before testing shutdown under DB error.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while neo_db::tasks::active_id(&db, "scan:lib")
        .await
        .unwrap()
        .is_some()
    {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 5. Verify shutdown cancellation breaks out promptly while retrying DB errors.
    sqlx::raw_sql("ALTER TABLE tasks RENAME TO tasks_hidden")
        .execute(&db.sqlite().unwrap().write)
        .await
        .unwrap();
    fs::write(library.join("RJ000001/02.mp3"), b"audio2").unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), watcher_task)
        .await
        .expect("watcher did not honor shutdown during DB error retry")
        .unwrap();
    sqlx::raw_sql("ALTER TABLE tasks_hidden RENAME TO tasks")
        .execute(&db.sqlite().unwrap().write)
        .await
        .unwrap();
    state.scheduler().shutdown(Duration::from_secs(5)).await;
}

struct DummyRemoteStorage;

struct DummyOpener;

#[async_trait]
impl RemoteOpen for DummyOpener {
    async fn open(
        &self,
        _headers: &axum::http::HeaderMap,
    ) -> Result<neo_storage::RemoteResponse, StorageError> {
        Err(StorageError::Unavailable("not needed during delay".into()))
    }
}

#[async_trait]
impl Storage for DummyRemoteStorage {
    async fn list(&self, _dir: &RawPath) -> Result<Vec<Entry>, StorageError> {
        Ok(vec![])
    }
    async fn stat(&self, _path: &RawPath) -> Result<Entry, StorageError> {
        Ok(Entry {
            name: b"01.mp3".to_vec(),
            kind: EntryKind::File,
            size: Some(1024),
            mtime_ms: Some(1000),
            etag: None,
        })
    }
    async fn source(&self, _path: &RawPath) -> Result<Source, StorageError> {
        Ok(Source::Remote(RemoteFile {
            size: Some(1024),
            mtime_ms: Some(1000),
            opener: Arc::new(DummyOpener),
        }))
    }
    async fn access(&self, _path: &RawPath) -> Result<neo_storage::Access, StorageError> {
        Ok(neo_storage::Access::Remote(RemoteFile {
            size: Some(1024),
            mtime_ms: Some(1000),
            opener: Arc::new(DummyOpener),
        }))
    }
}

/// INV-A16 (REGRESSION):
/// Analysis task deduplication keys are scoped by `source_version` so requests
/// after a root relocation never attach to a stale pre-relocation analysis task.
#[tokio::test]
async fn inv_a16_analysis_dedupe_key_is_scoped_by_source_version() {
    let app = app_with_cloud_and(Arc::new(DummyRemoteStorage), |state, root| {
        state.with_media(Media {
            cache: neo_media::TranscodeCache::open(&root.join("cache"), u64::MAX, 0).unwrap(),
            probe_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            queue_limit: 32,
            job_timeout: Duration::from_secs(60),
            remote_analysis_delay: Duration::from_secs(30),
            video_transcode: true,
        })
    })
    .await;

    app.user("admin", true).await;
    let token = app.login("admin").await;
    app.exec(
        "INSERT INTO roots (id, display_name, source_version) VALUES ('cloud', 'Cloud', 0);
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path)
         VALUES (1, 1, 'cloud', X'524a3031303030303031', 'RJ01000001');
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, mtime)
         VALUES (10, 1, 1, X'30312e6d7033', '01.mp3', '01.mp3', 'audio', 1024, 1000);",
    )
    .await;

    // 1. Trigger analysis at source_version = 0 -> enters 30s remote_analysis_delay.
    let (st1, b1) = app
        .send(Req::get("/api/tracks/10/loudness").token(&token))
        .await;
    assert_eq!(st1, StatusCode::ACCEPTED, "{b1}");
    let stale_task_id = b1["task_id"].as_i64().unwrap();
    let key1: Option<String> = sqlx::query_scalar("SELECT dedupe_key FROM tasks WHERE id = ?")
        .bind(stale_task_id)
        .fetch_one(&app.db.sqlite().unwrap().read)
        .await
        .unwrap();
    assert_eq!(key1.as_deref(), Some("analysis:10:0"));

    // 2. Relocate root -> bump source_version to 1.
    app.exec("UPDATE roots SET source_version = 1 WHERE id = 'cloud';")
        .await;

    // 3. Request loudness at source_version = 1 -> must NOT attach to stale_task_id!
    let (st2, b2) = app
        .send(Req::get("/api/tracks/10/loudness").token(&token))
        .await;
    assert_eq!(st2, StatusCode::ACCEPTED, "{b2}");
    let new_task_id = b2["task_id"].as_i64().unwrap();
    assert_ne!(
        new_task_id, stale_task_id,
        "post-relocation request must not attach to stale pre-relocation analysis task"
    );
    let key2: Option<String> = sqlx::query_scalar("SELECT dedupe_key FROM tasks WHERE id = ?")
        .bind(new_task_id)
        .fetch_one(&app.db.sqlite().unwrap().read)
        .await
        .unwrap();
    assert_eq!(key2.as_deref(), Some("analysis:10:1"));

    // 4. Waveform request at the same source_version = 1 deduplicates with new_task_id.
    let (st3, b3) = app
        .send(Req::get("/api/tracks/10/waveform").token(&token))
        .await;
    assert_eq!(st3, StatusCode::ACCEPTED, "{b3}");
    assert_eq!(b3["task_id"].as_i64().unwrap(), new_task_id);

    app.state.scheduler().cancel(stale_task_id).await.unwrap();
    app.state.scheduler().cancel(new_task_id).await.unwrap();
    app.state.scheduler().shutdown(Duration::from_secs(5)).await;
}

/// A-S1 (REGRESSION):
/// When shutdown cancels a task right as `tasks::start` finishes, a transient
/// DB error in `tasks::unstart` must be retried during graceful shutdown rather
/// than giving up immediately and leaving the DB row stuck in `running`.
#[tokio::test]
async fn a_s1_unstart_retries_transient_db_error_during_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_sqlite(&dir.path().join("neo.sqlite3"))
        .await
        .unwrap();
    let scheduler = Scheduler::new(db.clone(), 1, 4);

    // Block `unstart` (`running` -> `queued`) with a transient trigger error.
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_unstart BEFORE UPDATE ON tasks
         WHEN OLD.state = 'running' AND NEW.state = 'queued'
         BEGIN SELECT RAISE(ABORT, 'transient unstart failure'); END;",
    )
    .execute(&db.sqlite().unwrap().write)
    .await
    .unwrap();

    let ran = Arc::new(AtomicBool::new(false));
    let ran_job = Arc::clone(&ran);
    let scan_slot = scheduler.try_scan_slot().unwrap();
    let target = scheduler
        .submit(
            TaskSpec {
                kind: "scan",
                dedupe_key: None,
                payload: json!({}),
                lane: Lane::Scan,
                timeout: None,
                queue_limit: None,
            },
            Box::new(move |_| {
                async move {
                    ran_job.store(true, Ordering::SeqCst);
                    Ok(None)
                }
                .boxed()
            }),
        )
        .await
        .unwrap()
        .id;

    // Acquire the single SQLite write connection, then release `scan_slot`.
    // The scan runner immediately takes the slot, passes `cancel.is_cancelled()`
    // (false), and blocks inside `tasks::start` waiting for the write pool!
    let write_conn = db.sqlite().unwrap().write.acquire().await.unwrap();
    drop(scan_slot);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Cancel shutdown while `tasks::start` is blocked on the write pool, then
    // release `write_conn` so `tasks::start` succeeds and `tasks::unstart` runs
    // with `shutdown` ALREADY cancelled!
    scheduler.begin_shutdown();
    drop(write_conn);

    // Give `unstart` time to hit `refuse_unstart` at least once.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        scheduler.get(target).await.unwrap().unwrap().state,
        "running",
        "trigger still blocks unstart while scheduler keeps retrying"
    );

    // Clear the transient failure and complete graceful shutdown.
    sqlx::raw_sql("DROP TRIGGER refuse_unstart")
        .execute(&db.sqlite().unwrap().write)
        .await
        .unwrap();
    scheduler.shutdown(Duration::from_secs(5)).await;

    assert!(!ran.load(Ordering::SeqCst), "the job body must never run");
    assert_eq!(
        scheduler.get(target).await.unwrap().unwrap().state,
        "queued",
        "A-S1: unstart must retry transient DB errors during shutdown and return row to queued"
    );
}

/// A-S2 (REGRESSION):
/// `stream`, `download`, `subtitle`, and work `archive` must acquire
/// `lock_root_changes()` and verify `source_version` so a concurrent root
/// relocation cannot pair an old DB row/probe with the new root's storage.
#[tokio::test]
async fn a_s2_media_and_archive_reject_stale_source_version_across_relocation() {
    let app = Arc::new(app().await);
    app.user("admin", true).await;
    let token = app.login("admin").await;

    let dir_a = app.data_dir().join("root_a");
    let dir_b = app.data_dir().join("root_b");
    fs::create_dir_all(dir_a.join("RJ01000001")).unwrap();
    fs::create_dir_all(dir_b.join("RJ01000001")).unwrap();
    fs::write(dir_a.join("RJ01000001/01.mp3"), b"AUDIO-FROM-DIR-A").unwrap();
    fs::write(
        dir_a.join("RJ01000001/01.lrc"),
        "[00:01.00]subtitle from A\n",
    )
    .unwrap();
    fs::write(dir_b.join("RJ01000001/01.mp3"), b"AUDIO-FROM-DIR-B").unwrap();
    fs::write(
        dir_b.join("RJ01000001/01.lrc"),
        "[00:01.00]subtitle from B\n",
    )
    .unwrap();

    // 1. Create stored root `extra` pointing at `dir_a` and scan it (`source_version = 0`).
    let (st, body) = app
        .send(Req::post("/api/admin/roots").token(&token).json(json!({
            "id": "extra",
            "display_name": "Extra",
            "settings": { "type": "local", "path": dir_a.display().to_string() },
        })))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");

    let storage_a = app.state.storage("extra").unwrap();
    scan_root(
        &app.db,
        &Root {
            id: "extra",
            storage: storage_a.as_ref(),
            probe_after_scan: false,
            skip_unchanged: false,
        },
        &["extra".to_owned()],
        &NoObserver,
        1000,
    )
    .await
    .unwrap();

    let audio_id: i64 = sqlx::query_scalar("SELECT id FROM tracks WHERE display_path = '01.mp3'")
        .fetch_one(&app.db.sqlite().unwrap().read)
        .await
        .unwrap();
    let track = media::track_file(&app.db, audio_id).await.unwrap().unwrap();
    assert_eq!(track.source_version, 0);

    // 2. Hold the SQLite write connection, then start relocating `extra` to `dir_b`.
    //    `roots::update` acquires `lock_root_changes()` and pauses at `update_stored`,
    //    while the DB read pool still reports `source_version = 0`.
    let write_conn = app.db.sqlite().unwrap().write.acquire().await.unwrap();
    let relocate = {
        let app = Arc::clone(&app);
        let token = token.clone();
        let dir_b = dir_b.clone();
        tokio::spawn(async move {
            app.send(
                Req::put("/api/admin/roots/extra")
                    .token(&token)
                    .json(json!({
                        "display_name": "Extra",
                        "settings": { "type": "local", "path": dir_b.display().to_string() },
                    })),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. Issue stream, download, subtitle, and archive requests while relocation
    //    holds `lock_root_changes()`. Each reads `source_version = 0` from the
    //    read pool, then blocks on `lock_root_changes()`.
    let uris = [
        format!("/api/tracks/{audio_id}/stream"),
        format!("/api/tracks/{audio_id}/download"),
        format!("/api/tracks/{audio_id}/subtitle"),
        "/api/works/1/download".to_owned(),
    ];
    let mut inflight = Vec::new();
    for uri in &uris {
        let app = Arc::clone(&app);
        let token = token.clone();
        let uri = uri.clone();
        inflight.push(tokio::spawn(async move {
            (uri.clone(), app.send(Req::get(&uri).token(&token)).await)
        }));
    }
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 4. Release the write connection so relocation commits `source_version = 1`
    //    and swaps registry storage to `dir_b`, then releases `lock_root_changes()`.
    drop(write_conn);
    let (rel_st, rel_body) = relocate.await.unwrap();
    assert_eq!(rel_st, StatusCode::OK, "{rel_body}");

    // Every in-flight request read `source_version = 0` before relocation, so all
    // four MUST reject with 503 `storage_unavailable` instead of serving `dir_b`!
    for handle in inflight {
        let (uri, (status, body)) = handle.await.unwrap();
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "A-S2: {uri} must reject stale source_version instead of serving new root: {body}"
        );
        assert_eq!(
            body["error"]["code"], "storage_unavailable",
            "{uri}: {body}"
        );
    }

    // 5. Fresh requests after relocation read `source_version = 1` and serve `dir_b`.
    let (st, _, stream_bytes) = app
        .send_raw(Req::get(&format!("/api/tracks/{audio_id}/stream")).token(&token))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(stream_bytes, b"AUDIO-FROM-DIR-B");

    let (st, _, sub_bytes) = app
        .send_raw(Req::get(&format!("/api/tracks/{audio_id}/subtitle")).token(&token))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        String::from_utf8(sub_bytes)
            .unwrap()
            .contains("subtitle from B")
    );

    let (st, _, zip_bytes) = app
        .send_raw(Req::get("/api/works/1/download").token(&token))
        .await;
    assert_eq!(st, StatusCode::OK);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let mut archived_audio = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name("01.mp3").unwrap(), &mut archived_audio).unwrap();
    assert_eq!(archived_audio, b"AUDIO-FROM-DIR-B");
}
