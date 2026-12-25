mod common;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::http::StatusCode;
use common::{Req, app};
use futures_util::FutureExt;
use neo_db::{
    Db,
    tasks::{self, TaskRow},
};
use neo_server::tasks::{Job, JobError, Lane, Scheduler, SubmitError, TaskSpec};
use serde_json::json;
use tokio::sync::oneshot;

fn spec(kind: &'static str, key: Option<&str>) -> TaskSpec {
    TaskSpec {
        kind,
        dedupe_key: key.map(str::to_owned),
        payload: json!({}),
        lane: Lane::Heavy,
        timeout: None,
        queue_limit: None,
    }
}

fn returns(value: serde_json::Value) -> Job {
    Box::new(move |_| async move { Ok(Some(value)) }.boxed())
}

/// A job that runs until `release` fires or it is cancelled. It reports
/// when it has started.
fn blocking(started: oneshot::Sender<()>, release: oneshot::Receiver<()>) -> Job {
    Box::new(move |ctx| {
        async move {
            let _ = started.send(());
            tokio::select! {
                _ = release => Ok(None),
                () = ctx.cancel.cancelled() => Err(JobError("stopped".into())),
            }
        }
        .boxed()
    })
}

/// Polls until the task reaches `state`. The deadline only bounds a
/// failing test, so it is far above what a loaded machine needs.
async fn wait_for(scheduler: &Scheduler, id: i64, state: &str) -> TaskRow {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        let row = scheduler.get(id).await.unwrap().unwrap();
        if row.state == state {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "task {id} never reached {state}: {:?}",
        scheduler.get(id).await
    );
}

async fn db() -> (neo_db::testing::TestDb, Db) {
    let test = neo_db::testing::open().await;
    let db = test.db.clone();
    (test, db)
}

async fn sqlite_db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_sqlite(&dir.path().join("neo.sqlite3"))
        .await
        .unwrap();
    (dir, db)
}

#[test]
fn a_lost_enqueue_commit_ack_does_not_strand_the_task() {
    with_enqueue_commit_outcome(true, lost_enqueue_ack(Some("scan:synthetic")));
}

#[test]
fn a_lost_enqueue_commit_ack_without_a_dedupe_key_still_runs() {
    with_enqueue_commit_outcome(true, lost_enqueue_ack(None));
}

fn with_enqueue_commit_outcome(commit: bool, test: impl std::future::Future<Output = ()>) {
    if !neo_db::testing::on_postgres() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Poll the current-thread runtime inside the hook's scope so submit's
    // spawned operation sees it too. Scoping only submit would miss it.
    tasks::ENQUEUE_COMMIT_OUTCOME.sync_scope(commit, || runtime.block_on(test));
}

fn enqueue_spec(key: Option<&str>) -> TaskSpec {
    TaskSpec {
        kind: "scan",
        dedupe_key: key.map(str::to_owned),
        payload: json!({"root": "synthetic"}),
        lane: Lane::Scan,
        timeout: None,
        queue_limit: None,
    }
}

async fn lost_enqueue_ack(key: Option<&str>) {
    let test = neo_db::testing::open().await;
    let scheduler = Scheduler::new(test.db.clone(), 1, 4);
    let cleanup = scheduler.try_scan_slot().unwrap();
    let (ran, started) = oneshot::channel();
    let job: Job = Box::new(|_| {
        async move {
            ran.send(()).unwrap();
            Ok(Some(json!({"original": true})))
        }
        .boxed()
    });
    let submitted = scheduler.submit(enqueue_spec(key), job).await.unwrap();
    assert!(submitted.created);
    let rows = tasks::list(&test.db, None, None, 10, 0).await.unwrap();
    assert_eq!(rows.len(), 1);
    let id = rows[0].id;
    assert_eq!(submitted.id, id);
    assert_eq!(rows[0].state, "queued");
    if key.is_some() {
        let duplicate = scheduler
            .submit(
                enqueue_spec(key),
                Box::new(|_| async { panic!("the duplicate job must not run") }.boxed()),
            )
            .await
            .unwrap();
        assert_eq!(duplicate.id, id);
        assert!(!duplicate.created);
    }
    drop(cleanup);
    tokio::time::timeout(Duration::from_secs(60), started)
        .await
        .expect("the committed task must run without a restart")
        .expect("the original job must not be dropped");
    let done = wait_for(&scheduler, id, "done").await;
    scheduler.shutdown(Duration::from_secs(5)).await;
    assert_eq!(done.state, "done");
    assert_eq!(done.result.as_deref(), Some("{\"original\":true}"));
    assert_eq!(tasks::count(&test.db, None, None).await.unwrap(), 1);
}

#[test]
fn an_uncommitted_enqueue_never_runs_its_job() {
    with_enqueue_commit_outcome(false, uncommitted_enqueue());
}

async fn uncommitted_enqueue() {
    let test = neo_db::testing::open().await;
    let scheduler = Scheduler::new(test.db.clone(), 1, 4);
    let (ran, started) = oneshot::channel();
    let job: Job = Box::new(|_| {
        async move {
            ran.send(()).unwrap();
            Ok(None)
        }
        .boxed()
    });
    let error = scheduler.submit(enqueue_spec(None), job).await.unwrap_err();
    assert!(matches!(error, SubmitError::Db(sqlx::Error::Io(_))));
    assert!(
        tokio::time::timeout(Duration::from_secs(60), started)
            .await
            .expect("the rolled-back job must be dropped")
            .is_err(),
        "a rolled-back task must not run"
    );
    scheduler.shutdown(Duration::from_secs(5)).await;
    assert_eq!(tasks::count(&test.db, None, None).await.unwrap(), 0);
}

type PendingEnqueue = oneshot::Receiver<(i64, sqlx::Transaction<'static, sqlx::Postgres>)>;

fn with_pending_enqueue(
    test: impl FnOnce(
        PendingEnqueue,
        Arc<tokio::sync::Notify>,
    ) -> futures_util::future::BoxFuture<'static, ()>,
) {
    if !neo_db::testing::on_postgres() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (hold, held) = oneshot::channel();
    let checked = Arc::new(tokio::sync::Notify::new());
    tasks::ENQUEUE_PENDING.sync_scope(Mutex::new(Some(hold)), || {
        tasks::ENQUEUE_CHECKED.sync_scope(checked.clone(), || {
            runtime.block_on(test(held, checked));
        });
    });
}

async fn pending_enqueue_db() -> neo_db::testing::TestDb {
    let mut test = neo_db::testing::open().await;
    let Db::Postgres(pg) = &mut test.db else {
        unreachable!()
    };
    // Keep the original server transaction alive while another connection
    // replaces the client's lost connection and checks its outcome.
    let write = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query(
                    "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                )
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect_with((*pg.write.connect_options()).clone())
        .await
        .unwrap();
    pg.write.close().await;
    pg.write = write;
    test
}

fn counted_job(runs: Arc<AtomicUsize>, result: serde_json::Value) -> Job {
    Box::new(move |_| {
        async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(Some(result))
        }
        .boxed()
    })
}

#[test]
fn a_pending_scan_enqueue_keeps_source_changes_out() {
    with_pending_enqueue(|held, checked| {
        async move {
            let test = pending_enqueue_db().await;
            let mut app = app().await;
            app.db = test.db.clone();
            app.state = neo_server::http::AppState::new(
                app.db.clone(),
                neo_server::token::Tokens::new(common::KEY),
                vec![],
            )
            .with_data_dir(neo_server::datadir::DataDir::prepare(app.data_dir()).unwrap());
            app.state.set_ready();
            app.router = neo_server::http::router(app.state.clone());
            app.user("admin", true).await;
            let token = app.login("admin").await;
            let old_source = app.data_dir().join("old");
            let new_source = app.data_dir().join("new");
            std::fs::create_dir(&old_source).unwrap();
            std::fs::create_dir(&new_source).unwrap();
            std::fs::write(old_source.join("placeholder.txt"), b"synthetic").unwrap();
            let (status, body) = app
                .send(Req::post("/api/admin/roots").token(&token).json(json!({
                    "id": "synthetic", "display_name": "Synthetic",
                    "settings": {"type": "local", "path": old_source},
                })))
                .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");

            let app = Arc::new(app);
            let scheduler = app.state.scheduler();
            let slot = scheduler.try_scan_slot().unwrap();
            let scanning = app.clone();
            let scan_token = token.clone();
            let mut scan = tokio::spawn(async move {
                scanning
                    .send(
                        Req::post("/api/admin/scan")
                            .token(&scan_token)
                            .json(json!({"root": "synthetic"})),
                    )
                    .await
            });
            let (id, tx) = held.await.unwrap();
            checked.notified().await;
            let scan_reply = (&mut scan).now_or_never().map(Result::unwrap);
            let mut change = Box::pin(
                app.send(
                    Req::put("/api/admin/roots/synthetic")
                        .token(&token)
                        .json(json!({
                            "display_name": "Synthetic",
                            "settings": {"type": "local", "path": new_source},
                        })),
                ),
            );
            // If admission already returned, finish the source change before
            // committing. Otherwise it must wait for the admission guard.
            let change_reply = if scan_reply.is_some() {
                Some(
                    tokio::time::timeout(Duration::from_secs(60), &mut change)
                        .await
                        .unwrap(),
                )
            } else {
                tokio::time::timeout(Duration::from_millis(100), &mut change)
                    .await
                    .ok()
            };
            tx.commit().await.unwrap();
            let (scan_status, scan_body) = match scan_reply {
                Some(reply) => reply,
                None => scan.await.unwrap(),
            };
            let (change_status, change_body) = match change_reply {
                Some(reply) => reply,
                None => change.await,
            };
            drop(slot);
            wait_for(scheduler, id, "done").await;
            scheduler.shutdown(Duration::from_secs(5)).await;
            common::assert_error(
                change_status,
                &change_body,
                StatusCode::CONFLICT,
                "scan_running",
            );
            assert_eq!(scan_status, StatusCode::ACCEPTED, "{scan_body}");
            assert_eq!(scan_body, json!({"task_ids": [id]}));
        }
        .boxed()
    });
}

#[test]
fn an_enqueue_still_in_progress_runs_once_after_commit() {
    with_pending_enqueue(|held, checked| {
        async move {
            let test = pending_enqueue_db().await;
            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
            let runs = Arc::new(AtomicUsize::new(0));
            let submitting = scheduler.clone();
            let job = counted_job(runs.clone(), json!({"original": true}));
            let submit = tokio::spawn(async move {
                submitting
                    .submit(spec("transcode", Some("pending")), job)
                    .await
            });
            let (id, tx) = held.await.unwrap();
            tokio::time::timeout(Duration::from_secs(60), checked.notified())
                .await
                .expect("submit must check before the transaction ends");
            assert!(!submit.is_finished());
            assert_eq!(runs.load(Ordering::SeqCst), 0);
            assert!(scheduler.get(id).await.unwrap().is_none());
            tx.commit().await.unwrap();
            let submitted = submit.await.unwrap().unwrap();
            assert_eq!(submitted.id, id);
            assert!(submitted.created);
            let done = wait_for(&scheduler, id, "done").await;
            scheduler.shutdown(Duration::from_secs(5)).await;
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            assert_eq!(done.result.as_deref(), Some("{\"original\":true}"));
            assert_eq!(tasks::count(&test.db, None, None).await.unwrap(), 1);
        }
        .boxed()
    });
}

#[test]
fn an_aborted_enqueue_cannot_adopt_a_reused_task_id() {
    with_pending_enqueue(|held, _| {
        async move {
            let test = pending_enqueue_db().await;
            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
            let slot = scheduler.try_scan_slot().unwrap();
            let old_runs = Arc::new(AtomicUsize::new(0));
            let submitting = scheduler.clone();
            let job = counted_job(old_runs.clone(), json!({"job": "old"}));
            let submit =
                tokio::spawn(
                    async move { submitting.submit(enqueue_spec(Some("old")), job).await },
                );
            let (id, tx) = held.await.unwrap();
            tx.rollback().await.unwrap();
            let Db::Postgres(pg) = &test.db else {
                unreachable!()
            };
            // Force the sequence rollback a crash can cause before commit.
            sqlx::query("SELECT setval(pg_get_serial_sequence('tasks', 'id'), $1, false)")
                .bind(id)
                .execute(&pg.write)
                .await
                .unwrap();
            let new_runs = Arc::new(AtomicUsize::new(0));
            let new = scheduler
                .submit(
                    enqueue_spec(Some("new")),
                    counted_job(new_runs.clone(), json!({"job": "new"})),
                )
                .await
                .unwrap();
            assert_eq!(new.id, id);
            assert!(new.created);
            let error = submit.await.unwrap().unwrap_err();
            assert!(matches!(error, SubmitError::Db(sqlx::Error::Io(_))));
            drop(slot);
            let done = wait_for(&scheduler, new.id, "done").await;
            scheduler.shutdown(Duration::from_secs(5)).await;
            assert_eq!(
                old_runs.load(Ordering::SeqCst),
                0,
                "the aborted job must not run"
            );
            assert_eq!(new_runs.load(Ordering::SeqCst), 1);
            assert_eq!(done.dedupe_key.as_deref(), Some("new"));
            assert_eq!(done.result.as_deref(), Some("{\"job\":\"new\"}"));
        }
        .boxed()
    });
}

#[test]
fn an_unresolved_enqueue_drops_its_job_before_returning() {
    with_pending_enqueue(|held, _| {
        async move {
            let test = pending_enqueue_db().await;
            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
            let (ran, mut started) = oneshot::channel();
            let job: Job = Box::new(move |_| {
                async move {
                    let _ = ran.send(());
                    Ok(None)
                }
                .boxed()
            });
            let error = tokio::time::timeout(
                Duration::from_secs(10),
                scheduler.submit(enqueue_spec(Some("pending")), job),
            )
            .await
            .expect("submit must bound the wait for an unknown commit")
            .unwrap_err();
            let SubmitError::Db(sqlx::Error::Io(error)) = error else {
                panic!("submit must return the original connection error")
            };
            assert_eq!(error.to_string(), "enqueue commit acknowledgement lost");
            assert_eq!(
                started.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            );

            let (id, tx) = held.await.unwrap();
            tx.commit().await.unwrap();
            let duplicate = scheduler
                .submit(
                    enqueue_spec(Some("pending")),
                    Box::new(|_| {
                        async { panic!("deduplication must not start a new job") }.boxed()
                    }),
                )
                .await
                .unwrap();
            assert_eq!(duplicate.id, id);
            assert!(!duplicate.created);
            assert_eq!(scheduler.queue_position(id), None);
            scheduler.shutdown(Duration::from_secs(5)).await;
            assert_eq!(scheduler.get(id).await.unwrap().unwrap().state, "queued");
        }
        .boxed()
    });
}

#[test]
fn shutdown_leaves_an_unresolved_enqueue_for_startup_recovery() {
    with_pending_enqueue(|held, checked| {
        async move {
            let test = pending_enqueue_db().await;
            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
            let old_runs = Arc::new(AtomicUsize::new(0));
            let submitting = scheduler.clone();
            let job = counted_job(old_runs.clone(), json!({"original": true}));
            let submit =
                tokio::spawn(async move { submitting.submit(spec("transcode", None), job).await });
            let (id, tx) = held.await.unwrap();
            tokio::time::timeout(Duration::from_secs(60), checked.notified())
                .await
                .expect("submit must check the pending transaction");
            assert!(!submit.is_finished());
            scheduler.shutdown(Duration::from_secs(5)).await;
            let error = submit.await.unwrap().unwrap_err();
            assert!(matches!(error, SubmitError::Db(sqlx::Error::Io(_))));
            tx.commit().await.unwrap();
            assert_eq!(old_runs.load(Ordering::SeqCst), 0);
            assert_eq!(scheduler.get(id).await.unwrap().unwrap().state, "queued");

            let recovered_runs = Arc::new(AtomicUsize::new(0));
            let restarted = Scheduler::new(test.db.clone(), 1, 4);
            restarted
                .recover(|row| {
                    assert_eq!(row.id, id);
                    Some((
                        Lane::Heavy,
                        None,
                        counted_job(recovered_runs.clone(), json!({"recovered": true})),
                    ))
                })
                .await
                .unwrap();
            let done = wait_for(&restarted, id, "done").await;
            restarted.shutdown(Duration::from_secs(5)).await;
            assert_eq!(old_runs.load(Ordering::SeqCst), 0);
            assert_eq!(recovered_runs.load(Ordering::SeqCst), 1);
            assert_eq!(done.result.as_deref(), Some("{\"recovered\":true}"));
        }
        .boxed()
    });
}

#[tokio::test]
async fn a_job_runs_to_done_with_its_result_and_progress() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (release, wait) = oneshot::channel::<()>();
    let job: Job = Box::new(|ctx| {
        async move {
            ctx.progress().send(0.5).unwrap();
            let _ = wait.await;
            Ok(Some(
                json!({"url": "/api/tracks/1/playable", "mime_type": "audio/mp4"}),
            ))
        }
        .boxed()
    });
    let submitted = scheduler
        .submit(spec("transcode", None), job)
        .await
        .unwrap();
    assert!(submitted.created);
    wait_for(&scheduler, submitted.id, "running").await;
    // The job runs until released and progress is flushed once a second,
    // so the test waits for the flush instead of sleeping past it, which a
    // loaded machine can outlast.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let midway = scheduler.get(submitted.id).await.unwrap().unwrap();
        assert_eq!(midway.state, "running");
        if midway.progress == Some(0.5) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "progress is flushed while running: {:?}",
            midway.progress
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    release.send(()).unwrap();
    let done = wait_for(&scheduler, submitted.id, "done").await;
    assert_eq!(done.progress, Some(1.0));
    assert!(done.result.unwrap().contains("playable"));
}

#[tokio::test]
async fn one_active_task_per_dedupe_key() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let first = scheduler
        .submit(spec("transcode", Some("k")), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let second = scheduler
        .submit(
            spec("transcode", Some("k")),
            Box::new(|_| async { panic!("must not run") }.boxed()),
        )
        .await
        .unwrap();
    assert_eq!(second.id, first.id);
    assert!(!second.created);
    release.send(()).unwrap();
    wait_for(&scheduler, first.id, "done").await;
    let third = scheduler
        .submit(spec("transcode", Some("k")), returns(json!(null)))
        .await
        .unwrap();
    assert_ne!(
        third.id, first.id,
        "a finished task no longer blocks its key"
    );
}

#[tokio::test]
async fn a_full_queue_refuses_new_tasks() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let limited = |key| TaskSpec {
        queue_limit: Some(1),
        ..spec("transcode", Some(key))
    };
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    scheduler
        .submit(limited("a"), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    scheduler
        .submit(limited("b"), returns(json!(null)))
        .await
        .unwrap();
    let error = scheduler
        .submit(limited("c"), returns(json!(null)))
        .await
        .unwrap_err();
    assert!(matches!(error, SubmitError::QueueFull), "{error:?}");
    // A duplicate of a waiting task is still answered, full queue or not.
    let duplicate = scheduler
        .submit(limited("b"), returns(json!(null)))
        .await
        .unwrap();
    assert!(!duplicate.created);
}

#[tokio::test]
async fn cancelling_a_queued_task_never_runs_it() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let blocker = scheduler
        .submit(spec("transcode", None), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let queued = scheduler
        .submit(
            spec("transcode", None),
            Box::new(|_| async { panic!("must not run") }.boxed()),
        )
        .await
        .unwrap();
    assert!(scheduler.cancel(queued.id).await.unwrap());
    wait_for(&scheduler, queued.id, "cancelled").await;
    release.send(()).unwrap();
    wait_for(&scheduler, blocker.id, "done").await;
}

#[tokio::test]
async fn cancelling_a_running_task_lets_the_job_clean_up() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let task = scheduler
        .submit(spec("transcode", None), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    scheduler.cancel(task.id).await.unwrap();
    let row = wait_for(&scheduler, task.id, "cancelled").await;
    assert_eq!(row.message, None);
}

#[tokio::test]
async fn a_timeout_fails_the_task() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, _started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let timed = TaskSpec {
        timeout: Some(Duration::from_millis(100)),
        ..spec("transcode", None)
    };
    let task = scheduler
        .submit(timed, blocking(started, release_rx))
        .await
        .unwrap();
    let row = wait_for(&scheduler, task.id, "failed").await;
    assert_eq!(row.message.as_deref(), Some("任务超时"));
}

#[tokio::test]
async fn a_job_error_becomes_the_task_message() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let job: Job = Box::new(|_| async { Err(JobError("ffmpeg exited with 1".into())) }.boxed());
    let task = scheduler
        .submit(spec("transcode", None), job)
        .await
        .unwrap();
    let row = wait_for(&scheduler, task.id, "failed").await;
    assert_eq!(row.message.as_deref(), Some("ffmpeg exited with 1"));
}

#[tokio::test]
async fn lanes_limit_concurrency_separately() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let heavy = scheduler
        .submit(spec("transcode", None), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let light = TaskSpec {
        lane: Lane::Light,
        ..spec("probe", None)
    };
    let probe = scheduler.submit(light, returns(json!(null))).await.unwrap();
    wait_for(&scheduler, probe.id, "done").await;
    let waiting = scheduler
        .submit(spec("transcode", None), returns(json!(null)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        scheduler.get(waiting.id).await.unwrap().unwrap().state,
        "queued"
    );
    release.send(()).unwrap();
    wait_for(&scheduler, heavy.id, "done").await;
    wait_for(&scheduler, waiting.id, "done").await;
}

#[tokio::test]
async fn restart_interrupts_running_tasks_and_resumes_queued_ones() {
    let (_dir, db) = db().await;
    neo_db::testing::exec(
        &db,
        "INSERT INTO tasks (id, kind, dedupe_key, state, payload, created_at, updated_at) VALUES
           (1, 'transcode', 'a', 'running', '{}', 0, 0),
           (2, 'transcode', 'b', 'queued', '{\"track\": 7}', 0, 0),
           (3, 'metadata', 'c', 'queued', '{}', 0, 0),
           (4, 'transcode', 'd', 'done', '{}', 0, 9999999999999),
           (5, 'transcode', 'e', 'done', '{}', 0, 0)",
    )
    .await;
    let scheduler = Scheduler::new(db, 1, 4);
    scheduler
        .recover(|row| {
            (row.kind == "transcode").then(|| {
                let payload = row.payload.clone();
                (Lane::Heavy, None, returns(json!({"from": payload})))
            })
        })
        .await
        .unwrap();
    assert_eq!(
        wait_for(&scheduler, 1, "interrupted")
            .await
            .message
            .as_deref(),
        Some("服务重启，任务被中断")
    );
    let resumed = wait_for(&scheduler, 2, "done").await;
    assert!(resumed.result.unwrap().contains("track"));
    wait_for(&scheduler, 3, "interrupted").await;
    wait_for(&scheduler, 4, "done").await;
    assert!(
        scheduler.get(5).await.unwrap().is_none(),
        "a finished task past the retention is pruned at startup"
    );
}

#[tokio::test]
async fn shutdown_interrupts_running_tasks_and_keeps_queued_ones() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let running = scheduler
        .submit(spec("transcode", None), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let queued = scheduler
        .submit(spec("transcode", None), returns(json!(null)))
        .await
        .unwrap();
    scheduler.shutdown(Duration::from_secs(5)).await;
    assert_eq!(
        scheduler.get(running.id).await.unwrap().unwrap().state,
        "interrupted"
    );
    assert_eq!(
        scheduler.get(queued.id).await.unwrap().unwrap().state,
        "queued"
    );
}

/// A scan that records when it starts, so a test can read the order the
/// scan lane ran them in.
fn recording(order: &std::sync::Arc<std::sync::Mutex<Vec<i64>>>) -> Job {
    let order = std::sync::Arc::clone(order);
    Box::new(move |ctx| {
        async move {
            order.lock().unwrap().push(ctx.task_id);
            Ok(None)
        }
        .boxed()
    })
}

#[tokio::test]
async fn a_restart_keeps_the_order_of_scans_moved_to_the_front() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("neo.sqlite3");
    let scan = |key: &str| TaskSpec {
        lane: Lane::Scan,
        ..spec("scan", Some(key))
    };
    let scheduler = Scheduler::new(Db::open_sqlite(&path).await.unwrap(), 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    scheduler
        .submit(scan("scan:a"), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let mut queued = Vec::new();
    for key in ["scan:b", "scan:c", "scan:d"] {
        let job = returns(json!(null));
        queued.push(scheduler.submit(scan(key), job).await.unwrap().id);
    }
    let [b, c, d] = queued[..] else {
        unreachable!()
    };
    scheduler.move_to_front(d).await.unwrap();
    scheduler.move_to_front(c).await.unwrap();
    let positions = [c, d, b].map(|id| scheduler.queue_position(id));
    assert_eq!(positions, [Some(1), Some(2), Some(3)]);
    scheduler.shutdown(Duration::from_secs(5)).await;

    // A scan submitted after the moves goes behind them, as it would have
    // in the old process.
    let db = Db::open_sqlite(&path).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks (kind, dedupe_key, state, payload, created_at, updated_at)
         VALUES ('scan', 'scan:e', 'queued', '{}', 0, 0)",
    )
    .execute(&db.sqlite().unwrap().write)
    .await
    .unwrap();
    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let restarted = Scheduler::new(db, 1, 4);
    restarted
        .recover(|_| Some((Lane::Scan, None, recording(&order))))
        .await
        .unwrap();
    wait_for(&restarted, b, "done").await;
    let e = d + 1;
    wait_for(&restarted, e, "done").await;
    assert_eq!(*order.lock().unwrap(), [c, d, b, e]);
}

#[tokio::test]
async fn a_move_finishes_even_when_its_caller_gives_up_during_the_write() {
    use sqlx::Connection;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("neo.sqlite3");
    let scheduler = Scheduler::new(Db::open_sqlite(&path).await.unwrap(), 1, 4);
    let scan = |key: &str| TaskSpec {
        lane: Lane::Scan,
        ..spec("scan", Some(key))
    };
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    scheduler
        .submit(scan("scan:a"), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let b = scheduler
        .submit(scan("scan:b"), returns(json!(null)))
        .await
        .unwrap()
        .id;
    let c = scheduler
        .submit(scan("scan:c"), returns(json!(null)))
        .await
        .unwrap()
        .id;

    // Another writer holds the database, so the move waits in its write.
    let mut other = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::raw_sql("BEGIN IMMEDIATE")
        .execute(&mut other)
        .await
        .unwrap();
    let gave_up =
        tokio::time::timeout(Duration::from_millis(300), scheduler.move_to_front(c)).await;
    assert!(gave_up.is_err(), "the move waited for the writer");
    sqlx::raw_sql("COMMIT").execute(&mut other).await.unwrap();

    eventually(
        || async { scheduler.queue_position(c) == Some(1) },
        "the move to reach the queue in memory",
    )
    .await;
    assert_eq!(scheduler.queue_position(b), Some(2));
    scheduler.shutdown(Duration::from_secs(5)).await;
    let db = Db::open_sqlite(&path).await.unwrap();
    let recovered = neo_db::tasks::recover(&db, 0).await.unwrap();
    let order: Vec<i64> = recovered.queued.iter().map(|row| row.id).collect();
    assert_eq!(order, [c, b], "the stored order is the one in memory");
}

#[tokio::test]
async fn a_starting_scan_keeps_first_place_until_its_row_is_running() {
    use sqlx::Connection;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("neo.sqlite3");
    let scheduler = Scheduler::new(Db::open_sqlite(&path).await.unwrap(), 1, 4);
    let scan = |key: &str| TaskSpec {
        lane: Lane::Scan,
        ..spec("scan", Some(key))
    };
    // A cleanup holds the slot, so freeing it writes no task row.
    let cleanup = scheduler.try_scan_slot().unwrap();
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let b = scheduler
        .submit(scan("scan:b"), blocking(started, release_rx))
        .await
        .unwrap()
        .id;
    let c = scheduler
        .submit(scan("scan:c"), returns(json!(null)))
        .await
        .unwrap()
        .id;

    // Another writer holds the database, so b's start write waits after b
    // has taken the slot.
    let mut other = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::raw_sql("BEGIN IMMEDIATE")
        .execute(&mut other)
        .await
        .unwrap();
    drop(cleanup);
    for _ in 0..20 {
        let row = scheduler.get(b).await.unwrap().unwrap();
        assert_eq!(row.state, "queued");
        let positions = [b, c].map(|id| scheduler.queue_position(id));
        assert_eq!(positions, [Some(1), Some(2)], "a queued row has a place");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sqlx::raw_sql("COMMIT").execute(&mut other).await.unwrap();

    started_rx.await.unwrap();
    assert_eq!(scheduler.get(b).await.unwrap().unwrap().state, "running");
    let positions = [b, c].map(|id| scheduler.queue_position(id));
    assert_eq!(positions, [None, Some(1)]);
}

#[tokio::test]
async fn task_snapshots_are_visible_to_admins_and_requesters_only() {
    let app = app().await;
    app.user("admin", true).await;
    let alice = app.user("alice", false).await;
    app.user("bob", false).await;
    let scheduler = app.state.scheduler().clone();
    let task = scheduler
        .submit(
            spec("transcode", None),
            returns(json!({"url": "/api/tracks/5/playable", "mime_type": "audio/mp4"})),
        )
        .await
        .unwrap();
    scheduler.add_requester(task.id, alice);
    wait_for(&scheduler, task.id, "done").await;
    let uri = format!("/api/tasks/{}", task.id);

    let (status, body) = app
        .send(Req::get(&uri).token(&app.login("alice").await))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "done");
    assert_eq!(body["progress"], 1);
    assert_eq!(body["result"]["url"], "/api/tracks/5/playable");

    let (status, _) = app
        .send(Req::get(&uri).token(&app.login("bob").await))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = app
        .send(Req::get(&uri).token(&app.login("admin").await))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = app
        .send(Req::get("/api/tasks/999").token(&app.login("admin").await))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = app.send(Req::get(&uri)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn other_users_cannot_see_scans_even_when_they_know_the_id() {
    let app = app().await;
    app.user("admin", true).await;
    let alice = app.user("alice", false).await;
    let scheduler = app.state.scheduler().clone();
    let scan = TaskSpec {
        lane: Lane::Scan,
        ..spec("scan", Some("scan:local"))
    };
    let task = scheduler.submit(scan, returns(json!(null))).await.unwrap();
    scheduler.add_requester(task.id, alice);
    wait_for(&scheduler, task.id, "done").await;
    let (status, _) = app
        .send(Req::get(&format!("/api/tasks/{}", task.id)).token(&app.login("alice").await))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_malformed_task_id_gets_a_json_error() {
    let app = app().await;
    app.user("admin", true).await;
    let token = app.login("admin").await;
    for uri in ["/api/tasks/abc", "/api/tasks/99999999999999999999"] {
        let (status, body) = app.send(Req::get(uri).token(&token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body["error"]["code"], "invalid_request");
    }
}

#[tokio::test]
async fn shutdown_right_after_recovery_keeps_every_queued_task_queued() {
    let (_dir, db) = db().await;
    let mut values = Vec::new();
    for id in 1..=64 {
        values.push(format!("({id}, 'transcode', 'queued', '{{}}', 0, 0)"));
    }
    neo_db::testing::exec(
        &db,
        &format!(
            "INSERT INTO tasks (id, kind, state, payload, created_at, updated_at) VALUES {}",
            values.join(",")
        ),
    )
    .await;
    let scheduler = Scheduler::new(db, 4, 4);
    scheduler.shutdown(Duration::ZERO).await;
    scheduler
        .recover(|_| {
            let job: Job = Box::new(|ctx| {
                async move {
                    ctx.cancel.cancelled().await;
                    Err(JobError("stopped".into()))
                }
                .boxed()
            });
            Some((Lane::Heavy, None, job))
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    for id in 1..=64 {
        assert_eq!(
            scheduler.get(id).await.unwrap().unwrap().state,
            "queued",
            "task {id}"
        );
    }
}

#[tokio::test]
async fn a_job_holding_the_write_connection_still_times_out_promptly() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db.clone(), 1, 4);
    let job: Job = Box::new(move |ctx| {
        async move {
            // Holds the only write connection while progress is pending.
            let _tx = db.begin().await.unwrap();
            ctx.progress().send(0.5).unwrap();
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(300)) => {}
                () = ctx.cancel.cancelled() => {}
            }
            Err(JobError("stopped".into()))
        }
        .boxed()
    });
    // A timeout stuck behind the held connection would wait for the pool's
    // 30 s acquire timeout or the job's 300 s. The 20 s bound is below
    // both and far above the 1.5 s timeout, so a loaded machine does not
    // fail it.
    let timed = TaskSpec {
        timeout: Some(Duration::from_millis(1500)),
        ..spec("transcode", None)
    };
    let started = std::time::Instant::now();
    let task = scheduler.submit(timed, job).await.unwrap();
    let row = wait_for(&scheduler, task.id, "failed").await;
    assert_eq!(row.message.as_deref(), Some("任务超时"));
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_failed_state_write_is_retried_until_it_succeeds() {
    let (_dir, db) = sqlite_db().await;
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_done BEFORE UPDATE ON tasks WHEN NEW.state = 'done'
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .execute(&db.sqlite().unwrap().write)
    .await
    .unwrap();
    let scheduler = Scheduler::new(db.clone(), 1, 4);
    let task = scheduler
        .submit(spec("transcode", Some("k")), returns(json!(null)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        scheduler.get(task.id).await.unwrap().unwrap().state,
        "running"
    );
    sqlx::raw_sql("DROP TRIGGER refuse_done")
        .execute(&db.sqlite().unwrap().write)
        .await
        .unwrap();
    wait_for(&scheduler, task.id, "done").await;
    let next = scheduler
        .submit(spec("transcode", Some("k")), returns(json!(null)))
        .await
        .unwrap();
    assert!(next.created, "the key is free again");
}

#[tokio::test]
async fn a_dropped_submit_still_runs_its_task() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (ran, ran_rx) = oneshot::channel();
    let job: Job = Box::new(move |ctx| {
        async move {
            let _ = ran.send(ctx.task_id);
            Ok(None)
        }
        .boxed()
    });
    {
        let submit = scheduler.submit(spec("transcode", Some("k")), job);
        tokio::pin!(submit);
        // Poll once so the work starts, then drop the caller.
        assert!(futures_util::poll!(submit.as_mut()).is_pending());
    }
    // Only the original job can report its ID; a resubmit could hide its loss.
    let id = tokio::time::timeout(Duration::from_secs(60), ran_rx)
        .await
        .expect("the dropped submit's job did not run")
        .expect("the dropped submit's job was discarded");
    wait_for(&scheduler, id, "done").await;
}

#[tokio::test]
async fn an_explicit_cancel_followed_by_shutdown_stays_cancelled() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let running = scheduler
        .submit(spec("transcode", None), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let queued = scheduler
        .submit(spec("transcode", None), returns(json!(null)))
        .await
        .unwrap();
    assert!(scheduler.cancel(queued.id).await.unwrap());
    assert!(scheduler.cancel(running.id).await.unwrap());
    scheduler.shutdown(Duration::from_secs(5)).await;
    assert_eq!(
        scheduler.get(queued.id).await.unwrap().unwrap().state,
        "cancelled"
    );
    assert_eq!(
        scheduler.get(running.id).await.unwrap().unwrap().state,
        "cancelled"
    );
}

#[tokio::test]
async fn progress_writes_stay_a_second_apart_after_a_busy_writer() {
    let (_dir, db) = sqlite_db().await;
    sqlx::raw_sql(
        "CREATE TABLE progress_log (at INTEGER NOT NULL);
         CREATE TRIGGER log_progress AFTER UPDATE OF progress ON tasks
         BEGIN
           INSERT INTO progress_log VALUES
             (CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
         END;",
    )
    .execute(&db.sqlite().unwrap().write)
    .await
    .unwrap();
    let scheduler = Scheduler::new(db.clone(), 1, 4);
    let writer = db.clone();
    let job: Job = Box::new(move |ctx| {
        async move {
            let conn = writer.sqlite().unwrap().write.acquire().await.unwrap();
            for step in 1..=22 {
                ctx.progress().send(f64::from(step) / 100.0).unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            drop(conn);
            for step in 23..=40 {
                ctx.progress().send(f64::from(step) / 100.0).unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(None)
        }
        .boxed()
    });
    let task = scheduler
        .submit(spec("transcode", None), job)
        .await
        .unwrap();
    for _ in 0..100 {
        if scheduler.get(task.id).await.unwrap().unwrap().state == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let times: Vec<i64> = sqlx::query_scalar("SELECT at FROM progress_log ORDER BY at")
        .fetch_all(&db.sqlite().unwrap().read)
        .await
        .unwrap();
    // The final write that marks the task done is not a progress tick.
    let ticks = &times[..times.len().saturating_sub(1)];
    for pair in ticks.windows(2) {
        assert!(
            pair[1] - pair[0] >= 500,
            "progress writes too close: {times:?}"
        );
    }
}

#[tokio::test]
async fn begin_shutdown_stops_tasks_without_waiting_for_them() {
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 4);
    let (started, started_rx) = oneshot::channel();
    let (_release, release_rx) = oneshot::channel::<()>();
    let running = scheduler
        .submit(spec("transcode", None), blocking(started, release_rx))
        .await
        .unwrap();
    started_rx.await.unwrap();
    let queued = scheduler
        .submit(
            spec("transcode", None),
            Box::new(|_| async { panic!("must not run") }.boxed()),
        )
        .await
        .unwrap();
    scheduler.begin_shutdown();
    wait_for(&scheduler, running.id, "interrupted").await;
    assert_eq!(
        scheduler.get(queued.id).await.unwrap().unwrap().state,
        "queued"
    );
}

/// Finished tasks are pruned so repeated failures cannot grow the task
/// table and the requester map without bound. Active tasks are never
/// touched.
#[tokio::test]
async fn finished_tasks_and_their_requesters_are_pruned() {
    use neo_server::tasks::Retention;
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 2, 1).with_retention(Retention {
        requesters: Duration::ZERO,
        rows: Duration::from_secs(3600),
        keep_rows: 1,
        prune_every: Duration::ZERO,
    });
    let (started, release) = (oneshot::channel(), oneshot::channel::<()>());
    let active = scheduler
        .submit(
            spec("transcode", Some("active")),
            blocking(started.0, release.1),
        )
        .await
        .unwrap();
    started.1.await.unwrap();

    let mut finished = Vec::new();
    for key in ["a", "b", "c"] {
        // The job ends only after its requester is recorded. A job that
        // ended first would sweep its own entry at once (the grace period
        // is zero), and the late requester would then wait for an end
        // that already happened.
        let (started, release) = (oneshot::channel(), oneshot::channel::<()>());
        let task = scheduler
            .submit(spec("transcode", Some(key)), blocking(started.0, release.1))
            .await
            .unwrap();
        started.1.await.unwrap();
        scheduler.add_requester(task.id, 7);
        release.0.send(()).unwrap();
        wait_for(&scheduler, task.id, "done").await;
        finished.push(task.id);
    }
    // Pruning runs as a task ends, just after its state is written, so the
    // test waits for it rather than for a fixed time.
    let newest = *finished.last().unwrap();
    for &id in &finished[..2] {
        eventually(
            || async { scheduler.get(id).await.unwrap().is_none() },
            "task kept",
        )
        .await;
        eventually(
            || async { !scheduler.is_requester(id, 7) },
            "requester kept",
        )
        .await;
    }
    assert!(
        scheduler.get(newest).await.unwrap().is_some(),
        "the newest is kept"
    );
    assert_eq!(
        scheduler.get(active.id).await.unwrap().unwrap().state,
        "running"
    );
    let _ = release.0.send(());
}

/// A requester recorded after its task already ended, as `prepare` does
/// for a job that fails at once, is forgotten like any other.
#[tokio::test]
async fn a_requester_added_after_the_task_ended_is_forgotten_too() {
    use neo_server::tasks::Retention;
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 1).with_retention(Retention {
        requesters: Duration::from_millis(100),
        rows: Duration::from_secs(3600),
        keep_rows: 100,
        prune_every: Duration::ZERO,
    });
    let task = scheduler
        .submit(spec("transcode", Some("fast")), returns(json!(1)))
        .await
        .unwrap();
    wait_for(&scheduler, task.id, "done").await;
    // The job's own task may not have left `live` yet; either way the end
    // time is already recorded.
    scheduler.add_requester(task.id, 7);
    assert!(
        scheduler.is_requester(task.id, 7),
        "still readable right after"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Another task ending sweeps expired entries.
    let other = scheduler
        .submit(spec("transcode", Some("other")), returns(json!(1)))
        .await
        .unwrap();
    wait_for(&scheduler, other.id, "done").await;
    eventually(
        || async { !scheduler.is_requester(task.id, 7) },
        "requester kept",
    )
    .await;
}

/// Polls `condition` until it holds, failing after 10 s. Work that runs just
/// after a task's state is written is awaited this way, not with a sleep
/// that a loaded machine can outlast.
async fn eventually<F, Fut>(condition: F, what: &str)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !condition().await {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Requesters of a task that has not ended are never swept, however long
/// it waits in the queue.
#[tokio::test]
async fn requesters_of_active_tasks_are_kept() {
    use neo_server::tasks::Retention;
    let (_dir, db) = db().await;
    let scheduler = Scheduler::new(db, 1, 1).with_retention(Retention {
        requesters: Duration::ZERO,
        rows: Duration::from_secs(3600),
        keep_rows: 100,
        prune_every: Duration::ZERO,
    });
    let (started, release) = (oneshot::channel(), oneshot::channel::<()>());
    let running = scheduler
        .submit(
            spec("transcode", Some("running")),
            blocking(started.0, release.1),
        )
        .await
        .unwrap();
    started.1.await.unwrap();
    let queued = scheduler
        .submit(spec("transcode", Some("queued")), returns(json!(1)))
        .await
        .unwrap();
    scheduler.add_requester(running.id, 7);
    scheduler.add_requester(queued.id, 7);
    let mut light = spec("probe", Some("light"));
    light.lane = Lane::Light;
    let other = scheduler.submit(light, returns(json!(1))).await.unwrap();
    wait_for(&scheduler, other.id, "done").await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(scheduler.is_requester(running.id, 7));
    assert!(scheduler.is_requester(queued.id, 7));
    let _ = release.0.send(());
}

mod proptest_bugs {
    use super::*;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn prop_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum PgFaultKind {
        ImmediateCommit,
        ImmediateRollback,
        DelayedCommit,
        RollbackWithSeqReuse,
        ShutdownWhilePending,
    }

    proptest! {
        #![proptest_config(prop_config(16))]

        /// Commit 6a0c570d: Dropped `submit` futures MUST still execute their OWN
        /// original closures (identified by per-closure tokens, never confused with
        /// a later resubmit), and every distinct active key runs exactly once.
        #[test]
        fn dropped_submits_always_execute_their_own_original_closures(
            // (optional dedupe key index 0..3, drop_caller)
            batch in prop::collection::vec((prop::option::of(0u8..3u8), any::<bool>()), 1..=5),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (_dir, db) = db().await;
                let scheduler = Scheduler::new(db.clone(), 1, 4);
                // Hold the scan lane busy while submitting so deduplication applies across
                // the entire batch before any task finishes.
                let gate = scheduler.try_scan_slot().unwrap();

                type RunSignal = (Option<u8>, oneshot::Receiver<(usize, i64)>);
                let mut receivers: Vec<RunSignal> = Vec::new();
                let mut distinct_keys: BTreeSet<u8> = BTreeSet::new();
                let mut unkeyed_count = 0usize;

                for (idx, (key_opt, drop_caller)) in batch.iter().enumerate() {
                    let key_str = key_opt.map(|k| format!("k{k}"));
                    if let Some(k) = key_opt {
                        distinct_keys.insert(*k);
                    } else {
                        unkeyed_count += 1;
                    }
                    let (tx, rx) = oneshot::channel();
                    let job: Job = Box::new(move |ctx| {
                        async move {
                            let _ = tx.send((idx, ctx.task_id));
                            Ok(Some(json!({"token": idx})))
                        }
                        .boxed()
                    });
                    let spec = TaskSpec {
                        kind: "scan",
                        dedupe_key: key_str,
                        payload: json!({"idx": idx}),
                        lane: Lane::Scan,
                        timeout: None,
                        queue_limit: None,
                    };
                    if *drop_caller {
                        let fut = scheduler.submit(spec, job);
                        tokio::pin!(fut);
                        // Poll once so the detached submit task is spawned, then drop caller.
                        let _ = futures_util::poll!(fut.as_mut());
                    } else {
                        let _ = scheduler.submit(spec, job).await.unwrap();
                    }
                    receivers.push((*key_opt, rx));
                }

                // Wait until all detached submits have inserted their rows, then release the lane.
                let expected_tasks = distinct_keys.len() + unkeyed_count;
                eventually(
                    || async {
                        tasks::count(&db, None, None).await.unwrap_or(0) as usize >= expected_tasks
                    },
                    "all unique submits (including dropped ones) must enqueue",
                )
                .await;
                drop(gate);

                let mut executed_ids: BTreeMap<i64, usize> = BTreeMap::new();
                let mut ran_for_key: BTreeMap<u8, usize> = BTreeMap::new();
                for (key_opt, rx) in receivers {
                    match tokio::time::timeout(Duration::from_secs(30), rx)
                        .await
                        .expect("receiver must either report execution or close on dedupe")
                    {
                        Ok((idx, task_id)) => {
                            let prev = executed_ids.insert(task_id, idx);
                            prop_assert!(prev.is_none(), "task {} ran twice", task_id);
                            if let Some(k) = key_opt {
                                *ran_for_key.entry(k).or_default() += 1;
                            }
                            let done = wait_for(&scheduler, task_id, "done").await;
                            let expected_result = format!("{{\"token\":{idx}}}");
                            prop_assert_eq!(
                                done.result.as_deref(),
                                Some(expected_result.as_str())
                            );
                        }
                        Err(_) => {
                            // Only deduplicated keyed submits may drop their closure.
                            prop_assert!(
                                key_opt.is_some(),
                                "an unkeyed dropped submit's closure was lost"
                            );
                        }
                    }
                }

                prop_assert_eq!(executed_ids.len(), expected_tasks);
                for k in distinct_keys {
                    prop_assert_eq!(
                        ran_for_key.get(&k).copied().unwrap_or(0),
                        1,
                        "key k{} must execute exactly once",
                        k
                    );
                }
                scheduler.shutdown(Duration::from_secs(5)).await;
                Ok(())
            })?;
        }
    }

    proptest! {
        #![proptest_config(prop_config(10))]

        /// Commits 744a3b78, 86da4db9, and 9494baea (PostgreSQL enqueue settlement):
        /// Across all unknown-commit fault schedules (immediate commit, immediate rollback,
        /// delayed commit, rollback + sequence ID reuse, shutdown while pending) and optional
        /// dedupe keys:
        /// - Committed outcomes settle BEFORE `submit()` returns `Ok(created: true)` and run
        ///   their original closure exactly once.
        /// - Aborted / sequence-reused / shutdown-unresolved outcomes return `Err`, drop the
        ///   original closure BEFORE returning (running it ZERO times even if the tx commits
        ///   later!), and never adopt another task's reused ID.
        #[test]
        fn pg_unknown_enqueue_settlement_preserves_exactly_once_and_guard_invariants(
            fault in prop_oneof![
                Just(PgFaultKind::ImmediateCommit),
                Just(PgFaultKind::ImmediateRollback),
                Just(PgFaultKind::DelayedCommit),
                Just(PgFaultKind::RollbackWithSeqReuse),
                Just(PgFaultKind::ShutdownWhilePending),
            ],
            key_opt in prop::option::of("[a-z]{1,6}"),
            tag in 1u32..10000u32,
        ) {
            if !neo_db::testing::on_postgres() {
                return Ok(());
            }
            match fault {
                PgFaultKind::ImmediateCommit => {
                    let key_owned = key_opt.map(|k| format!("prop:{k}:{tag}"));
                    with_enqueue_commit_outcome(true, async move {
                        let test = neo_db::testing::open().await;
                        let scheduler = Scheduler::new(test.db.clone(), 1, 4);
                        let runs = Arc::new(AtomicUsize::new(0));
                        let submitted = scheduler
                            .submit(
                                enqueue_spec(key_owned.as_deref()),
                                counted_job(runs.clone(), json!({"tag": tag})),
                            )
                            .await
                            .unwrap();
                        assert!(submitted.created);
                        let done = wait_for(&scheduler, submitted.id, "done").await;
                        assert_eq!(runs.load(Ordering::SeqCst), 1);
                        assert_eq!(
                            done.result.as_deref(),
                            Some(format!("{{\"tag\":{tag}}}").as_str())
                        );
                        scheduler.shutdown(Duration::from_secs(5)).await;
                    });
                }
                PgFaultKind::ImmediateRollback => {
                    let key_owned = key_opt.map(|k| format!("prop:{k}:{tag}"));
                    with_enqueue_commit_outcome(false, async move {
                        let test = neo_db::testing::open().await;
                        let scheduler = Scheduler::new(test.db.clone(), 1, 4);
                        let runs = Arc::new(AtomicUsize::new(0));
                        let err = scheduler
                            .submit(
                                enqueue_spec(key_owned.as_deref()),
                                counted_job(runs.clone(), json!({"tag": tag})),
                            )
                            .await
                            .unwrap_err();
                        assert!(matches!(err, SubmitError::Db(sqlx::Error::Io(_))));
                        scheduler.shutdown(Duration::from_secs(5)).await;
                        assert_eq!(runs.load(Ordering::SeqCst), 0);
                        assert_eq!(tasks::count(&test.db, None, None).await.unwrap(), 0);
                    });
                }
                PgFaultKind::DelayedCommit => {
                    let key_owned = key_opt.map(|k| format!("prop:{k}:{tag}"));
                    with_pending_enqueue(|held, checked| {
                        async move {
                            let test = pending_enqueue_db().await;
                            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
                            let runs = Arc::new(AtomicUsize::new(0));
                            let s2 = scheduler.clone();
                            let r2 = runs.clone();
                            let k2 = key_owned.clone();
                            let handle = tokio::spawn(async move {
                                s2.submit(
                                    enqueue_spec(k2.as_deref()),
                                    counted_job(r2, json!({"tag": tag})),
                                )
                                .await
                            });
                            let (id, tx) = held.await.unwrap();
                            tokio::time::timeout(Duration::from_secs(30), checked.notified())
                                .await
                                .expect("submit must poll transaction status");
                            assert!(!handle.is_finished(), "submit must not return before tx settles");
                            tx.commit().await.unwrap();
                            let submitted = handle.await.unwrap().unwrap();
                            assert_eq!(submitted.id, id);
                            assert!(submitted.created);
                            let done = wait_for(&scheduler, id, "done").await;
                            assert_eq!(runs.load(Ordering::SeqCst), 1);
                            assert_eq!(
                                done.result.as_deref(),
                                Some(format!("{{\"tag\":{tag}}}").as_str())
                            );
                            scheduler.shutdown(Duration::from_secs(5)).await;
                        }
                        .boxed()
                    });
                }
                PgFaultKind::RollbackWithSeqReuse => {
                    let key_owned = key_opt.map(|k| format!("prop:{k}:{tag}"));
                    with_pending_enqueue(|held, checked| {
                        async move {
                            let test = pending_enqueue_db().await;
                            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
                            let old_runs = Arc::new(AtomicUsize::new(0));
                            let new_runs = Arc::new(AtomicUsize::new(0));
                            let s2 = scheduler.clone();
                            let r2 = old_runs.clone();
                            let k2 = key_owned.clone();
                            let old_submit = tokio::spawn(async move {
                                s2.submit(
                                    enqueue_spec(k2.as_deref()),
                                    counted_job(r2, json!({"old": tag})),
                                )
                                .await
                            });
                            let (id, tx) = held.await.unwrap();
                            tokio::time::timeout(Duration::from_secs(30), checked.notified())
                                .await
                                .expect("submit must check pending xid");
                            tx.rollback().await.unwrap();
                            // Force PostgreSQL sequence to reuse the exact rolled-back task ID.
                            let Db::Postgres(pg) = &test.db else { unreachable!() };
                            sqlx::query("SELECT setval(pg_get_serial_sequence('tasks', 'id'), $1, false)")
                                .bind(id)
                                .execute(&pg.write)
                                .await
                                .unwrap();
                            let err = old_submit.await.unwrap().unwrap_err();
                            assert!(matches!(err, SubmitError::Db(sqlx::Error::Io(_))));

                            let replacement = scheduler
                                .submit(
                                    enqueue_spec(key_owned.as_deref()),
                                    counted_job(new_runs.clone(), json!({"new": tag})),
                                )
                                .await
                                .unwrap();
                            assert_eq!(replacement.id, id);
                            let done = wait_for(&scheduler, id, "done").await;
                            scheduler.shutdown(Duration::from_secs(5)).await;
                            assert_eq!(old_runs.load(Ordering::SeqCst), 0);
                            assert_eq!(new_runs.load(Ordering::SeqCst), 1);
                            assert_eq!(
                                done.result.as_deref(),
                                Some(format!("{{\"new\":{tag}}}").as_str())
                            );
                        }
                        .boxed()
                    });
                }
                PgFaultKind::ShutdownWhilePending => {
                    let key_owned = key_opt.map(|k| format!("prop:{k}:{tag}"));
                    with_pending_enqueue(|held, checked| {
                        async move {
                            let test = pending_enqueue_db().await;
                            let scheduler = Scheduler::new(test.db.clone(), 1, 4);
                            let runs = Arc::new(AtomicUsize::new(0));
                            let s2 = scheduler.clone();
                            let r2 = runs.clone();
                            let k2 = key_owned.clone();
                            let handle = tokio::spawn(async move {
                                s2.submit(
                                    enqueue_spec(k2.as_deref()),
                                    counted_job(r2, json!({"late": tag})),
                                )
                                .await
                            });
                            let (id, tx) = held.await.unwrap();
                            tokio::time::timeout(Duration::from_secs(30), checked.notified())
                                .await
                                .expect("submit must poll xid before shutdown");
                            assert!(!handle.is_finished());
                            scheduler.shutdown(Duration::from_secs(5)).await;
                            let err = handle.await.unwrap().unwrap_err();
                            assert!(matches!(err, SubmitError::Db(sqlx::Error::Io(_))));
                            // Even if the transaction commits AFTER submit returned Err,
                            // the original closure MUST NEVER run (left to startup recovery).
                            tx.commit().await.unwrap();
                            assert_eq!(runs.load(Ordering::SeqCst), 0);
                            assert_eq!(
                                scheduler.get(id).await.unwrap().unwrap().state,
                                "queued"
                            );
                        }
                        .boxed()
                    });
                }
            }
            // End of test case (proptest! appends Ok(())).
        }
    }
}
